//! Settings -> Remote: turn the daemon's phone listener on, pick its interface, show a pairing
//! QR code and revoke paired phones. Every call runs on a thread and comes back as
//! [`RemoteMsg`].

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    ClickEvent, ClipboardItem, Context, Div, ElementId, Focusable, FontWeight, SharedString,
    Window, div, hsla, px,
};
use hrn_desk_core::client::Client;
use hrn_desk_core::remote::{
    CAP_REMOTE_PAIRING, DeviceInfo, PairingDto, QrDto, RemoteBind, RemoteConfigDto, RemoteRole,
    RemoteStatusDto, ago,
};
use hrn_desk_core::streams::{CoreMsg, RemoteMsg};

use crate::desk::{Backend, Desk, now_ms};
use crate::settings::{SettingsState, button, error_line, group, info, note, row};
use crate::theme::{ICONS, W1, W2, W3, W4, W5, chip, fail, ink, mono, ok, tone, warn, warn_ink};
use crate::widgets::{Segment, field_box, segmented, switch, tip};

#[derive(Default)]
pub struct RemoteView {
    pub status: Option<RemoteStatusDto>,
    pub devices: Vec<DeviceInfo>,
    pub pairing: Option<PairingDto>,
    pub error: Option<String>,
    pub busy: bool,
    polling: bool,
}

