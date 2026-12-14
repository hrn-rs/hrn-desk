//! Phone access (`/v1/remote*`): wire types vendored from `hrn_edge_ipc::remote_admin` and
//! the module grid of a pairing QR code.

use base64::Engine;
use serde::{Deserialize, Serialize};

/// Daemon capability for `/v1/remote*`.
pub const CAP_REMOTE_PAIRING: &str = "remote_pairing";
/// The daemon speaks `pq-e2ee-v1`: commit-reveal pairing, device kinds and routes.
pub const CAP_REMOTE_E2EE_V1: &str = "remote_e2ee_v1";
pub const CAP_REMOTE_RELAY_V2: &str = "remote_relay_v2";

/// How long one pairing long-poll asks the daemon to hold its answer.
pub const PAIRING_WAIT_MS: u64 = 25_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteRole {
    View,
    #[default]
    Control,
}

impl RemoteRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::View => "View only",
            Self::Control => "Control",
        }
    }
}

/// Which interface the phone listener binds to; the daemon also takes a literal IP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteBind {
    Tailscale,
    Lan,
    Loopback,
}

impl RemoteBind {
    pub const ALL: [Self; 3] = [Self::Tailscale, Self::Lan, Self::Loopback];

    pub const fn wire(self) -> &'static str {
        match self {
            Self::Tailscale => "tailscale",
            Self::Lan => "lan",
            Self::Loopback => "loopback",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Tailscale => "Tailscale",
            Self::Lan => "Local network",
            Self::Loopback => "This computer",
        }
    }

    pub fn from_wire(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.wire() == s)
    }
}

/// A path a phone takes to this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteRoute {
    Lan,
    Tailscale,
    Relay,
    #[serde(other)]
    Unknown,
}

impl RemoteRoute {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lan => "Same Wi-Fi",
            Self::Tailscale => "Tailscale",
            Self::Relay => "Anywhere",
            Self::Unknown => "Unknown",
        }
    }
}

/// Which routes the daemon offers phones. The daemon treats a missing toggle as on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRoutes {
    #[serde(default = "yes")]
    pub lan: bool,
    #[serde(default = "yes")]
    pub tailscale: bool,
    #[serde(default = "yes")]
    pub relay: bool,
}

const fn yes() -> bool {
    true
}

