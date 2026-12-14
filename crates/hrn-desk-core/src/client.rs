//! Blocking REST client for the daemon. Every mutating call goes through [`Client::post`],
//! which refuses to send anything when the client is read-only.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::endpoint::{DaemonEndpoint, Decision, Endpoint, EndpointSource};
use crate::http::{self, HttpError};
use crate::ops::MuxOp;
use crate::protocol::{
    ApprovalDecision, AttachmentDto, HealthDto, MuxConfigDto, RunFile, SendPromptRequest,
    SwitchTransportRequest, TabApproveRequest, TabAskAnswerRequest, TabCommand, TabDto,
    TabTransport, WorkspaceDto, is_valid_artifact_id,
};
use crate::remote::{
    CreatePairingRequest, DecidePairingRequest, DecidePairingResponse, DeviceInfo, PairingDto,
    PairingState, PairingStatusDto, RemoteConfigDto, RemoteRole, RemoteStatusDto,
    RevokeAllResponse,
};
use crate::update::{DaemonUpdate, ManagedRefusal};

/// Slack on top of `wait_ms` before a long-poll counts as a dead connection.
const LONG_POLL_SLACK: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum ClientError {
    ReadOnly(&'static str),
    /// No run file has been found yet.
    NoDaemon,
    Http(HttpError),
    Decode(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnly(what) => write!(f, "read-only session: {what} was not sent"),
            Self::NoDaemon => write!(f, "no daemon found"),
            Self::Http(err) => write!(f, "{err}"),
            Self::Decode(msg) => write!(f, "decode: {msg}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<HttpError> for ClientError {
    fn from(err: HttpError) -> Self {
        Self::Http(err)
    }
}

/// Why `POST /v1/update/stage` did not stage.
#[derive(Debug)]
pub enum StageError {
    /// A package manager owns the daemon binary; its update command, when the daemon sent one.
    Managed(Option<String>),
    Client(ClientError),
}

impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Managed(Some(cmd)) => write!(f, "installed by a package manager: run `{cmd}`"),
            Self::Managed(None) => write!(f, "installed by a package manager"),
            Self::Client(err) => write!(f, "{err}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactBody {
    pub mime: String,
    pub text: String,
    /// Bytes received, at most the requested limit.
    pub bytes: usize,
    pub truncated: bool,
}

/// Clones share one [`DaemonEndpoint`], so a switch reaches every stream and action.
#[derive(Clone, Debug)]
pub struct Client {
    endpoint: Arc<DaemonEndpoint>,
    read_only: bool,
}

impl Client {
    /// Pinned to this run file's address and token.
    pub fn new(run: &RunFile, read_only: bool) -> Self {
        Self::pinned(Endpoint::from(run), read_only)
    }

    pub fn pinned(endpoint: Endpoint, read_only: bool) -> Self {
        Self {
            endpoint: Arc::new(DaemonEndpoint::pinned(endpoint)),
            read_only,
        }
    }

    /// Follows `source`; the error says why no endpoint was found yet.
    pub fn discover(source: EndpointSource, read_only: bool) -> (Self, Option<String>) {
        let (endpoint, err) = DaemonEndpoint::discover(source);
        let client = Self {
            endpoint: Arc::new(endpoint),
            read_only,
        };
        (client, err)
    }

    /// The local daemon's data directory, when the endpoint came from a run file.
    pub fn data_dir(&self) -> Option<std::path::PathBuf> {
        self.endpoint.data_dir()
    }

    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn endpoint(&self) -> Result<Arc<Endpoint>, ClientError> {
        self.endpoint.current().ok_or(ClientError::NoDaemon)
    }

    pub fn generation(&self) -> u64 {
        self.endpoint.generation()
    }

    /// Re-reads the run file and swaps the endpoint in when it changed.
    pub fn rediscover(&self) -> Decision {
        self.endpoint.rediscover()
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let ep = self.endpoint()?;
        let resp = http::request(&ep.addr, &ep.token, "GET", path, None)?;
        serde_json::from_slice(&resp.body).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    fn post(
        &self,
        what: &'static str,
        path: &str,
        body: &impl Serialize,
    ) -> Result<(), ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly(what));
        }
        let body = serde_json::to_vec(body).map_err(|e| ClientError::Decode(e.to_string()))?;
        let ep = self.endpoint()?;
        http::request(&ep.addr, &ep.token, "POST", path, Some(&body))?;
        Ok(())
    }

    pub fn health(&self) -> Result<HealthDto, ClientError> {
        self.get("/v1/health")
    }

    /// Full body of a spilled tool output or diff, cut at `max_bytes`.
    pub fn artifact(
        &self,
        tab_id: &str,
        artifact_id: &str,
        max_bytes: usize,
    ) -> Result<ArtifactBody, ClientError> {
        if !is_valid_artifact_id(artifact_id) || !is_valid_artifact_id(tab_id) {
            return Err(ClientError::Decode(format!(
                "refusing artifact path {tab_id}/{artifact_id}"
            )));
        }
        let ep = self.endpoint()?;
        let resp = http::get_bounded(
            &ep.addr,
            &ep.token,
            &format!("/v1/mux/tabs/{tab_id}/artifacts/{artifact_id}"),
            "*/*",
            max_bytes,
        )?;
        Ok(ArtifactBody {
            mime: resp
                .content_type
                .map(|c| c.split(';').next().unwrap_or("").trim().to_owned())
                .unwrap_or_default(),
            text: String::from_utf8_lossy(&resp.body).into_owned(),
            bytes: resp.body.len(),
            truncated: resp.truncated,
        })
    }

    pub fn config(&self) -> Result<MuxConfigDto, ClientError> {
        self.get("/v1/mux/config")
    }

    pub fn config_raw(&self) -> Result<serde_json::Value, ClientError> {
        self.get("/v1/mux/config")
    }

    /// Replaces the daemon's `[mux]` section; it persists the file and applies it live.
    pub fn put_config(&self, config: &serde_json::Value) -> Result<serde_json::Value, ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly("settings"));
        }
        let body = serde_json::to_vec(config).map_err(|e| ClientError::Decode(e.to_string()))?;
        let ep = self.endpoint()?;
        let resp = http::request(&ep.addr, &ep.token, "PUT", "/v1/mux/config", Some(&body))?;
        serde_json::from_slice(&resp.body)
            .map_err(|e| ClientError::Decode(format!("/v1/mux/config: {e}")))
    }

    /// Runs a fleet operation and returns the daemon's JSON answer (`null` when empty).
    pub fn mux(&self, op: &MuxOp) -> Result<serde_json::Value, ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly(op.label()));
        }
        let req = op.request().map_err(ClientError::Decode)?;
        let body = req
            .body
            .map(|b| serde_json::to_vec(&b))
            .transpose()
            .map_err(|e| ClientError::Decode(e.to_string()))?;
        let ep = self.endpoint()?;
        let resp = http::request(&ep.addr, &ep.token, req.method, &req.path, body.as_deref())?;
        if resp.body.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| ClientError::Decode(format!("{}: {e}", req.path)))
    }

    pub fn workspaces(&self) -> Result<Vec<WorkspaceDto>, ClientError> {
        self.get("/v1/mux/workspaces")
    }

    pub fn tabs(&self) -> Result<Vec<TabDto>, ClientError> {
        self.get("/v1/mux/tabs")
    }

    pub fn tab(&self, tab_id: &str) -> Result<TabDto, ClientError> {
        self.get(&format!("/v1/mux/tabs/{tab_id}"))
    }

    pub fn send_prompt(
        &self,
        tab_id: &str,
        prompt: &str,
        notify_tab_id: Option<String>,
        client_msg_id: String,
        steer: bool,
    ) -> Result<(), ClientError> {
        self.send_prompt_with(
            tab_id,
            prompt,
            notify_tab_id,
            client_msg_id,
            steer,
            Vec::new(),
        )
    }

    pub fn send_prompt_with(
        &self,
        tab_id: &str,
        prompt: &str,
        notify_tab_id: Option<String>,
        client_msg_id: String,
        steer: bool,
        attachments: Vec<String>,
    ) -> Result<(), ClientError> {
        self.post(
            "prompt",
            &format!("/v1/mux/tabs/{tab_id}/prompt"),
            &SendPromptRequest {
                prompt: prompt.to_owned(),
                notify_tab_id,
                client_msg_id: Some(client_msg_id),
                mode: steer.then(|| "steer".to_owned()),
                attachments,
            },
        )
    }

    /// `POST /v1/mux/tabs/{id}/attachments` with the image bytes as the body.
    pub fn upload_attachment(
        &self,
        tab_id: &str,
        bytes: &[u8],
    ) -> Result<AttachmentDto, ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly("attachment"));
        }
        let path = format!("/v1/mux/tabs/{tab_id}/attachments");
        let ep = self.endpoint()?;
        let resp = http::request(&ep.addr, &ep.token, "POST", &path, Some(bytes))?;
        serde_json::from_slice(&resp.body).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    pub fn approve(
        &self,
        tab_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ClientError> {
        self.post(
            "approval",
            &format!("/v1/mux/tabs/{tab_id}/approve"),
            &TabApproveRequest {
                id: approval_id.to_owned(),
                decision,
            },
        )
    }

    /// Answers an `ask` form; `None` dismisses it.
    pub fn answer_ask(
        &self,
        tab_id: &str,
        ask_id: &str,
        answers: Option<serde_json::Value>,
    ) -> Result<(), ClientError> {
        self.post(
            "answer",
            &format!("/v1/mux/tabs/{tab_id}/ask"),
            &TabAskAnswerRequest {
                id: ask_id.to_owned(),
                answers,
            },
        )
    }

    pub fn command(&self, tab_id: &str, command: &TabCommand) -> Result<(), ClientError> {
        self.post(
            "command",
            &format!("/v1/mux/tabs/{tab_id}/command"),
            command,
        )
    }

    /// Interrupts the active turn of a structured tab.
    pub fn cancel(&self, tab_id: &str) -> Result<(), ClientError> {
        self.post(
            "cancel",
            &format!("/v1/mux/tabs/{tab_id}/cancel"),
            &serde_json::json!({}),
        )
    }

    pub fn switch_transport(
        &self,
        tab_id: &str,
        transport: TabTransport,
        force: bool,
    ) -> Result<(), ClientError> {
        self.post(
            "switch-transport",
            &format!("/v1/mux/tabs/{tab_id}/switch-transport"),
            &SwitchTransportRequest { transport, force },
        )
    }

    /// Sends `body` and decodes the answer. Mutating, so a read-only client refuses it.
    fn send_json<T: DeserializeOwned>(
        &self,
        what: &'static str,
        method: &str,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly(what));
        }
        let body = serde_json::to_vec(body).map_err(|e| ClientError::Decode(e.to_string()))?;
        let ep = self.endpoint()?;
        let resp = http::request(&ep.addr, &ep.token, method, path, Some(&body))?;
        serde_json::from_slice(&resp.body).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    /// `GET /v1/update`; `None` from a daemon that predates the route.
    pub fn update_status(&self) -> Result<Option<DaemonUpdate>, ClientError> {
        match self.get::<DaemonUpdate>("/v1/update") {
            Ok(status) => Ok(Some(status.sanitized())),
            Err(ClientError::Http(err)) if matches!(err.status(), Some(404 | 405)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// `POST /v1/update/check`: the daemon asks GitHub now.
    pub fn update_check(&self) -> Result<DaemonUpdate, ClientError> {
        self.send_json::<DaemonUpdate>(
            "update check",
            "POST",
            "/v1/update/check",
            &serde_json::json!({}),
        )
        .map(DaemonUpdate::sanitized)
    }

    /// `POST /v1/update/stage`: the daemon downloads and verifies `hrn.exe.new` next to its
    /// binary. It keeps running; nothing is replaced.
    pub fn update_stage(&self) -> Result<DaemonUpdate, StageError> {
        match self.send_json::<DaemonUpdate>(
            "update stage",
            "POST",
            "/v1/update/stage",
            &serde_json::json!({}),
        ) {
            Ok(status) => Ok(status.sanitized()),
            Err(ClientError::Http(HttpError::Status(409, body))) => {
                match serde_json::from_str::<ManagedRefusal>(&body) {
                    Ok(refusal) => match refusal.known_command() {
                        Ok(cmd) => Err(StageError::Managed(cmd)),
                        Err(_) => Err(StageError::Client(ClientError::Decode(
                            "the daemon sent an unexpected update command".into(),
                        ))),
                    },
                    Err(_) => Err(StageError::Client(ClientError::Http(HttpError::Status(
                        409, body,
                    )))),
                }
            }
            Err(ClientError::Http(HttpError::Api {
                status: 409, code, ..
            })) if code == "managed_install" => Err(StageError::Managed(None)),
            Err(err) => Err(StageError::Client(err)),
        }
    }

    pub fn remote(&self) -> Result<RemoteStatusDto, ClientError> {
        self.get("/v1/remote")
    }

    pub fn put_remote_config(
        &self,
        config: &RemoteConfigDto,
    ) -> Result<RemoteStatusDto, ClientError> {
        self.send_json("phone access", "PUT", "/v1/remote/config", config)
    }

    pub fn create_pairing(&self, role: RemoteRole) -> Result<PairingDto, ClientError> {
        let req = CreatePairingRequest {
            role: Some(role),
            ttl_secs: None,
        };
        self.send_json("pairing code", "POST", "/v1/remote/pairings", &req)
    }

    /// Waits up to `wait_ms` for the pairing to leave `seen`, then reports where it stands.
    /// Without `seen` the daemon compares against the state it last told any poller, so a
    /// second watcher (`hrn remote pair`) could make this call sleep through a change.
    pub fn pairing_status(
        &self,
        pairing_id: &str,
        wait_ms: u64,
        seen: Option<PairingState>,
    ) -> Result<PairingStatusDto, ClientError> {
        let mut path = format!("{}?wait_ms={wait_ms}", pairing_path(pairing_id)?);
        if let Some(seen) = seen {
            path.push_str("&seen=");
            path.push_str(seen.wire());
        }
        let ep = self.endpoint()?;
        let timeout = Duration::from_millis(wait_ms).saturating_add(LONG_POLL_SLACK);
        let resp = http::request_with_timeout(&ep.addr, &ep.token, "GET", &path, None, timeout)?;
        serde_json::from_slice(&resp.body).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    pub fn decide_pairing(
        &self,
        pairing_id: &str,
        req_id: &str,
        allow: bool,
    ) -> Result<PairingState, ClientError> {
        let path = format!("{}/decide", pairing_path(pairing_id)?);
        let req = DecidePairingRequest {
            req_id: req_id.to_owned(),
            allow,
        };
        let resp: DecidePairingResponse =
            self.send_json("pairing decision", "POST", &path, &req)?;
        Ok(resp.state)
    }

    /// Withdraws the QR code; the daemon wipes its secret.
    pub fn cancel_pairing(&self, pairing_id: &str) -> Result<(), ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly("pairing code"));
        }
        let path = pairing_path(pairing_id)?;
        let ep = self.endpoint()?;
        http::request(&ep.addr, &ep.token, "DELETE", &path, None)?;
        Ok(())
    }

    pub fn remote_devices(&self) -> Result<Vec<DeviceInfo>, ClientError> {
        self.get("/v1/remote/devices")
    }

    pub fn revoke_device(&self, device_id: &str) -> Result<(), ClientError> {
        self.post(
            "revoke",
            &format!("/v1/remote/devices/{device_id}/revoke"),
            &serde_json::json!({}),
        )
    }

    pub fn revoke_all_devices(&self) -> Result<RevokeAllResponse, ClientError> {
        self.send_json(
            "revoke",
            "POST",
            "/v1/remote/devices/revoke-all",
            &serde_json::json!({}),
        )
    }
}

