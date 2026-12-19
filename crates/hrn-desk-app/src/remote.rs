//! Settings -> Remote: turn the daemon's phone listener on, pick the routes phones take, show a
//! pairing QR, answer the Allow/Deny card while a phone waits, and remove paired phones. Every
//! daemon call runs off the UI thread.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, Div, ElementId, Entity, Focusable, FontWeight,
    SharedString, Subscription, Window, div, hsla, px,
};
use hrn_desk_core::client::{Client, ClientError};
use hrn_desk_core::http::HttpError;
use hrn_desk_core::remote::{
    CAP_REMOTE_PAIRING, DeviceInfo, DeviceKind, DeviceState, PAIRING_WAIT_MS, PairingDto,
    PairingRequestDto, PairingState, PairingStatusDto, QrDto, RelayState, RemoteBind,
    RemoteConfigDto, RemoteRole, RemoteRoute, RemoteStatusDto, ago,
};
use hrn_desk_core::streams::{CoreMsg, RemoteMsg};

use crate::desk::{Backend, Desk, now_ms};
use crate::input::{InputEvent, TextInput};
use crate::settings::{SettingsState, button, error_line, group, info, note, row};
use crate::theme::{
    W1, W2, W3, W4, W5, chip, fail, ink, mono, ok, on_accent, tone, warn, warn_ink,
};
use crate::widgets::{Segment, field_box, segmented, switch, tip};

#[derive(Default)]
pub struct RemoteView {
    pub status: Option<RemoteStatusDto>,
    pub devices: Vec<DeviceInfo>,
    pub pairing: Option<PairingDto>,
    pub error: Option<String>,
    pub busy: bool,
    polling: bool,
    flow: PairFlow,
    /// How the last pairing ended, shown until the next code.
    outcome: Option<Outcome>,
    /// Bumped whenever the shown pairing changes; a long-poll from an older one is dropped.
    watch: u64,
    deciding: bool,
    relay: Option<RelaySheet>,
}

pub(crate) struct RelaySheet {
    cloudflare: bool,
    url: Entity<TextInput>,
    token: Entity<TextInput>,
    saving: bool,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

/// Module edge in pixels; a 33-module code is about 200 px with its quiet zone.
const QR_MODULE: f32 = 5.;
const QR_QUIET: usize = 4;
/// The daemon turns a waiting phone away after this long without an answer.
const DECISION_MS: u64 = 120_000;
/// Longest relay host that still fits the pair link in a version 6 code at level M.
const RELAY_HOST_QR_MAX: usize = 38;

/// Where one pairing stands, folded from the long-poll answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairFlow {
    pub state: PairingState,
    pub request: Option<PairingRequestDto>,
    pub confirm_since_ms: Option<u64>,
    /// What this desk answered, if anything.
    pub decided: Option<bool>,
}

impl Default for PairFlow {
    fn default() -> Self {
        Self {
            state: PairingState::Waiting,
            request: None,
            confirm_since_ms: None,
            decided: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Paired(String),
    Denied,
    TimedOut,
    /// Denied before the code was ever shown: the phone's half of the code did not check out.
    Failed,
    Expired,
    Contested,
}

impl Outcome {
    fn text(&self) -> String {
        match self {
            Self::Paired(label) => format!("{label} paired"),
            Self::Denied => "Denied. The phone was told no.".into(),
            Self::TimedOut => {
                "No answer within 2 minutes, so the phone was turned away. Show a new code to try again."
                    .into()
            }
            Self::Failed => {
                "The phone's code did not check out, so this code was cancelled. Show a new one."
                    .into()
            }
            Self::Expired => "The code expired. Show a new one when the phone is ready.".into(),
            Self::Contested => "Two devices tried this code at once, so it was cancelled. If you scanned it only once, someone else saw it. Show a new code.".into(),
        }
    }

    fn is_warning(&self) -> bool {
        matches!(self, Self::Contested | Self::Failed | Self::TimedOut)
    }
}

impl PairFlow {
    /// Folds in one answer from the daemon; `Some` once the pairing is over.
    pub(crate) fn apply(&mut self, st: PairingStatusDto, now: u64) -> Option<Outcome> {
        self.state = st.state;
        match st.state {
            PairingState::Confirm => {
                if let Some(req) = st.request {
                    if self.request.as_ref().is_none_or(|r| r.req_id != req.req_id) {
                        self.confirm_since_ms = Some(now);
                        self.decided = None;
                    }
                    self.request = Some(req);
                }
                None
            }
            PairingState::Waiting | PairingState::Interrupted => {
                self.request = None;
                self.confirm_since_ms = None;
                self.decided = None;
                None
            }
            PairingState::Unknown => None,
            PairingState::Granted => Some(Outcome::Paired(
                self.request
                    .as_ref()
                    .map_or_else(|| "Phone".to_owned(), |r| r.label.clone()),
            )),
            PairingState::Denied => Some(match (self.decided, self.confirm_since_ms) {
                (Some(false), _) => Outcome::Denied,
                // The daemon's clock started a little before ours.
                (_, Some(since)) if now.saturating_sub(since) + 5_000 >= DECISION_MS => {
                    Outcome::TimedOut
                }
                (_, Some(_)) => Outcome::Denied,
                (_, None) => Outcome::Failed,
            }),
            PairingState::Expired => Some(Outcome::Expired),
            PairingState::Contested => Some(Outcome::Contested),
        }
    }

    fn decision_left_ms(&self, now: u64) -> u64 {
        self.confirm_since_ms.map_or(DECISION_MS, |since| {
            DECISION_MS.saturating_sub(now.saturating_sub(since))
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Stop,
    Again(PairingState),
    Retry,
}

/// One long-poll answer: what the watch does next, and how the pairing ended if it did.
fn poll_step(
    flow: &mut PairFlow,
    answer: Option<Result<PairingStatusDto, ClientError>>,
    now: u64,
) -> (Next, Option<Outcome>) {
    match answer {
        Some(Ok(st)) => {
            let state = st.state;
            match flow.apply(st, now) {
                Some(outcome) => (Next::Stop, Some(outcome)),
                None => (Next::Again(state), None),
            }
        }
        Some(Err(err)) if is_gone(&err) => (Next::Stop, Some(Outcome::Expired)),
        Some(Err(_)) | None => (Next::Retry, None),
    }
}

/// A blocking daemon call on its own thread; the long-poll would pin an executor worker.
async fn off_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await.ok()
}

fn is_gone(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::Http(HttpError::Status(404, _) | HttpError::Api { status: 404, .. })
    )
}

/// The daemon speaks `pq-e2ee-v1` when its status carries `relay`; it does not advertise a
/// capability for it yet.
fn is_e2ee(status: &RemoteStatusDto) -> bool {
    status.relay.is_some()
}

fn candidate_ip(status: &RemoteStatusDto, kind: &str) -> Option<String> {
    status
        .candidates
        .iter()
        .find(|c| c.kind == kind)
        .map(|c| c.ip.clone())
}

/// Which direct routes the listener's bind actually serves: `(same Wi-Fi, Tailscale)`.
fn bind_reach(bind: &str) -> (bool, bool) {
    match bind.trim() {
        "all" => (true, true),
        "lan" => (true, false),
        "tailscale" => (false, true),
        "loopback" | "" => (false, false),
        literal => match literal.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) if ip.is_loopback() => (false, false),
            // 100.64.0.0/10 is where Tailscale hands out addresses.
            Ok(std::net::IpAddr::V4(ip))
                if ip.octets()[0] == 100 && ip.octets()[1] & 0xC0 == 64 =>
            {
                (false, true)
            }
            Ok(_) => (true, false),
            Err(_) => (false, false),
        },
    }
}

/// The listener bind that serves exactly the checked direct routes.
fn bind_for(lan: bool, tailscale: bool) -> &'static str {
    match (lan, tailscale) {
        (true, true) => "all",
        (true, false) => "lan",
        (false, true) => "tailscale",
        (false, false) => "loopback",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reach {
    lan: bool,
    tailscale: bool,
    relay: bool,
}

impl Reach {
    fn of(status: &RemoteStatusDto) -> Self {
        let routes = status.config.routes.unwrap_or_default();
        let (lan, tailscale) = bind_reach(&status.config.bind);
        Self {
            lan: routes.lan && lan,
            tailscale: routes.tailscale && tailscale && status.has_candidate("tailscale"),
            relay: routes.relay && relay_url(status).is_some(),
        }
    }

    fn any(self) -> bool {
        self.lan || self.tailscale || self.relay
    }
}

fn relay_url(status: &RemoteStatusDto) -> Option<String> {
    status
        .relay
        .as_ref()
        .and_then(|r| r.url.clone())
        .or_else(|| status.config.relay_url.clone())
        .filter(|u| !u.is_empty())
}

fn relay_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split('/').next().unwrap_or(rest)
}

fn route_phrase(route: RemoteRoute) -> &'static str {
    match route {
        RemoteRoute::Lan => "on the same Wi-Fi",
        RemoteRoute::Tailscale => "over Tailscale",
        RemoteRoute::Relay => "from anywhere",
        RemoteRoute::Unknown => "",
    }
}