/// Module edge in pixels; a 33-module code is about 200 px with its quiet zone.
const QR_MODULE: f32 = 5.;
const QR_QUIET: usize = 4;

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
            self.remote.pairing = None;
        }
        let emit = self.emit.clone();
        std::thread::spawn(move || {
            emit(CoreMsg::Remote(RemoteMsg::Status(
                client.put_remote_config(&config).map_err(|e| e.to_string()),
            )));
        });
        cx.notify();
    }

    fn show_pairing(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.remote_client() else {
            return;
        };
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

    fn revoke(&mut self, device_id: Option<String>, cx: &mut Context<Self>) {
        let Some(client) = self.remote_client() else {
            return;
        };
        let emit = self.emit.clone();
        std::thread::spawn(move || {
            let (label, error) = match device_id {
                Some(id) => (
                    "Phone disconnected".to_owned(),
                    client.revoke_device(&id).err(),
                ),
                None => match client.revoke_all_devices() {
                    Ok(r) => (format!("{} phones disconnected", r.revoked), None),
                    Err(e) => ("Disconnect all".to_owned(), Some(e)),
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
                self.remote.error = Some(err);
            }
            RemoteMsg::Devices(Ok(devices)) => {
                let paired = devices.len() > self.remote.devices.len();
                if paired && self.remote.pairing.is_some() {
                    self.remote.pairing = None;
                    self.show_toast("Phone paired".into(), cx);
                }
                if let Some(status) = self.remote.status.as_mut() {
                    status.devices_active = devices.len();
                }
                self.remote.devices = devices;
            }
            RemoteMsg::Devices(Err(err)) => self.remote.error = Some(err),
            RemoteMsg::Pairing(Ok(pairing)) => {
                self.remote.busy = false;
                self.remote.pairing = Some(pairing);
                self.poll_remote_devices(cx);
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

    /// While a code is on screen, watch for the phone that scans it.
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
                    "{n} phone{} paired \u{00B7} Settings, Remote",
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
        if !matches!(self.backend, Backend::Live(_)) {
            return body.child(note(
                "Phone access needs a live daemon; demo data stays in this window.",
            ));
        }
        if !self.store.caps.has(CAP_REMOTE_PAIRING) {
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
        let current_bind = RemoteBind::from_wire(&status.config.bind);
        let access = group("Phone access")
            .child(
                row(
                    "Allow phones",
                    Some("Serves the hrn phone app from this daemon. Phones pair with a one-time code and can be disconnected here at any time."),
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
            .child(
                row(
                    "Network",
                    Some("Tailscale keeps the link encrypted and private to your tailnet. Local network is plain HTTP."),
                )
                .child(segmented(
                    "remote-bind",
                    RemoteBind::ALL
                        .iter()
                        .map(|b| {
                            let label = if *b == RemoteBind::Tailscale && !status.has_candidate("tailscale") {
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
                )),
            )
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
            .children(status.warning_text().map(|w| {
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
                            .text_size(px(12.))
                            .text_color(warn_ink())
                            .child(w),
                    )
            }))
            .children(self.remote.error.clone().map(error_line));
        let pair = enabled.then(|| self.pairing_group(read_only, cx));
        let devices = self.devices_group(read_only, cx);
        body.child(access).children(pair).child(devices)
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

    fn pairing_group(&self, read_only: bool, cx: &mut Context<Self>) -> Div {
        let group = group("Pair a phone");
        let Some(pairing) = self.remote.pairing.clone() else {
            return group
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
                            !read_only && !self.remote.busy,
                        )
                        .on_click(cx.listener(
                            |desk, _: &ClickEvent, _, cx| {
                                desk.show_pairing(cx);
                            },
                        )),
                    ),
                )
                .child(phone_app(cx));
        };
        let left = pairing.expires_ms.saturating_sub(now_ms()) / 1000;
        let url = pairing.url.clone();
        group.child(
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
                                .text_size(px(13.))
                                .text_color(ink(W1))
                                .child("Scan with the phone's camera"),
                        )
                        .child(div().text_size(px(12.)).text_color(ink(W3)).child(format!(
                            "{} access \u{00B7} expires in {}:{:02}",
                            pairing.role.label(),
                            left / 60,
                            left % 60
                        )))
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
                                .child(button("remote-pair-hide", "Hide", false, true).on_click(
                                    cx.listener(|desk, _: &ClickEvent, _, cx| {
                                        desk.remote.pairing = None;
                                        cx.notify();
                                    }),
                                )),
                        )
                        .child(phone_app(cx)),
                ),
        )
    }

    fn devices_group(&self, read_only: bool, cx: &mut Context<Self>) -> Div {
        let now = now_ms();
        let devices = &self.remote.devices;
        let mut group = group("Paired phones");
        if devices.is_empty() {
            return group.child(note("No phones paired."));
        }
        for d in devices {
            let id = d.id.clone();
            let seen = ago(now, d.last_seen_ms);
            let place = d.last_ip.clone().unwrap_or_default();
            group = group.child(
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
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(ink(W1))
                                            .child(d.name.clone()),
                                    )
                                    .child(chip(W3).child(d.role.label())),
                            )
                            .child(mono(11., W4).child(if place.is_empty() {
                                format!("last seen {seen}")
                            } else {
                                format!("last seen {seen} \u{00B7} {place}")
                            })),
                    )
                    .child(
                        button(
                            ElementId::Name(SharedString::from(format!("remote-revoke-{}", d.id))),
                            "Disconnect",
                            false,
                            !read_only,
                        )
                        .text_color(fail(0.95))
                        .on_click(cx.listener(
                            move |desk, _: &ClickEvent, _, cx| {
                                desk.revoke(Some(id.clone()), cx);
                            },
                        )),
                    ),
            );
        }
        group.child(
            div().flex().pt(px(4.)).child(
                button(
                    "remote-revoke-all",
                    "Disconnect all phones",
                    false,
                    !read_only,
                )
                .text_color(fail(0.95))
                .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| desk.revoke(None, cx))),
            ),
        )
    }
}

/// `http://100.64.0.7:4100/#pair=<code>` with the code shortened; the full link is in Copy.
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
                .text_size(px(12.5))
                .text_color(ink(W1))
                .hover(|s| s.underline())
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    cx.open_url(MOBILE_RELEASES);
                }))
                .child("Download Android app")
                .child(
                    div()
                        .font_family(ICONS)
                        .text_size(px(10.))
                        .text_color(ink(W3))
                        .child("\u{E8A7}"),
                ),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(ink(W4))
                .child("iPhone: open the link in Safari, Share, Add to Home Screen"),
        )
}

fn short_link(url: &str) -> String {
    match url.split_once("#pair=") {
        Some((base, code)) if code.len() > 10 => format!("{base}#pair={}\u{2026}", &code[..6]),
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

#[cfg(test)]
mod tests {
    use super::short_link;

    #[test]
    fn pairing_link_hides_most_of_the_code() {
        assert_eq!(
            short_link("http://100.64.0.7:4100/#pair=AbCdEfGhIjKlMnOp"),
            "http://100.64.0.7:4100/#pair=AbCdEf\u{2026}"
        );
        assert_eq!(short_link("http://h/#pair=abc"), "http://h/#pair=abc");
    }
}
