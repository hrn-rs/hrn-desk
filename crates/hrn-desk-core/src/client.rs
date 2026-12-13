//! Blocking REST client for the daemon. Every mutating call goes through [`Client::post`],
//! which refuses to send anything when the client is read-only.

use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::endpoint::{DaemonEndpoint, Decision, Endpoint, EndpointSource};
use crate::http::{self, HttpError};
use crate::ops::MuxOp;
use crate::protocol::{
    ApprovalDecision, HealthDto, MuxConfigDto, RunFile, SendPromptRequest, SwitchTransportRequest,
    TabApproveRequest, TabAskAnswerRequest, TabCommand, TabDto, TabTransport, WorkspaceDto,
    is_valid_artifact_id,
};
use crate::remote::{
    CreatePairingRequest, DeviceInfo, PairingDto, RemoteConfigDto, RemoteRole, RemoteStatusDto,
    RevokeAllResponse,
};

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
        self.post(
            "prompt",
            &format!("/v1/mux/tabs/{tab_id}/prompt"),
            &SendPromptRequest {
                prompt: prompt.to_owned(),
                notify_tab_id,
                client_msg_id: Some(client_msg_id),
                mode: steer.then(|| "steer".to_owned()),
            },
        )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ApprovalGrantScope;

    #[test]
    fn read_only_client_never_touches_the_network() {
        let run = RunFile {
            pid: 1,
            // Nothing listens here; a real request would fail with an io error instead.
            addr: "127.0.0.1:9".into(),
            token: "t".into(),
            host_key: String::new(),
            started_at_ms: 0,
            protocol_version: 2,
            capabilities: Vec::new(),
        };
        let client = Client::new(&run, true);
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
    }
}