/// The phone's own app; anything that runs in a browser makes no claim about the relay.
fn is_phone_app(platform: &str) -> bool {
    let p = platform.to_ascii_lowercase();
    !p.contains("pwa")
        && !p.contains("web")
        && (p == "android" || p == "ios" || p.ends_with("-app"))
}

fn device_note(d: &DeviceInfo) -> Option<&'static str> {
    match d.kind? {
        DeviceKind::Legacy => {
            Some("Older app: its traffic is only as private as the network it travels over.")
        }
        DeviceKind::E2ee if d.platform.as_deref().is_some_and(is_phone_app) => {
            Some("End-to-end encrypted. The relay can't read it.")
        }
        DeviceKind::E2ee => Some("Encrypted between the phone and this computer."),
        DeviceKind::Unknown => None,
    }
}

fn warning_line(status: &RemoteStatusDto) -> Option<&'static str> {
    if !is_e2ee(status) {
        return status.warning_text();
    }
    match status.warning.as_deref()? {
        "phones_need_repair" => Some(
            "The saved list of phones could not be read, so every phone has to pair again.",
        ),
        "plain_http_lan" | "plain_http_public_url" => status.legacy_bearer.unwrap_or(true).then_some(
            "Older phone apps send their traffic unprotected on this network. Turn them off below once every phone has the new app.",
        ),
        _ => status.warning_text(),
    }
}

impl Desk {
    pub(crate) fn remote_supported(&self) -> bool {
        matches!(self.backend, Backend::Live(_)) && self.store.caps.has(CAP_REMOTE_PAIRING)
    }

    fn remote_client(&self) -> Option<Client> {
        match &self.backend {
            Backend::Live(c) if self.remote_supported() => Some(c.clone()),
            _ => None,
        }
    }

    pub(crate) fn refresh_remote(&mut self) {
        let Some(client) = self.remote_client() else {
            return;
        };
        let emit = self.emit.clone();
        std::thread::spawn(move || {
            emit(CoreMsg::Remote(RemoteMsg::Status(
                client.remote().map_err(|e| e.to_string()),
            )));
            emit(CoreMsg::Remote(RemoteMsg::Devices(
                client.remote_devices().map_err(|e| e.to_string()),
            )));
        });
    }

    fn update_remote(&mut self, edit: impl FnOnce(&mut RemoteConfigDto), cx: &mut Context<Self>) {
        let Some(client) = self.remote_client() else {
            return;
        };
        let mut config = self
            .remote
            .status
            .as_ref()
            .map(|s| s.config.clone())
            .unwrap_or_default();
        edit(&mut config);
        self.remote.busy = true;
        self.remote.error = None;
        if !config.enabled {
            self.drop_pairing();
        }
        let emit = self.emit.clone();
        std::thread::spawn(move || {
            emit(CoreMsg::Remote(RemoteMsg::Status(
                client.put_remote_config(&config).map_err(|e| e.to_string()),
            )));
        });
        cx.notify();
    }

    fn set_reach(&mut self, reach: Reach, cx: &mut Context<Self>) {
        self.update_remote(
            |c| {
                let mut routes = c.routes.unwrap_or_default();
                routes.lan = reach.lan;
                routes.tailscale = reach.tailscale;
                routes.relay = reach.relay;
                c.routes = Some(routes);
                c.bind = bind_for(reach.lan, reach.tailscale).to_owned();
            },
            cx,
        );
    }

    fn show_pairing(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.remote_client() else {
            return;
        };
        self.drop_pairing();
        self.remote.outcome = None;
        let role = self
            .remote
            .status
            .as_ref()
            .map_or(RemoteRole::Control, |s| s.config.default_role);
        self.remote.busy = true;
        let emit = self.emit.clone();
        std::thread::spawn(move || {
            emit(CoreMsg::Remote(RemoteMsg::Pairing(
                client.create_pairing(role).map_err(|e| e.to_string()),
            )));
        });
        cx.notify();
    }

    /// Forget the shown code and wipe its secret on the daemon.
    fn drop_pairing(&mut self) {
        self.remote.watch += 1;
        self.remote.flow = PairFlow::default();
        self.remote.deciding = false;
        let Some(pairing) = self.remote.pairing.take() else {
            return;
        };
        if let (Some(id), Some(client)) = (pairing.id, self.remote_client()) {
            std::thread::spawn(move || {
                let _ = client.cancel_pairing(&id);
            });
        }
    }

    fn revoke(&mut self, device_id: Option<String>, cx: &mut Context<Self>) {
        let Some(client) = self.remote_client() else {
            return;
        };
        let emit = self.emit.clone();
        std::thread::spawn(move || {
            let (label, error) = match device_id {
                Some(id) => ("Phone removed".to_owned(), client.revoke_device(&id).err()),
                None => match client.revoke_all_devices() {
                    Ok(r) => (format!("{} phones removed", r.revoked), None),
                    Err(e) => ("Remove all".to_owned(), Some(e)),
                },
            };
            emit(CoreMsg::Remote(RemoteMsg::Done {
                label,
                error: error.map(|e| e.to_string()),
            }));
        });
        cx.notify();
    }

    pub(crate) fn on_remote(&mut self, msg: RemoteMsg, cx: &mut Context<Self>) {
        match msg {
            RemoteMsg::Status(Ok(status)) => {
                self.remote.busy = false;
                self.remote.error = status.error.clone();
                if self.remote.relay.as_ref().is_some_and(|s| s.saving) {
                    self.remote.relay = None;
                    self.show_toast("Relay saved".into(), cx);
                }
                if let Some(input) = self.settings.as_ref().map(|s| s.remote_url.clone()) {
                    let url = status.config.public_url.clone();
                    input.update(cx, |input, cx| {
                        if input.text().trim().is_empty() && !url.is_empty() {
                            input.set_text(&url, cx);
                        }
                    });
                }
                self.remote.status = Some(status);
            }
            RemoteMsg::Status(Err(err)) => {
                self.remote.busy = false;
                match self.remote.relay.as_mut().filter(|s| s.saving) {
                    Some(sheet) => {
                        sheet.saving = false;
                        sheet.error = Some(err);
                    }
                    None => self.remote.error = Some(err),
                }
            }
            RemoteMsg::Devices(Ok(devices)) => {
                let legacy_pairing = self.remote.pairing.as_ref().is_some_and(|p| p.id.is_none());
                if legacy_pairing && devices.len() > self.remote.devices.len() {
                    self.remote.pairing = None;
                    self.show_toast("Phone paired".into(), cx);
                }
                self.remote.devices = devices;
            }
            RemoteMsg::Devices(Err(err)) => self.remote.error = Some(err),
            RemoteMsg::Pairing(Ok(pairing)) => {
                self.remote.busy = false;
                let id = pairing.id.clone();
                self.remote.pairing = Some(pairing);
                match id {
                    Some(id) => {
                        self.watch_pairing(id, cx);
                        self.tick_pairing(cx);
                    }
                    None => self.poll_remote_devices(cx),
                }
            }
            RemoteMsg::Pairing(Err(err)) => {
                self.remote.busy = false;
                self.remote.error = Some(err);
            }
            RemoteMsg::Done { label, error } => {
                let text = match error {
                    Some(err) => format!("{label}: {err}"),
                    None => label,
                };
                self.show_toast(text, cx);
                self.refresh_remote();
            }
        }
        cx.notify();
    }