impl Default for RemoteRoutes {
    fn default() -> Self {
        Self {
            lan: true,
            tailscale: true,
            relay: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub public_url: String,
    #[serde(default = "default_pair_ttl_secs")]
    pub pair_ttl_secs: u64,
    #[serde(default)]
    pub default_role: RemoteRole,
    /// `None` from a daemon without `remote_e2ee_v1`; left out of a PUT so it keeps its value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<RemoteRoutes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Write-only: the daemon never echoes it, so it is `None` in every status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_bearer: Option<bool>,
}

fn default_bind() -> String {
    "tailscale".into()
}

const fn default_pair_ttl_secs() -> u64 {
    300
}

impl Default for RemoteConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_bind(),
            port: 0,
            public_url: String::new(),
            pair_ttl_secs: default_pair_ttl_secs(),
            default_role: RemoteRole::Control,
            routes: None,
            relay_url: None,
            relay_token: None,
            legacy_bearer: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCandidate {
    pub kind: String,
    pub ip: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayState {
    #[default]
    Off,
    Connecting,
    Connected,
    Error,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayStatusDto {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub state: RelayState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStatusDto {
    pub config: RemoteConfigDto,
    #[serde(default)]
    pub bound: Option<String>,
    #[serde(default)]
    pub candidates: Vec<RemoteCandidate>,
    #[serde(default)]
    pub devices_active: usize,
    #[serde(default)]
    pub warning: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RelayStatusDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_bearer: Option<bool>,
}

impl RemoteStatusDto {
    pub fn has_candidate(&self, kind: &str) -> bool {
        self.candidates.iter().any(|c| c.kind == kind)
    }

    /// The daemon's warning code in words.
    pub fn warning_text(&self) -> Option<&'static str> {
        match self.warning.as_deref()? {
            "plain_http_lan" => Some(
                "Plain HTTP on the local network: anyone on this Wi-Fi can read the traffic. Prefer Tailscale.",
            ),
            "plain_http_public_url" => Some(
                "The public URL is plain HTTP. Put it behind HTTPS before using it off this network.",
            ),
            _ => Some("The daemon reported a transport warning."),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePairingRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RemoteRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

/// Module grid, row-major, most significant bit first, base64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QrDto {
    pub size: usize,
    pub modules_b64: String,
}

impl QrDto {
    /// Dark modules as `(y, x_start, run_len)` horizontal runs, ready to paint; `None` when the
    /// payload does not cover `size * size` bits.
    pub fn dark_runs(&self) -> Option<Vec<(usize, usize, usize)>> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.modules_b64)
            .ok()?;
        if self.size == 0 || bytes.len() * 8 < self.size * self.size {
            return None;
        }
        let dark = |i: usize| bytes.get(i / 8).is_some_and(|b| b & (0x80 >> (i % 8)) != 0);
        let mut runs = Vec::new();
        for y in 0..self.size {
            let mut x = 0;
            while x < self.size {
                if dark(y * self.size + x) {
                    let start = x;
                    while x < self.size && dark(y * self.size + x) {
                        x += 1;
                    }
                    runs.push((y, start, x - start));
                } else {
                    x += 1;
                }
            }
        }
        Some(runs)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingDto {
    /// Handle for the long-poll, decide and cancel calls; `None` from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub url: String,
    #[serde(default)]
    pub alt_urls: Vec<String>,
    #[serde(default)]
    pub deep_link: String,
    pub expires_ms: u64,
    #[serde(default)]
    pub role: RemoteRole,
    pub qr: QrDto,
    /// The route the QR link bootstraps over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<RemoteRoute>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingState {
    Waiting,
    Confirm,
    Granted,
    Denied,
    Expired,
    Contested,
    /// The phone dropped mid-pairing; the same QR still works until it expires.
    Interrupted,
    #[serde(other)]
    Unknown,
}

impl PairingState {
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Confirm => "confirm",
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Contested => "contested",
            Self::Interrupted => "interrupted",
            Self::Unknown => "unknown",
        }
    }

    /// No later poll can change the outcome: the QR is burned or gone.
    pub const fn is_final(self) -> bool {
        matches!(
            self,
            Self::Granted | Self::Denied | Self::Expired | Self::Contested
        )
    }
}

/// A phone that finished the handshake and waits for Allow or Deny.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRequestDto {
    pub req_id: String,
    pub label: String,
    #[serde(default)]
    pub platform: String,
    /// Six digits, both screens show the same; the daemon may send it as a number.
    #[serde(deserialize_with = "code_digits")]
    pub code: String,
}

impl PairingRequestDto {
    /// "482 913".
    pub fn code_display(&self) -> String {
        let c = &self.code;
        if c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit()) {
            format!("{} {}", &c[..3], &c[3..])
        } else {
            c.clone()
        }
    }
}

fn code_digits<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Code {
        Num(u32),
        Text(String),
    }
    Ok(match Code::deserialize(d)? {
        Code::Num(n) => format!("{n:06}"),
        Code::Text(s) => s,
    })
}

/// `GET /v1/remote/pairings/{id}?wait_ms=`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingStatusDto {
    pub state: PairingState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<PairingRequestDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecidePairingRequest {
    pub req_id: String,
    pub allow: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecidePairingResponse {
    pub state: PairingState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    E2ee,
    Legacy,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    /// Granted, but the phone has not come back with its new key yet.
    Pending,
    Active,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub role: RemoteRole,
    pub created_ms: u64,
    pub last_seen_ms: u64,
    /// Legacy bearer devices only; an e2ee device lasts until it is removed.
    #[serde(default)]
    pub expires_ms: u64,
    #[serde(default)]
    pub last_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<DeviceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<DeviceState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_route: Option<RemoteRoute>,
    /// What the phone said it is when it paired, e.g. `ios-pwa` or `android`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeAllResponse {
    pub revoked: usize,
}

/// "just now", "4 min ago", "3 h ago", "2 d ago".
pub fn ago(now_ms: u64, then_ms: u64) -> String {
    let secs = now_ms.saturating_sub(then_ms) / 1000;
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parses_the_daemon_shape() {
        let raw = r#"{"config":{"enabled":true,"bind":"lan","port":4100,"public_url":"","pair_ttl_secs":300,"default_role":"control"},"bound":"10.0.0.5:4100","candidates":[{"kind":"loopback","ip":"127.0.0.1"},{"kind":"lan","ip":"10.0.0.5"}],"devices_active":2,"warning":"plain_http_lan"}"#;
        let st: RemoteStatusDto = serde_json::from_str(raw).expect("status");
        assert!(st.config.enabled);
        assert_eq!(
            RemoteBind::from_wire(&st.config.bind),
            Some(RemoteBind::Lan)
        );
        assert_eq!(st.devices_active, 2);
        assert!(st.has_candidate("lan") && !st.has_candidate("tailscale"));
        assert!(st.warning_text().is_some_and(|w| w.contains("Tailscale")));
        let off: RemoteStatusDto =
            serde_json::from_str(r#"{"config":{},"candidates":[],"devices_active":0}"#)
                .expect("off");
        assert_eq!(off.config, RemoteConfigDto::default());
        assert_eq!(off.warning_text(), None);
    }

    #[test]
    fn qr_runs_unpack_msb_first_row_major() {
        // 3x3: row 0 = 1 1 0, row 1 = 0 0 0, row 2 = 1 0 1 -> bits 110000101 -> 0xC2 0x80
        let qr = QrDto {
            size: 3,
            modules_b64: base64::engine::general_purpose::STANDARD.encode([0xC2u8, 0x80]),
        };
        assert_eq!(qr.dark_runs(), Some(vec![(0, 0, 2), (2, 0, 1), (2, 2, 1)]));
        let short = QrDto {
            size: 5,
            modules_b64: base64::engine::general_purpose::STANDARD.encode([0xFFu8]),
        };
        assert_eq!(short.dark_runs(), None);
    }

    #[test]
    fn pairing_and_devices_parse() {
        let p: PairingDto = serde_json::from_str(
            r#"{"url":"http://10.0.0.5:4100/#pair=abc","alt_urls":[],"deep_link":"hrn://pair?u=x&c=abc&fp=y","expires_ms":5,"role":"view","qr":{"size":21,"modules_b64":""}}"#,
        )
        .expect("pairing");
        assert_eq!(p.role, RemoteRole::View);
        let d: Vec<DeviceInfo> = serde_json::from_str(
            r#"[{"id":"dev_1","name":"Phone","role":"control","created_ms":1,"last_seen_ms":2,"expires_ms":3,"last_ip":"10.0.0.9"}]"#,
        )
        .expect("devices");
        assert_eq!(d[0].last_ip.as_deref(), Some("10.0.0.9"));
        assert_eq!(ago(200_000, 80_000), "2 min ago");
        assert_eq!(ago(1_000, 5_000), "just now");
    }

    /// Parses `raw`, writes it back and checks nothing was lost or invented.
    fn roundtrip<T>(raw: &str) -> T
    where
        T: serde::de::DeserializeOwned + Serialize + PartialEq + std::fmt::Debug,
    {
        let parsed: T = serde_json::from_str(raw).expect(raw);
        let written = serde_json::to_value(&parsed).expect("serialize");
        let want: serde_json::Value = serde_json::from_str(raw).expect("sample json");
        assert_eq!(written, want, "{raw}");
        assert_eq!(
            serde_json::from_value::<T>(written).expect("reparse"),
            parsed
        );
        parsed
    }

    // Samples follow REMOTE_TRANSPORT_ARCH_FINAL.md 4.6; swap in the daemon's test fixtures once
    // they exist.

    #[test]
    fn e2ee_status_carries_relay_routes_and_the_legacy_switch() {
        let st: RemoteStatusDto = roundtrip(
            r#"{"config":{"enabled":true,"bind":"lan","port":48787,"public_url":"","pair_ttl_secs":300,"default_role":"control","routes":{"lan":true,"tailscale":false,"relay":true},"relay_url":"https://relay.example.net","legacy_bearer":false},"bound":"192.168.1.20:48787","candidates":[{"kind":"lan","ip":"192.168.1.20"}],"devices_active":1,"warning":null,"error":null,"relay":{"url":"https://relay.example.net","state":"connected"},"legacy_bearer":false}"#,
        );
        let relay = st.relay.expect("relay");
        assert_eq!(relay.state, RelayState::Connected);
        assert_eq!(relay.error, None);
        assert_eq!(st.legacy_bearer, Some(false));
        assert_eq!(
            st.config.routes,
            Some(RemoteRoutes {
                lan: true,
                tailscale: false,
                relay: true
            })
        );
        assert_eq!(st.config.relay_token, None);

        let failing: RemoteStatusDto = roundtrip(
            r#"{"config":{"enabled":true,"bind":"lan","port":0,"public_url":"","pair_ttl_secs":300,"default_role":"view"},"bound":null,"candidates":[],"devices_active":0,"warning":null,"error":null,"relay":{"url":null,"state":"error","error":"401 operator token rejected"}}"#,
        );
        let relay = failing.relay.expect("relay");
        assert_eq!(relay.state, RelayState::Error);
        assert_eq!(relay.error.as_deref(), Some("401 operator token rejected"));

        for (wire, state) in [
            ("off", RelayState::Off),
            ("connecting", RelayState::Connecting),
            ("connected", RelayState::Connected),
            ("error", RelayState::Error),
            ("tunnelling", RelayState::Unknown),
        ] {
            let r: RelayStatusDto =
                serde_json::from_str(&format!(r#"{{"url":"x","state":"{wire}"}}"#)).expect(wire);
            assert_eq!(r.state, state);
        }
    }

    #[test]
    fn config_put_sends_the_relay_token_only_when_set() {
        let mut config = RemoteConfigDto::default();
        let old_shape = serde_json::to_value(&config).expect("old");
        assert_eq!(
            old_shape,
            serde_json::json!({"enabled":false,"bind":"tailscale","port":0,"public_url":"","pair_ttl_secs":300,"default_role":"control"})
        );
        config.routes = Some(RemoteRoutes {
            lan: true,
            tailscale: true,
            relay: true,
        });
        config.relay_url = Some("https://relay.example.net".into());
        config.relay_token = Some("op-token".into());
        config.legacy_bearer = Some(true);
        let put = serde_json::to_value(&config).expect("put");
        assert_eq!(
            put["routes"],
            serde_json::json!({"lan":true,"tailscale":true,"relay":true})
        );
        assert_eq!(put["relay_token"], "op-token");
        assert_eq!(put["legacy_bearer"], true);
        let back: RemoteConfigDto = serde_json::from_value(put).expect("back");
        assert_eq!(back, config);
    }

    #[test]
    fn e2ee_pairing_has_an_id_and_a_bootstrap_route() {
        let p: PairingDto = roundtrip(
            r#"{"id":"pr_7f3a","url":"https://relay.example.net/h/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA/#AQAAAAAAAAAAAAAAAAAAAAA","alt_urls":[],"deep_link":"","expires_ms":1765700000000,"role":"control","qr":{"size":41,"modules_b64":""},"route":"relay"}"#,
        );
        assert_eq!(p.id.as_deref(), Some("pr_7f3a"));
        assert_eq!(p.route, Some(RemoteRoute::Relay));
        let bare: PairingDto = serde_json::from_str(
            r#"{"id":"pr_1","url":"http://192.168.100.200:48787/#AQ","qr":{"size":33,"modules_b64":""},"expires_ms":9,"route":"lan"}"#,
        )
        .expect("spec minimum");
        assert_eq!(bare.role, RemoteRole::Control);
        assert_eq!(bare.route, Some(RemoteRoute::Lan));
    }

    #[test]
    fn pairing_long_poll_states() {
        for (wire, state, is_final) in [
            ("waiting", PairingState::Waiting, false),
            ("confirm", PairingState::Confirm, false),
            ("granted", PairingState::Granted, true),
            ("denied", PairingState::Denied, true),
            ("expired", PairingState::Expired, true),
            ("contested", PairingState::Contested, true),
            ("interrupted", PairingState::Interrupted, false),
        ] {
            let st: PairingStatusDto = roundtrip(&format!(r#"{{"state":"{wire}"}}"#));
            assert_eq!(st.state, state);
            assert_eq!(st.state.is_final(), is_final, "{wire}");
        }
        let unknown: PairingStatusDto =
            serde_json::from_str(r#"{"state":"handshaking"}"#).expect("unknown");
        assert_eq!(unknown.state, PairingState::Unknown);
        assert!(!unknown.state.is_final());

        let confirm: PairingStatusDto = roundtrip(
            r#"{"state":"confirm","request":{"req_id":"rq_2","label":"iPhone - Safari","platform":"ios-pwa","code":"482913"}}"#,
        );
        let req = confirm.request.expect("request");
        assert_eq!(req.label, "iPhone - Safari");
        assert_eq!(req.code_display(), "482 913");

        let granted: PairingStatusDto =
            roundtrip(r#"{"state":"granted","device_id":"dev_9f2c1a"}"#);
        assert_eq!(granted.device_id.as_deref(), Some("dev_9f2c1a"));
    }

    #[test]
    fn pairing_code_reads_as_six_digits_from_a_number_too() {
        let st: PairingStatusDto = serde_json::from_str(
            r#"{"state":"confirm","request":{"req_id":"rq_3","label":"Pixel 8 - hrn app","platform":"android","code":7}}"#,
        )
        .expect("numeric code");
        let req = st.request.expect("request");
        assert_eq!(req.code, "000007");
        assert_eq!(req.code_display(), "000 007");
        let odd = PairingRequestDto {
            code: "12345".into(),
            ..req
        };
        assert_eq!(odd.code_display(), "12345");
    }

    #[test]
    fn decide_shapes() {
        let req: DecidePairingRequest = roundtrip(r#"{"req_id":"rq_2","allow":true}"#);
        assert!(req.allow);
        let resp: DecidePairingResponse = roundtrip(r#"{"state":"denied"}"#);
        assert_eq!(resp.state, PairingState::Denied);
    }

    #[test]
    fn devices_carry_kind_state_and_last_route() {
        let d: Vec<DeviceInfo> = roundtrip(
            r#"[{"id":"dev_9f2c1a","name":"iPhone 15","role":"control","created_ms":1,"last_seen_ms":2,"expires_ms":0,"last_ip":null,"kind":"e2ee","state":"active","last_route":"relay"},
                {"id":"dev_2","name":"Pixel 8","role":"view","created_ms":1,"last_seen_ms":2,"expires_ms":0,"last_ip":null,"kind":"e2ee","state":"pending","last_route":"lan"},
                {"id":"dev_3","name":"Old phone","role":"control","created_ms":1,"last_seen_ms":2,"expires_ms":3,"last_ip":"10.0.0.9","kind":"legacy","state":"active","last_route":"tailscale"}]"#,
        );
        assert_eq!(d[0].kind, Some(DeviceKind::E2ee));
        assert_eq!(d[0].last_route.map(RemoteRoute::label), Some("Anywhere"));
        assert_eq!(d[1].state, Some(DeviceState::Pending));
        assert_eq!(d[1].last_route.map(RemoteRoute::label), Some("Same Wi-Fi"));
        assert_eq!(d[2].kind, Some(DeviceKind::Legacy));
        assert_eq!(d[2].last_route, Some(RemoteRoute::Tailscale));

        let minimal: DeviceInfo = serde_json::from_str(
            r#"{"id":"dev_4","name":"iPad","role":"view","created_ms":1,"last_seen_ms":2,"kind":"e2ee","state":"active"}"#,
        )
        .expect("no expiry, never seen on a route");
        assert_eq!(minimal.expires_ms, 0);
        assert_eq!(minimal.last_route, None);

        let future: DeviceInfo = serde_json::from_str(
            r#"{"id":"dev_5","name":"x","role":"view","created_ms":1,"last_seen_ms":2,"kind":"quic","state":"suspended","last_route":"p2p"}"#,
        )
        .expect("future values");
        assert_eq!(future.kind, Some(DeviceKind::Unknown));
        assert_eq!(future.state, Some(DeviceState::Unknown));
        assert_eq!(future.last_route, Some(RemoteRoute::Unknown));
    }
}