fn pairing_path(pairing_id: &str) -> Result<String, ClientError> {
    if !is_valid_artifact_id(pairing_id) {
        return Err(ClientError::Decode(format!(
            "refusing pairing id {pairing_id:?}"
        )));
    }
    Ok(format!("/v1/remote/pairings/{pairing_id}"))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::mpsc;

    use super::*;
    use crate::protocol::ApprovalGrantScope;

    fn run_file(addr: String) -> RunFile {
        RunFile {
            pid: 1,
            addr,
            token: "t".into(),
            host_key: String::new(),
            started_at_ms: 0,
            protocol_version: 2,
            capabilities: Vec::new(),
        }
    }

    /// Answers one request with `status` and `body`, and hands back the raw request.
    fn serve_once(status: &'static str, body: &'static str) -> (String, mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            let head_end = loop {
                if let Some(i) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            };
            let head = String::from_utf8_lossy(&seen[..head_end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while seen.len() < head_end + len {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&seen).into_owned());
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.shutdown(std::net::Shutdown::Write);
            let _ = sock.read(&mut buf);
        });
        (addr, rx)
    }

    #[test]
    fn daemon_update_routes_tolerate_old_daemons_and_managed_installs() {
        let (addr, _) = serve_once("404 Not Found", r#"{"error":"no route"}"#);
        let client = Client::new(&run_file(addr), true);
        assert_eq!(client.update_status().unwrap(), None);

        let (addr, seen) = serve_once(
            "200 OK",
            r#"{"current":"0.1.4","latest":"0.1.5","update_available":true,"install_method":"standalone","staged":null}"#,
        );
        let client = Client::new(&run_file(addr), true);
        let st = client.update_status().unwrap().unwrap();
        assert_eq!(st.available(), Some("0.1.5"));
        assert!(
            seen.recv()
                .unwrap()
                .starts_with("GET /v1/update HTTP/1.1\r\n")
        );

        let (addr, seen) = serve_once(
            "409 Conflict",
            r#"{"error":"managed_install","command":"scoop update hrn"}"#,
        );
        let client = Client::new(&run_file(addr), false);
        match client.update_stage() {
            Err(StageError::Managed(cmd)) => assert_eq!(cmd.as_deref(), Some("scoop update hrn")),
            other => panic!("{other:?}"),
        }
        assert!(
            seen.recv()
                .unwrap()
                .starts_with("POST /v1/update/stage HTTP/1.1\r\n")
        );

        let (addr, _) = serve_once(
            "200 OK",
            r#"{"current":"0.1.4","latest":"0.1.5","staged":{"version":"0.1.5","path":"C:\\h\\hrn.exe.new"}}"#,
        );
        let client = Client::new(&run_file(addr), false);
        let st = client.update_stage().unwrap();
        assert_eq!(st.staged.unwrap().path, r"C:\h\hrn.exe.new");

        // Staging is a mutation; a read-only desk never sends it.
        let client = Client::new(&run_file("127.0.0.1:1".into()), true);
        assert!(matches!(
            client.update_stage(),
            Err(StageError::Client(ClientError::ReadOnly(_)))
        ));
    }

    #[test]
    fn pairing_long_poll_asks_for_the_wait_and_decodes_the_request() {
        let (addr, seen) = serve_once(
            "200 OK",
            r#"{"state":"confirm","request":{"req_id":"rq_1","label":"iPhone - Safari","platform":"ios-pwa","code":"482913"}}"#,
        );
        // A read-only desk still watches pairings; only deciding is a mutation.
        let client = Client::new(&run_file(addr), true);
        let st = client.pairing_status("pr_1", 25_000, None).unwrap();
        assert_eq!(st.state, PairingState::Confirm);
        assert_eq!(st.request.unwrap().code_display(), "482 913");
        let req = seen.recv().unwrap();
        assert!(
            req.starts_with("GET /v1/remote/pairings/pr_1?wait_ms=25000 HTTP/1.1\r\n"),
            "{req}"
        );

        let (addr, seen) = serve_once("200 OK", r#"{"state":"granted","device_id":"dev_1"}"#);
        let client = Client::new(&run_file(addr), true);
        let st = client
            .pairing_status("pr_1", 25_000, Some(PairingState::Confirm))
            .unwrap();
        assert_eq!(st.state, PairingState::Granted);
        let req = seen.recv().unwrap();
        assert!(
            req.starts_with("GET /v1/remote/pairings/pr_1?wait_ms=25000&seen=confirm HTTP/1.1\r\n"),
            "{req}"
        );
    }

    #[test]
    fn decide_posts_the_request_id_and_returns_the_state() {
        let (addr, seen) = serve_once("200 OK", r#"{"state":"granted"}"#);
        let client = Client::new(&run_file(addr), false);
        assert_eq!(
            client.decide_pairing("pr_1", "rq_1", true).unwrap(),
            PairingState::Granted
        );
        let req = seen.recv().unwrap();
        assert!(req.starts_with("POST /v1/remote/pairings/pr_1/decide HTTP/1.1\r\n"));
        let body: serde_json::Value =
            serde_json::from_str(req.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body, serde_json::json!({"req_id":"rq_1","allow":true}));
    }

    #[test]
    fn cancel_deletes_the_pairing_without_a_body() {
        let (addr, seen) = serve_once("204 No Content", "");
        let client = Client::new(&run_file(addr), false);
        client.cancel_pairing("pr_1").unwrap();
        let req = seen.recv().unwrap();
        assert!(req.starts_with("DELETE /v1/remote/pairings/pr_1 HTTP/1.1\r\n"));
        assert!(!req.to_ascii_lowercase().contains("content-length"));
    }

    #[test]
    fn pairing_ids_never_reach_the_path_unchecked() {
        let client = Client::new(&run_file("127.0.0.1:9".into()), false);
        for bad in ["", "../devices", "pr_1?x=1", "pr 1"] {
            assert!(matches!(
                client.pairing_status(bad, 0, None),
                Err(ClientError::Decode(_))
            ));
        }
    }

    #[test]
    fn read_only_client_never_touches_the_network() {
        // Nothing listens here; a real request would fail with an io error instead.
        let client = Client::new(&run_file("127.0.0.1:9".into()), true);
        assert!(matches!(
            client.send_prompt("tab_1", "hi", None, "m1".into(), false),
            Err(ClientError::ReadOnly("prompt"))
        ));
        assert!(matches!(
            client.approve(
                "tab_1",
                "ap_1",
                ApprovalDecision::Approve {
                    scope: ApprovalGrantScope::Once
                }
            ),
            Err(ClientError::ReadOnly("approval"))
        ));
        assert!(matches!(
            client.switch_transport("tab_1", TabTransport::Pty, false),
            Err(ClientError::ReadOnly("switch-transport"))
        ));
        assert!(matches!(
            client.answer_ask("tab_1", "ask_1", None),
            Err(ClientError::ReadOnly("answer"))
        ));
        assert!(matches!(
            client.put_config(&serde_json::json!({})),
            Err(ClientError::ReadOnly("settings"))
        ));
        assert!(matches!(
            client.mux(&MuxOp::PruneTabs),
            Err(ClientError::ReadOnly("prune exited"))
        ));
        assert!(matches!(
            client.create_pairing(RemoteRole::Control),
            Err(ClientError::ReadOnly("pairing code"))
        ));
        assert!(matches!(
            client.put_remote_config(&RemoteConfigDto::default()),
            Err(ClientError::ReadOnly("phone access"))
        ));
        assert!(matches!(
            client.revoke_all_devices(),
            Err(ClientError::ReadOnly("revoke"))
        ));
        assert!(matches!(
            client.decide_pairing("pr_1", "rq_1", true),
            Err(ClientError::ReadOnly("pairing decision"))
        ));
        assert!(matches!(
            client.cancel_pairing("pr_1"),
            Err(ClientError::ReadOnly("pairing code"))
        ));
    }
}