    /// Long-polls the shown code until it is granted, denied, expired or replaced.
    fn watch_pairing(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(client) = self.remote_client() else {
            return;
        };
        let watch = self.remote.watch;
        cx.spawn(async move |this, cx| {
            let mut seen = PairingState::Waiting;
            loop {
                let (c, pid) = (client.clone(), id.clone());
                let answer =
                    off_thread(move || c.pairing_status(&pid, PAIRING_WAIT_MS, Some(seen))).await;
                let next = this
                    .update(cx, |desk, cx| desk.on_pairing_poll(watch, answer, cx))
                    .unwrap_or(Next::Stop);
                match next {
                    Next::Stop => break,
                    Next::Again(state) => seen = state,
                    Next::Retry => cx.background_executor().timer(Duration::from_secs(2)).await,
                }
            }
        })
        .detach();
    }

    fn on_pairing_poll(
        &mut self,
        watch: u64,
        answer: Option<Result<PairingStatusDto, ClientError>>,
        cx: &mut Context<Self>,
    ) -> Next {
        if watch != self.remote.watch || self.remote.pairing.is_none() {
            return Next::Stop;
        }
        let was = self.remote.flow.state;
        let (next, outcome) = poll_step(&mut self.remote.flow, answer, now_ms());
        self.after_step(was, outcome, cx);
        next
    }

    fn fold_pairing(&mut self, st: PairingStatusDto, cx: &mut Context<Self>) {
        let was = self.remote.flow.state;
        let outcome = self.remote.flow.apply(st, now_ms());
        self.after_step(was, outcome, cx);
    }

    fn after_step(&mut self, was: PairingState, outcome: Option<Outcome>, cx: &mut Context<Self>) {
        if let Some(outcome) = outcome {
            self.finish_pairing(outcome, cx);
            return;
        }
        let asked = was != PairingState::Confirm && self.remote.flow.state == PairingState::Confirm;
        if asked && self.settings.is_some() {
            self.scroll_settings_to(crate::settings::Section::Remote);
        }
        if asked
            && self.settings.is_none()
            && let Some(req) = &self.remote.flow.request
        {
            let text = format!(
                "{} wants to connect. Answer in Settings, Remote.",
                req.label
            );
            self.show_toast(text, cx);
        }
        cx.notify();
    }

    fn finish_pairing(&mut self, outcome: Outcome, cx: &mut Context<Self>) {
        self.remote.watch += 1;
        self.remote.pairing = None;
        self.remote.deciding = false;
        self.remote.flow = PairFlow::default();
        if let Outcome::Paired(_) = outcome {
            self.show_toast(outcome.text(), cx);
            self.remote.outcome = None;
        } else {
            self.remote.outcome = Some(outcome);
        }
        self.refresh_remote();
        cx.notify();
    }

