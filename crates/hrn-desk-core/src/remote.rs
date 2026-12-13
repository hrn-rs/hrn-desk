//! Phone access (`/v1/remote*`): wire types vendored from `hrn_edge_ipc::remote_admin` and
//! the module grid of a pairing QR code.

use base64::Engine;
use serde::{Deserialize, Serialize};

/// Daemon capability for `/v1/remote*`.
pub const CAP_REMOTE_PAIRING: &str = "remote_pairing";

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
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCandidate {
    pub kind: String,
    pub ip: String,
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
    pub url: String,
    #[serde(default)]
    pub alt_urls: Vec<String>,
    #[serde(default)]
    pub deep_link: String,
    pub expires_ms: u64,
    pub role: RemoteRole,
    pub qr: QrDto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub role: RemoteRole,
    pub created_ms: u64,
    pub last_seen_ms: u64,
    pub expires_ms: u64,
    #[serde(default)]
    pub last_ip: Option<String>,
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
}