    /// Redraws the countdowns once a second while a code is on screen.
    fn tick_pairing(&mut self, cx: &mut Context<Self>) {
        let watch = self.remote.watch;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep = this
                    .update(cx, |desk, cx| {
                        if desk.remote.watch != watch {
                            return false;
                        }
                        let Some(pairing) = desk.remote.pairing.as_ref() else {
                            return false;
                        };
                        // The daemon reports expiry itself; this covers a daemon gone quiet.
                        if pairing.expires_ms + 5_000 <= now_ms()
                            && desk.remote.flow.state != PairingState::Confirm
                        {
                            desk.finish_pairing(Outcome::Expired, cx);
                            return false;
                        }
                        if desk.settings.is_some() {
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn decide(&mut self, allow: bool, cx: &mut Context<Self>) {
        let Some(client) = self.remote_client() else {
            return;
        };
        let Some(id) = self.remote.pairing.as_ref().and_then(|p| p.id.clone()) else {
            return;
        };
        let Some(req_id) = self.remote.flow.request.as_ref().map(|r| r.req_id.clone()) else {
            return;
        };
        self.remote.deciding = true;
        self.remote.flow.decided = Some(allow);
        let watch = self.remote.watch;
        cx.spawn(async move |this, cx| {
            let answer = off_thread(move || client.decide_pairing(&id, &req_id, allow)).await;
            let _ = this.update(cx, |desk, cx| {
                if watch != desk.remote.watch {
                    return;
                }
                desk.remote.deciding = false;
                match answer {
                    Some(Ok(state)) => desk.fold_pairing(
                        PairingStatusDto {
                            state,
                            request: None,
                            device_id: None,
                        },
                        cx,
                    ),
                    Some(Err(err)) if is_gone(&err) => desk.finish_pairing(Outcome::Expired, cx),
                    Some(Err(err)) => {
                        desk.remote.flow.decided = None;
                        desk.remote.error = Some(err.to_string());
                    }
                    None => desk.remote.flow.decided = None,
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Older daemons have no long-poll: watch the device count while a code is on screen.
    fn poll_remote_devices(&mut self, cx: &mut Context<Self>) {
        if self.remote.polling {
            return;
        }
        self.remote.polling = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let keep = this
                    .update(cx, |desk, cx| {
                        let expired = desk
                            .remote
                            .pairing
                            .as_ref()
                            .is_none_or(|p| p.expires_ms <= now_ms());
                        if expired || desk.settings.is_none() {
                            desk.remote.polling = false;
                            if expired && desk.remote.pairing.take().is_some() {
                                cx.notify();
                            }
                            return false;
                        }
                        desk.refresh_remote();
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn open_relay_sheet(&mut self, cx: &mut Context<Self>) {
        let current = self
            .remote
            .status
            .as_ref()
            .and_then(relay_url)
            .unwrap_or_default();
        let url = cx.new(|cx| {
            let mut input = TextInput::new("https://relay.example.net", false, cx);
            input.set_text(&current, cx);
            input
        });
        let token = cx.new(|cx| TextInput::new("Paste the token", false, cx));
        let on_input =
            |desk: &mut Desk, _: Entity<TextInput>, event: &InputEvent, cx: &mut Context<Desk>| {
                match event {
                    InputEvent::Submit { .. } => desk.save_relay(cx),
                    InputEvent::Cancel => {
                        desk.remote.relay = None;
                        cx.notify();
                    }
                    InputEvent::Changed => {
                        if let Some(sheet) = desk.remote.relay.as_mut() {
                            sheet.error = None;
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            };
        let subs = vec![cx.subscribe(&url, on_input), cx.subscribe(&token, on_input)];
        self.remote.relay = Some(RelaySheet {
            cloudflare: false,
            url,
            token,
            saving: false,
            error: None,
            _subs: subs,
        });
        cx.notify();
    }

    fn save_relay(&mut self, cx: &mut Context<Self>) {
        let had_relay = self.remote.status.as_ref().and_then(relay_url).is_some();
        let Some(sheet) = self.remote.relay.as_mut() else {
            return;
        };
        let url = sheet
            .url
            .read(cx)
            .text()
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let token = sheet.token.read(cx).text().trim().to_owned();
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"));
        let error = match rest {
            None => Some("The address must start with https://"),
            Some(host) if host.is_empty() || host.contains(['/', '?', '#', '@', ' ']) => {
                Some("Use just the address, like https://relay.example.net")
            }
            _ if token.is_empty() && !had_relay => Some("Paste the relay's token too."),
            _ => None,
        };
        if let Some(error) = error {
            sheet.error = Some(error.to_owned());
            cx.notify();
            return;
        }
        sheet.saving = true;
        sheet.error = None;
        self.update_remote(
            |c| {
                let mut routes = c.routes.unwrap_or_default();
                routes.relay = true;
                c.routes = Some(routes);
                c.relay_url = Some(url);
                c.relay_token = (!token.is_empty()).then_some(token);
            },
            cx,
        );
    }

    fn stop_relay(&mut self, cx: &mut Context<Self>) {
        self.remote.relay = None;
        self.update_remote(
            |c| {
                let mut routes = c.routes.unwrap_or_default();
                routes.relay = false;
                c.routes = Some(routes);
                c.relay_url = Some(String::new());
            },
            cx,
        );
    }

    /// Titlebar chip while phones hold a session.
    pub(crate) fn remote_indicator(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let status = self.remote.status.as_ref()?;
        if !status.config.enabled || status.devices_active == 0 {
            return None;
        }
        let n = status.devices_active;
        Some(
            mono(10.5, W3)
                .id("remote-indicator")
                .occlude()
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(7.))
                .rounded(px(5.))
                .border_1()
                .border_color(tone(0.07))
                .cursor_pointer()
                .hover(|d| d.text_color(ink(W2)).bg(tone(0.05)))
                .tooltip(tip(format!(
                    "{n} phone{} connected \u{00B7} Settings, Remote",
                    if n == 1 { "" } else { "s" }
                )))
                .on_click(cx.listener(|desk, _: &ClickEvent, window, cx| {
                    desk.open_settings(crate::settings::Section::Remote, window, cx);
                }))
                .child(div().size(px(6.)).rounded_full().bg(ok(0.9)))
                .child(format!("{n} phone{}", if n == 1 { "" } else { "s" })),
        )
    }

    pub(crate) fn remote_section(
        &self,
        state: &SettingsState,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let body = div().flex().flex_col().gap(px(28.));
        let demo = matches!(self.backend, Backend::Mock);
        if demo && self.remote.status.is_none() {
            return body.child(note(
                "Phone access needs a live daemon; demo data stays in this window.",
            ));
        }
        if !demo && !self.store.caps.has(CAP_REMOTE_PAIRING) {
            return body.child(note(
                "This daemon has no phone access yet. Update hrn and restart the daemon.",
            ));
        }
        let Some(status) = self.remote.status.clone() else {
            return body
                .child(note("Asking the daemon"))
                .children(self.remote.error.clone().map(error_line));
        };
        let read_only = self.read_only();
        let enabled = status.config.enabled;
        let e2ee = is_e2ee(&status);
        let access = group("Phone access")
            .child(
                row(
                    "Allow phones",
                    Some("Phones pair with a one-time code and can be removed here at any time."),
                )
                .child(switch(
                    "remote-enabled",
                    if enabled { "On" } else { "Off" },
                    enabled,
                    move |desk, _, cx| {
                        if !desk.read_only() {
                            desk.update_remote(|c| c.enabled = !enabled, cx);
                        }
                    },
                    cx,
                )),
            )
            .when(enabled && e2ee, |g| {
                g.child(self.routes_block(&status, read_only, cx))
                    .children(self.relay_sheet(&status, read_only, window, cx))
            })
            .when(!e2ee, |g| g.child(bind_row(&status, cx)))
            .child({
                let focused = state.remote_url.focus_handle(cx).is_focused(window);
                row(
                    "Public URL",
                    Some("Optional. The address phones should open, for a reverse proxy or tunnel. Empty uses the address above."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(field_box(focused).child(state.remote_url.clone())),
                        )
                        .child(button("remote-url-apply", "Apply", false, !read_only).on_click(
                            cx.listener(|desk, _: &ClickEvent, _, cx| desk.apply_remote_url(cx)),
                        )),
                )
            })
            .child(info(
                "Listening",
                status
                    .bound
                    .clone()
                    .filter(|_| enabled)
                    .unwrap_or_default(),
            ))
            .children(warning_line(&status).map(warning_box))
            .children(self.remote.error.clone().map(error_line));
        let pair = enabled.then(|| self.pairing_group(&status, read_only, cx));
        let devices = self.devices_group(&status, read_only, cx);
        // A waiting phone outranks everything else here, the QR included.
        let card = match (&self.remote.flow.request, self.remote.flow.state) {
            (Some(req), PairingState::Confirm) if enabled => {
                let role = self
                    .remote
                    .pairing
                    .as_ref()
                    .map_or(RemoteRole::Control, |p| p.role);
                Some(self.confirm_card(req, role, read_only, cx))
            }
            _ => None,
        };
        body.children(card)
            .child(access)
            .children(pair)
            .child(devices)
    }

    pub(crate) fn apply_remote_url(&mut self, cx: &mut Context<Self>) {
        let Some(url) = self
            .settings
            .as_ref()
            .map(|s| s.remote_url.read(cx).text().trim().to_owned())
        else {
            return;
        };
        if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
            self.remote.error = Some("The public URL must start with http:// or https://".into());
            cx.notify();
            return;
        }
        self.update_remote(|c| c.public_url = url, cx);
    }

    fn routes_block(
        &self,
        status: &RemoteStatusDto,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let reach = Reach::of(status);
        let lan_ip = candidate_ip(status, "lan");
        let ts_ip = candidate_ip(status, "tailscale");
        let relay = status.relay.clone().unwrap_or_default();
        let url = relay_url(status);
        let sheet_open = self.remote.relay.is_some();
        let relay_detail: AnyElement = match &url {
            Some(url) => div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(mono(11.5, W3).child(relay_host(url).to_owned()))
                .child(relay_state(&relay))
                .into_any_element(),
            None => mono(11.5, W5).child("not set up").into_any_element(),
        };
        let lan_on = lan_ip.is_some();
        let mut block = row(
            "Reach this computer from",
            Some("Phones use whichever of these answers first."),
        )
        .child(check_row(
            "remote-route-lan",
            "Same Wi-Fi",
            reach.lan,
            !read_only && lan_on,
            mono(11.5, W3)
                .child(lan_ip.unwrap_or_else(|| "no network address found".into()))
                .into_any_element(),
            move |desk, cx| {
                desk.set_reach(
                    Reach {
                        lan: !reach.lan,
                        ..reach
                    },
                    cx,
                )
            },
            cx,
        ));
        if let Some(ip) = ts_ip {
            block = block.child(check_row(
                "remote-route-tailscale",
                "Tailscale",
                reach.tailscale,
                !read_only,
                mono(11.5, W3).child(ip).into_any_element(),
                move |desk, cx| {
                    desk.set_reach(
                        Reach {
                            tailscale: !reach.tailscale,
                            ..reach
                        },
                        cx,
                    );
                },
                cx,
            ));
        }
        let has_url = url.is_some();
        block.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().min_w(px(0.)).child(check_row(
                    "remote-route-relay",
                    "Anywhere",
                    reach.relay,
                    !read_only,
                    relay_detail,
                    move |desk, cx| {
                        if reach.relay {
                            desk.set_reach(
                                Reach {
                                    relay: false,
                                    ..reach
                                },
                                cx,
                            );
                        } else if has_url {
                            desk.set_reach(
                                Reach {
                                    relay: true,
                                    ..reach
                                },
                                cx,
                            );
                        } else {
                            desk.open_relay_sheet(cx);
                        }
                    },
                    cx,
                )))
                .when(has_url && !sheet_open, |d| {
                    d.child(
                        button("remote-relay-change", "Change", false, !read_only).on_click(
                            cx.listener(|desk, _: &ClickEvent, _, cx| desk.open_relay_sheet(cx)),
                        ),
                    )
                }),
        )
    }

    fn relay_sheet(
        &self,
        status: &RemoteStatusDto,
        read_only: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let sheet = self.remote.relay.as_ref()?;
        let had_relay = relay_url(status).is_some();
        let cloudflare = sheet.cloudflare;
        let typed = sheet.url.read(cx).text().trim().to_owned();
        let long_host = relay_host(&typed).len() > RELAY_HOST_QR_MAX;
        let steps = if cloudflare {
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(step_text(
                    "From relay-worker/ in the hrn source, with your Cloudflare account:",
                ))
                .child(command_line("remote-cmd-deploy", "npx wrangler deploy", cx))
                .child(command_line(
                    "remote-cmd-secret",
                    "npx wrangler secret put HRN_RELAY_TOKEN",
                    cx,
                ))
                .child(step_text(
                    "Paste the address Wrangler prints and the same token below.",
                ))
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(step_text("On a server you control, install the relay and make a token:"))
                .child(command_line(
                    "remote-cmd-install",
                    "cargo install --git https://github.com/hrn-rs/hrn hrn-relay && hrn-relay token",
                    cx,
                ))
                .child(step_text("Run it with that token, behind HTTPS (Caddy or nginx):"))
                .child(command_line(
                    "remote-cmd-run",
                    "HRN_RELAY_TOKEN=<token> hrn-relay --listen 0.0.0.0:8787 --token-env",
                    cx,
                ))
        };
        let url_focused = sheet.url.focus_handle(cx).is_focused(window);
        let token_focused = sheet.token.focus_handle(cx).is_focused(window);
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .p(px(16.))
                .rounded(px(10.))
                .border_1()
                .border_color(tone(0.1))
                .bg(tone(0.03))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(crate::theme::spx(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ink(W1))
                                .child("Reach this computer from anywhere"),
                        )
                        .child(div().text_size(crate::theme::spx(12.)).text_color(ink(W3)).child(
                            "Phones connect through a relay that you run. hrn has no shared public relay.",
                        )),
                )
                .child(segmented(
                    "remote-relay-kind",
                    vec![
                        Segment::new("Use my server", !cloudflare),
                        Segment::new("Use my Cloudflare account", cloudflare),
                    ],
                    |desk, i, _, cx| {
                        if let Some(sheet) = desk.remote.relay.as_mut() {
                            sheet.cloudflare = i == 1;
                        }
                        cx.notify();
                    },
                    cx,
                ))
                .child(steps)
                .child(
                    row("Relay address", None)
                        .child(field_box(url_focused).child(sheet.url.clone())),
                )
                .child(
                    row(
                        "Token",
                        had_relay.then_some("Leave it empty to keep the saved token."),
                    )
                    .child(field_box(token_focused).child(sheet.token.clone())),
                )
                .when(long_host, |d| {
                    d.child(note(
                        "This address is long, so the pairing code gets denser. It still scans; hold the phone a little closer.",
                    ))
                })
                .children(sheet.error.clone().map(error_line))
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            button(
                                "remote-relay-save",
                                if sheet.saving { "Saving" } else { "Save" },
                                true,
                                !read_only && !sheet.saving,
                            )
                            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| desk.save_relay(cx))),
                        )
                        .child(button("remote-relay-cancel", "Cancel", false, true).on_click(
                            cx.listener(|desk, _: &ClickEvent, _, cx| {
                                desk.remote.relay = None;
                                cx.notify();
                            }),
                        ))
                        .when(had_relay, |d| {
                            d.child(
                                button("remote-relay-stop", "Stop using this relay", false, !read_only)
                                    .text_color(fail(0.95))
                                    .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                        desk.stop_relay(cx)
                                    })),
                            )
                        }),
                ),
        )
    }

    fn pairing_group(
        &self,
        status: &RemoteStatusDto,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let group = group("Pair a phone");
        let e2ee = is_e2ee(status);
        let no_route = e2ee && !Reach::of(status).any();
        let Some(pairing) = self.remote.pairing.clone() else {
            return group
                .children(self.remote.outcome.as_ref().map(outcome_box))
                .child(note(
                    "Shows a code that works once and expires in a few minutes.",
                ))
                .child(
                    div().flex().child(
                        button(
                            "remote-pair",
                            if self.remote.busy {
                                "Working"
                            } else {
                                "Show pairing code"
                            },
                            true,
                            !read_only && !self.remote.busy && !no_route,
                        )
                        .on_click(cx.listener(
                            |desk, _: &ClickEvent, _, cx| {
                                desk.show_pairing(cx);
                            },
                        )),
                    ),
                )
                .when(no_route, |g| {
                    g.child(note(
                        "Turn on at least one way to reach this computer first.",
                    ))
                })
                .child(phone_app(cx));
        };
        let now = now_ms();
        let left = pairing.expires_ms.saturating_sub(now) / 1000;
        let url = pairing.url.clone();
        let flow = &self.remote.flow;
        let via = pairing.route.map(route_phrase).filter(|p| !p.is_empty());
        let plain_lan = pairing.route == Some(RemoteRoute::Lan) && url.starts_with("http://");
        let long_relay =
            pairing.route == Some(RemoteRoute::Relay) && relay_host(&url).len() > RELAY_HOST_QR_MAX;
        let state_line = match flow.state {
            PairingState::Interrupted => Some((
                "The phone dropped before finishing. It can scan this code again.",
                true,
            )),
            PairingState::Confirm => Some(("A phone is waiting for your answer above.", false)),
            _ if e2ee => Some(("Waiting for a phone to scan it", false)),
            _ => None,
        };
        let meta = match via {
            Some(via) => format!(
                "{} access \u{00B7} {via} \u{00B7} expires in {}:{:02}",
                pairing.role.label(),
                left / 60,
                left % 60
            ),
            None => format!(
                "{} access \u{00B7} expires in {}:{:02}",
                pairing.role.label(),
                left / 60,
                left % 60
            ),
        };
        group
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(20.))
                    .child(qr_view(&pairing.qr))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .child(div().text_size(crate::theme::spx(13.)).text_color(ink(W1)).child(
                                        if e2ee {
                                            "Scan with the hrn app or your phone camera"
                                        } else {
                                            "Scan with the phone's camera"
                                        },
                                    ))
                                    .when(e2ee, |d| {
                                        d.child(div().text_size(crate::theme::spx(12.)).text_color(ink(W3)).child(
                                            "Encrypted between your phone and this computer.",
                                        ))
                                    })
                                    .when(e2ee && plain_lan, |d| {
                                        d.child(
                                            div()
                                                .text_size(crate::theme::spx(12.))
                                                .text_color(ink(W3))
                                                .child("On shared Wi-Fi, use the hrn app."),
                                        )
                                    }),
                            )
                            .child(div().text_size(crate::theme::spx(12.)).text_color(ink(W3)).child(meta))
                            .child(
                                mono(11., W3)
                                    .px(px(10.))
                                    .py(px(6.))
                                    .rounded(px(7.))
                                    .bg(tone(0.05))
                                    .child(short_link(&pairing.url)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .child(button("remote-copy", "Copy link", false, true).on_click(
                                        cx.listener(move |desk, _: &ClickEvent, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                url.clone(),
                                            ));
                                            desk.show_toast("Pairing link copied".into(), cx);
                                        }),
                                    ))
                                    .child(
                                        button("remote-pair-new", "New code", false, !read_only)
                                            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                                desk.show_pairing(cx)
                                            })),
                                    )
                                    .child(button("remote-pair-cancel", "Cancel", false, true).on_click(
                                        cx.listener(|desk, _: &ClickEvent, _, cx| {
                                            desk.drop_pairing();
                                            cx.notify();
                                        }),
                                    )),
                            )
                            .children(state_line.map(|(text, warning)| {
                                div()
                                    .text_size(crate::theme::spx(12.))
                                    .text_color(if warning { warn_ink() } else { ink(W4) })
                                    .child(text)
                            }))
                            .when(long_relay, |d| {
                                d.child(note(
                                    "The relay address is long, so this code is denser than usual. Hold the phone a little closer.",
                                ))
                            })
                            .child(phone_app(cx)),
                    ),
            )
    }

    fn confirm_card(
        &self,
        req: &PairingRequestDto,
        role: RemoteRole,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let left = self.remote.flow.decision_left_ms(now_ms()) / 1000;
        let deciding = self.remote.deciding;
        let can = !read_only && !deciding;
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(18.))
            .rounded(px(12.))
            .border_1()
            .border_color(tone(0.16))
            .bg(tone(0.05))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(crate::theme::spx(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ink(W1))
                            .child(format!("{} wants to connect", req.label)),
                    )
                    .child(chip(W3).child(role.label())),
            )
            .child(
                div()
                    .text_size(crate::theme::spx(12.5))
                    .text_color(ink(W3))
                    .child("Check that the phone shows the same code:"),
            )
            .child(mono(30., W1).child(req.code_display()))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        button(
                            "remote-allow",
                            if deciding { "Working" } else { "Allow - the codes match" },
                            true,
                            can,
                        )
                        .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| desk.decide(true, cx))),
                    )
                    .child(
                        button("remote-deny", "Deny", false, can)
                            .text_color(fail(0.95))
                            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| desk.decide(false, cx))),
                    ),
            )
            .child(div().text_size(crate::theme::spx(11.5)).text_color(ink(W4)).child(format!(
                "If the codes differ, choose Deny. Without an answer the phone is turned away in {}:{:02}.",
                left / 60,
                left % 60
            )))
    }

    fn devices_group(
        &self,
        status: &RemoteStatusDto,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let now = now_ms();
        let e2ee = is_e2ee(status);
        let mut group = group("Phones");
        if self.remote.devices.is_empty() {
            group = group.child(note("No phones paired."));
        }
        for d in &self.remote.devices {
            group = group.child(device_row(d, now, read_only, cx));
        }
        if e2ee {
            let legacy = status.legacy_bearer.unwrap_or(true);
            return group
                .child(
                    div()
                        .pt(px(6.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(switch(
                            "remote-legacy",
                            "Allow older phone apps (less secure on shared Wi-Fi)",
                            legacy,
                            move |desk, _, cx| {
                                if !desk.read_only() {
                                    desk.update_remote(|c| c.legacy_bearer = Some(!legacy), cx);
                                }
                            },
                            cx,
                        ))
                        .child(div().text_size(crate::theme::spx(11.5)).text_color(ink(W4)).child(
                            "Phones paired before this update keep working only while this is on. New phones don't need it.",
                        )),
                )
                .when(!self.remote.devices.is_empty(), |g| {
                    g.child(
                        div().flex().pt(px(4.)).child(
                            button("remote-revoke-all", "Remove all and reset", false, !read_only)
                                .text_color(fail(0.95))
                                .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                    desk.revoke(None, cx)
                                })),
                        ),
                    )
                });
        }
        if self.remote.devices.is_empty() {
            return group;
        }
        group.child(
            div().flex().pt(px(4.)).child(
                button("remote-revoke-all", "Remove all phones", false, !read_only)
                    .text_color(fail(0.95))
                    .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| desk.revoke(None, cx))),
            ),
        )
    }
}

fn bind_row(status: &RemoteStatusDto, cx: &mut Context<Desk>) -> Div {
    let current_bind = RemoteBind::from_wire(&status.config.bind);
    let has_tailscale = status.has_candidate("tailscale");
    row(
        "Network",
        Some("Tailscale keeps the link encrypted and private to your tailnet. Local network is plain HTTP."),
    )
    .child(segmented(
        "remote-bind",
        RemoteBind::ALL
            .iter()
            .map(|b| {
                let label = if *b == RemoteBind::Tailscale && !has_tailscale {
                    "Tailscale (not found)"
                } else {
                    b.label()
                };
                Segment::new(label, Some(*b) == current_bind)
            })
            .collect(),
        move |desk, i, _, cx| {
            if let Some(bind) = RemoteBind::ALL.get(i).copied()
                && Some(bind) != current_bind
                && !desk.read_only()
            {
                desk.update_remote(|c| c.bind = bind.wire().to_owned(), cx);
            }
        },
        cx,
    ))
}

fn device_row(d: &DeviceInfo, now: u64, read_only: bool, cx: &mut Context<Desk>) -> Div {
    let id = d.id.clone();
    let seen = if d.last_seen_ms == 0 {
        "not connected yet".to_owned()
    } else {
        format!("last seen {}", ago(now, d.last_seen_ms))
    };
    let place = match (d.last_route, d.last_ip.as_deref()) {
        (Some(route), _) if route != RemoteRoute::Unknown && d.last_seen_ms != 0 => {
            format!(" via {}", route.label())
        }
        (_, Some(ip)) if !ip.is_empty() => format!(" \u{00B7} {ip}"),
        _ => String::new(),
    };
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .py(px(4.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(crate::theme::spx(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ink(W1))
                                .child(d.name.clone()),
                        )
                        .child(chip(W3).child(d.role.label()))
                        .when(d.kind == Some(DeviceKind::Legacy), |r| {
                            r.child(chip(W4).child("older app"))
                        })
                        .when(d.state == Some(DeviceState::Pending), |r| {
                            r.child(chip(W4).child("finishing setup"))
                        }),
                )
                .child(mono(11., W4).child(format!("{seen}{place}")))
                .children(device_note(d).map(|text| {
                    div()
                        .text_size(crate::theme::spx(11.5))
                        .text_color(ink(W4))
                        .child(text)
                })),
        )
        .child(
            button(
                ElementId::Name(SharedString::from(format!("remote-revoke-{}", d.id))),
                "Remove",
                false,
                !read_only,
            )
            .text_color(fail(0.95))
            .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                desk.revoke(Some(id.clone()), cx);
            })),
        )
}

/// A checkbox row; only the box and its label toggle, so a trailing button stays separate.
fn check_row(
    id: &'static str,
    label: &'static str,
    checked: bool,
    enabled: bool,
    detail: AnyElement,
    on_flip: impl Fn(&mut Desk, &mut Context<Desk>) + 'static,
    cx: &mut Context<Desk>,
) -> Div {
    let boxed = div()
        .size(px(16.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .when(checked, |d| d.bg(ink(W1)).border_color(ink(W1)))
        .when(!checked, |d| {
            d.border_color(tone(if enabled { 0.3 } else { 0.12 }))
        })
        .when(checked, |d| {
            d.child(crate::icons::glyph("\u{E73E}", 10.).text_color(on_accent()))
        });
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .min_h(px(30.))
        .child(
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(10.))
                .w(px(150.))
                .flex_shrink_0()
                .when(enabled, |d| {
                    d.cursor_pointer()
                        .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                            on_flip(desk, cx);
                            cx.notify();
                        }))
                })
                .child(boxed)
                .child(
                    div()
                        .text_size(crate::theme::spx(13.))
                        .text_color(ink(if enabled { W2 } else { W4 }))
                        .child(label),
                ),
        )
        .child(div().flex_1().min_w(px(0.)).child(detail))
}

fn relay_state(relay: &hrn_desk_core::remote::RelayStatusDto) -> Div {
    let (color, text) = match relay.state {
        RelayState::Connected => (ok(0.9), "connected".to_owned()),
        RelayState::Connecting => (warn(0.9), "connecting".to_owned()),
        RelayState::Off => (tone(0.3), "off".to_owned()),
        RelayState::Error | RelayState::Unknown => (
            fail(0.9),
            match relay.error.as_deref() {
                None | Some("relay_unavailable") => "not connected".to_owned(),
                Some(err) => format!("not connected: {err}"),
            },
        ),
    };
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(div().size(px(6.)).rounded_full().bg(color))
        .child(
            div()
                .text_size(crate::theme::spx(12.))
                .text_color(ink(W3))
                .child(text),
        )
}

fn warning_box(text: &'static str) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(8.))
        .px(px(10.))
        .py(px(8.))
        .rounded(px(8.))
        .bg(warn(0.08))
        .border_1()
        .border_color(warn(0.3))
        .child(
            div()
                .text_size(crate::theme::spx(12.))
                .text_color(warn_ink())
                .child(text),
        )
}

fn outcome_box(outcome: &Outcome) -> Div {
    let warning = outcome.is_warning();
    div()
        .px(px(10.))
        .py(px(8.))
        .rounded(px(8.))
        .border_1()
        .when(warning, |d| d.bg(warn(0.08)).border_color(warn(0.3)))
        .when(!warning, |d| d.bg(tone(0.04)).border_color(tone(0.08)))
        .text_size(crate::theme::spx(12.))
        .text_color(if warning { warn_ink() } else { ink(W2) })
        .child(outcome.text())
}

fn step_text(text: &'static str) -> Div {
    div()
        .text_size(crate::theme::spx(12.))
        .text_color(ink(W3))
        .child(text)
}

fn command_line(id: &'static str, text: &'static str, cx: &mut Context<Desk>) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            mono(11., W2)
                .flex_1()
                .min_w(px(0.))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(7.))
                .bg(tone(0.05))
                .child(text),
        )
        .child(button(id, "Copy", false, true).on_click(cx.listener(
            move |desk, _: &ClickEvent, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
                desk.show_toast("Command copied".into(), cx);
            },
        )))
}

pub const MOBILE_RELEASES: &str = "https://github.com/hrn-rs/hrn-mobile/releases/latest";

/// Where to get the phone app: the Android build, and the iPhone home-screen route.
fn phone_app(cx: &mut Context<Desk>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .id("remote-android-app")
                .flex()
                .items_center()
                .gap(px(6.))
                .min_h(px(28.))
                .cursor_pointer()
                .text_size(crate::theme::spx(12.5))
                .text_color(ink(W1))
                .hover(|s| s.underline())
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    cx.open_url(MOBILE_RELEASES);
                }))
                .child("Download Android app")
                .child(crate::icons::glyph("\u{E8A7}", 10.).text_color(ink(W3))),
        )
        .child(
            div()
                .text_size(crate::theme::spx(12.))
                .text_color(ink(W4))
                .child("iPhone: open the link in Safari, Share, Add to Home Screen"),
        )
}

/// The link with most of its one-time secret hidden; the full link is in Copy.
fn short_link(url: &str) -> String {
    if let Some((base, code)) = url.split_once("#pair=") {
        return if code.len() > 10 {
            format!("{base}#pair={}\u{2026}", &code[..6])
        } else {
            url.to_owned()
        };
    }
    match url.split_once('#') {
        Some((base, secret)) if secret.len() > 8 => format!("{base}#{}\u{2026}", &secret[..4]),
        _ => url.to_owned(),
    }
}

/// Black modules on white with the standard 4-module quiet zone, so phone cameras lock on
/// regardless of the window's glass.
fn qr_view(qr: &QrDto) -> Div {
    let Some(runs) = qr.dark_runs() else {
        return div()
            .size(px(160.))
            .flex()
            .items_center()
            .justify_center()
            .child(mono(11., W5).child("no code"));
    };
    let edge = (qr.size + 2 * QR_QUIET) as f32 * QR_MODULE;
    let dark = hsla(0., 0., 0.04, 1.);
    div()
        .relative()
        .flex_shrink_0()
        .size(px(edge))
        .rounded(px(6.))
        .bg(hsla(0., 0., 1., 1.))
        .children(runs.into_iter().map(move |(y, x, len)| {
            div()
                .absolute()
                .left(px((x + QR_QUIET) as f32 * QR_MODULE))
                .top(px((y + QR_QUIET) as f32 * QR_MODULE))
                .w(px(len as f32 * QR_MODULE))
                .h(px(QR_MODULE))
                .bg(dark)
        }))
}

/// `--mock` scenes for Settings -> Remote, picked with `HRN_DESK_MOCK_REMOTE`
/// (`qr`, `confirm`, `relay`, `devices`). Every address is synthetic.
pub(crate) mod demo {
    use super::*;

    /// A real level-M code for [`URL`], minted by a test daemon and cancelled at once.
    const QR_B64: &str = "/tDLv8EILlBumyMrt1Fttduu59rsFGWBB/qqqv4B94wAi5T0fPgWRsOsnlHhSzB+5DQhYqffw8Sgs/16xi3RuP24EntkaWqJZcPZislBSD7QlCxxyd/WzcPYqP5lPIQgG4qR/u5l+YB/hEX/rNErUEiO8auus6/d0ySzUunipekE7P0o/r10jIA=";
    const URL: &str = "http://192.168.1.20:48787/#ARUQICg-c7qr238gS3HE4WI";

    pub fn status(relay: bool) -> RemoteStatusDto {
        let raw = serde_json::json!({
            "config": {
                "enabled": true, "bind": "all", "port": 48787, "public_url": "",
                "pair_ttl_secs": 300, "default_role": "control",
                "routes": {"lan": true, "tailscale": true, "relay": relay},
                "legacy_bearer": false,
            },
            "bound": "0.0.0.0:48787",
            "candidates": [
                {"kind": "loopback", "ip": "127.0.0.1"},
                {"kind": "lan", "ip": "192.168.1.20"},
                {"kind": "tailscale", "ip": "100.64.0.7"},
            ],
            "devices_active": 1,
            "relay": if relay {
                serde_json::json!({"url": "https://relay.example.net", "state": "connected"})
            } else {
                serde_json::json!({"url": null, "state": "off"})
            },
            "legacy_bearer": false,
        });
        serde_json::from_value(raw).unwrap_or_default()
    }

    pub fn devices(now: u64) -> Vec<DeviceInfo> {
        let raw = serde_json::json!([
            {"id": "dev_demo1", "name": "iPhone 15 - Safari", "role": "control", "created_ms": now - 86_400_000 * 3,
             "last_seen_ms": now - 120_000, "kind": "e2ee", "state": "active", "last_route": "relay", "platform": "ios-pwa"},
            {"id": "dev_demo2", "name": "Pixel 8 - hrn app", "role": "view", "created_ms": now - 86_400_000 * 9,
             "last_seen_ms": now - 86_400_000 - 3_600_000, "kind": "e2ee", "state": "active", "last_route": "lan", "platform": "android"},
            {"id": "dev_demo3", "name": "iPad - Safari", "role": "control", "created_ms": now - 30_000,
             "last_seen_ms": 0, "kind": "e2ee", "state": "pending", "platform": "ios-pwa"},
        ]);
        serde_json::from_value(raw).unwrap_or_default()
    }

    pub fn pairing(now: u64) -> PairingDto {
        PairingDto {
            id: Some("pr_demo".into()),
            url: URL.into(),
            alt_urls: Vec::new(),
            deep_link: String::new(),
            expires_ms: now + 263_000,
            role: RemoteRole::Control,
            qr: QrDto {
                size: 33,
                modules_b64: QR_B64.into(),
            },
            route: Some(RemoteRoute::Lan),
        }
    }

    pub fn confirm(now: u64) -> PairFlow {
        PairFlow {
            state: PairingState::Confirm,
            request: Some(PairingRequestDto {
                req_id: "rq_demo".into(),
                label: "iPhone 15 - Safari".into(),
                platform: "ios-pwa".into(),
                code: "482913".into(),
            }),
            confirm_since_ms: Some(now - 14_000),
            decided: None,
        }
    }
}

impl Desk {
    /// Fills Settings -> Remote with a synthetic scene for `--mock`.
    pub(crate) fn load_mock_remote(&mut self, cx: &mut Context<Self>) {
        let scene = std::env::var("HRN_DESK_MOCK_REMOTE").unwrap_or_default();
        let now = now_ms();
        self.remote.status = Some(demo::status(scene != "relay"));
        self.remote.devices = demo::devices(now);
        match scene.as_str() {
            "relay" => self.open_relay_sheet(cx),
            "confirm" => {
                self.remote.pairing = Some(demo::pairing(now));
                self.remote.flow = demo::confirm(now);
            }
            "devices" => {}
            _ => self.remote.pairing = Some(demo::pairing(now)),
        }
        if let Some(sheet) = self.remote.relay.as_ref() {
            sheet.url.update(cx, |input, cx| {
                input.set_text("https://relay.example.net", cx);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_link_hides_most_of_the_secret() {
        assert_eq!(
            short_link("http://100.64.0.7:4100/#pair=AbCdEfGhIjKlMnOp"),
            "http://100.64.0.7:4100/#pair=AbCdEf\u{2026}"
        );
        assert_eq!(short_link("http://h/#pair=abc"), "http://h/#pair=abc");
        assert_eq!(
            short_link("http://192.168.1.20:48787/#ARUQICg-c7qr238gS3HE4WI"),
            "http://192.168.1.20:48787/#ARUQ\u{2026}"
        );
    }

    fn st(raw: &str) -> PairingStatusDto {
        serde_json::from_str(raw).expect(raw)
    }

    const CONFIRM: &str = r#"{"request":{"code":"764464","label":"iPhone - Safari","platform":"ios-pwa","req_id":"rq_3db97d44387cb04f"},"state":"confirm"}"#;

    #[test]
    fn allow_path_ends_paired_with_the_phone_name() {
        let mut flow = PairFlow::default();
        assert_eq!(flow.apply(st(r#"{"state":"waiting"}"#), 0), None);
        assert_eq!(flow.apply(st(CONFIRM), 1_000), None);
        assert_eq!(flow.state, PairingState::Confirm);
        assert_eq!(
            flow.request
                .as_ref()
                .map(PairingRequestDto::code_display)
                .as_deref(),
            Some("764 464")
        );
        assert_eq!(flow.decision_left_ms(31_000), 90_000);
        flow.decided = Some(true);
        // The decide answer carries no request; the card keeps the one it showed.
        assert_eq!(flow.apply(st(r#"{"state":"confirm"}"#), 2_000), None);
        assert!(flow.request.is_some());
        assert_eq!(
            flow.apply(
                st(r#"{"device_id":"dev_6bc93214102ee713","state":"granted"}"#),
                3_000
            ),
            Some(Outcome::Paired("iPhone - Safari".into()))
        );
    }

    #[test]
    fn denied_reads_by_who_ended_it() {
        let denied = st(r#"{"state":"denied"}"#);
        let mut ours = PairFlow::default();
        ours.apply(st(CONFIRM), 0);
        ours.decided = Some(false);
        assert_eq!(ours.apply(denied.clone(), 5_000), Some(Outcome::Denied));

        let mut timeout = PairFlow::default();
        timeout.apply(st(CONFIRM), 0);
        assert_eq!(
            timeout.apply(denied.clone(), 118_000),
            Some(Outcome::TimedOut)
        );

        let mut elsewhere = PairFlow::default();
        elsewhere.apply(st(CONFIRM), 0);
        assert_eq!(
            elsewhere.apply(denied.clone(), 20_000),
            Some(Outcome::Denied)
        );

        // A reveal that misses the commit ends the pairing before any code is shown.
        let mut mismatch = PairFlow::default();
        assert_eq!(mismatch.apply(denied, 4_000), Some(Outcome::Failed));
    }

    #[test]
    fn interrupted_clears_the_card_and_keeps_watching() {
        let mut flow = PairFlow::default();
        flow.apply(st(CONFIRM), 0);
        assert_eq!(flow.apply(st(r#"{"state":"interrupted"}"#), 1_000), None);
        assert_eq!(flow.request, None);
        assert_eq!(flow.confirm_since_ms, None);
        // The same QR scanned again starts a fresh decision window.
        flow.apply(st(CONFIRM), 50_000);
        assert_eq!(flow.confirm_since_ms, Some(50_000));
        assert_eq!(flow.apply(st(r#"{"state":"handshaking"}"#), 51_000), None);
        assert_eq!(flow.state, PairingState::Unknown);
    }

    #[test]
    fn final_states_end_the_watch() {
        for (raw, outcome) in [
            (r#"{"state":"expired"}"#, Outcome::Expired),
            (r#"{"state":"contested"}"#, Outcome::Contested),
        ] {
            let mut flow = PairFlow::default();
            assert_eq!(flow.apply(st(raw), 0), Some(outcome.clone()));
            assert_eq!(outcome.is_warning(), outcome == Outcome::Contested);
        }
    }

    #[test]
    fn checked_routes_pick_the_listener_bind() {
        assert_eq!(bind_for(true, true), "all");
        assert_eq!(bind_for(true, false), "lan");
        assert_eq!(bind_for(false, true), "tailscale");
        assert_eq!(bind_for(false, false), "loopback");
        for bind in ["all", "lan", "tailscale", "loopback"] {
            let (lan, ts) = bind_reach(bind);
            assert_eq!(bind_for(lan, ts), bind);
        }
        assert_eq!(bind_reach("100.101.2.3"), (false, true));
        assert_eq!(bind_reach("192.168.1.20"), (true, false));
        assert_eq!(bind_reach("127.0.0.1"), (false, false));
    }

    #[test]
    fn a_listener_on_tailscale_only_does_not_claim_same_wifi() {
        let mut status = demo::status(true);
        status.config.bind = "tailscale".into();
        status.config.routes = None;
        let reach = Reach::of(&status);
        assert!(!reach.lan && reach.tailscale && reach.relay);
        status.relay = Some(Default::default());
        status.config.relay_url = None;
        assert!(!Reach::of(&status).relay);
    }

    #[test]
    fn security_copy_follows_the_client_kind() {
        let devices = demo::devices(10_000_000_000);
        assert_eq!(
            device_note(&devices[0]),
            Some("Encrypted between the phone and this computer.")
        );
        assert_eq!(
            device_note(&devices[1]),
            Some("End-to-end encrypted. The relay can't read it.")
        );
        let mut legacy = devices[0].clone();
        legacy.kind = Some(DeviceKind::Legacy);
        assert!(device_note(&legacy).is_some_and(|t| t.starts_with("Older app")));
        legacy.kind = None;
        assert_eq!(device_note(&legacy), None);
    }

    #[test]
    fn plain_http_warning_only_while_older_apps_are_allowed() {
        let mut status = demo::status(false);
        status.warning = Some("plain_http_lan".into());
        assert_eq!(warning_line(&status), None);
        status.legacy_bearer = Some(true);
        assert!(warning_line(&status).is_some_and(|w| w.starts_with("Older phone apps")));
        status.relay = None;
        assert!(warning_line(&status).is_some_and(|w| w.contains("Tailscale")));
    }

    #[test]
    fn copy_uses_no_crypto_words() {
        let source = include_str!("remote.rs");
        let shipped = source.split("pub(crate) mod demo").next().unwrap_or(source);
        let banned = [
            ["E2", "E"].concat(),
            ["PS", "K"].concat(),
            ["ML-", "KEM"].concat(),
            ["finger", "print"].concat(),
            ["cryp", "to"].concat(),
        ];
        for line in shipped
            .lines()
            .filter(|l| l.contains('"') && !l.trim_start().starts_with("//"))
        {
            for literal in line.split('"').skip(1).step_by(2) {
                for word in &banned {
                    assert!(
                        !literal.to_lowercase().contains(&word.to_lowercase()),
                        "{word} in {literal:?}"
                    );
                }
            }
        }
    }

    /// A daemon that answers each connection with the next scripted reply and records the
    /// request lines it saw.
    fn mock_daemon(
        script: Vec<(&'static str, &'static str)>,
    ) -> (Client, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in script {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let mut seen = Vec::new();
                let mut buf = [0u8; 1024];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&seen);
                let _ = tx.send(head.lines().next().unwrap_or_default().to_owned());
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.shutdown(std::net::Shutdown::Write);
                let _ = sock.read(&mut buf);
            }
        });
        let run = hrn_desk_core::protocol::RunFile {
            pid: 1,
            addr,
            token: "t".into(),
            host_key: String::new(),
            started_at_ms: 0,
            protocol_version: 2,
            capabilities: Vec::new(),
        };
        (Client::new(&run, false), rx)
    }

    /// Drives the same steps as the desk's watch loop, without the window.
    fn watch(client: &Client, steps: usize) -> (Vec<Next>, Option<Outcome>, PairFlow) {
        let mut flow = PairFlow::default();
        let mut seen = PairingState::Waiting;
        let mut nexts = Vec::new();
        for i in 0..steps {
            let answer = client.pairing_status("pr_663b897fffa0e660", PAIRING_WAIT_MS, Some(seen));
            let (next, outcome) = poll_step(&mut flow, Some(answer), 1_000 * i as u64);
            if let Next::Again(state) = next {
                seen = state;
            }
            let stop = next == Next::Stop;
            nexts.push(next);
            if stop {
                return (nexts, outcome, flow);
            }
        }
        (nexts, None, flow)
    }

    #[test]
    fn long_poll_against_a_mock_daemon() {
        let (client, lines) = mock_daemon(vec![
            ("200 OK", r#"{"state":"waiting"}"#),
            ("200 OK", CONFIRM),
            ("200 OK", r#"{"state":"interrupted"}"#),
            ("200 OK", CONFIRM),
            ("503 Service Unavailable", "busy"),
            (
                "200 OK",
                r#"{"device_id":"dev_6bc93214102ee713","state":"granted"}"#,
            ),
        ]);
        let (nexts, outcome, _) = watch(&client, 10);
        assert_eq!(
            nexts,
            vec![
                Next::Again(PairingState::Waiting),
                Next::Again(PairingState::Confirm),
                Next::Again(PairingState::Interrupted),
                Next::Again(PairingState::Confirm),
                Next::Retry,
                Next::Stop,
            ]
        );
        assert_eq!(outcome, Some(Outcome::Paired("iPhone - Safari".into())));
        let seen: Vec<String> = lines.try_iter().collect();
        let base = "GET /v1/remote/pairings/pr_663b897fffa0e660?wait_ms=25000&seen=";
        let want: Vec<String> = [
            "waiting",
            "waiting",
            "confirm",
            "interrupted",
            "confirm",
            "confirm",
        ]
        .iter()
        .map(|s| format!("{base}{s} HTTP/1.1"))
        .collect();
        assert_eq!(seen, want);
    }

    #[test]
    fn a_pairing_the_daemon_forgot_reads_as_expired() {
        let (client, _) = mock_daemon(vec![
            ("200 OK", r#"{"state":"waiting"}"#),
            (
                "404 Not Found",
                r#"{"error":"pairing `pr_663b897fffa0e660` not found","code":"not_found"}"#,
            ),
        ]);
        let (nexts, outcome, _) = watch(&client, 5);
        assert_eq!(nexts.last(), Some(&Next::Stop));
        assert_eq!(outcome, Some(Outcome::Expired));

        let (client, _) = mock_daemon(vec![("200 OK", r#"{"state":"contested"}"#)]);
        let (_, outcome, _) = watch(&client, 5);
        assert_eq!(outcome, Some(Outcome::Contested));
    }
}
