//! Fleet operations of `hrn mux` (workspaces, tabs, prune, interrupt) as plain values, so the
//! live client, the mock daemon and the tests all build the same requests.

use base64::Engine;
use serde_json::Value;

use crate::protocol::{
    AgentDriverKind, CAP_PROMPT_QUEUE, CAP_TAB_EVENTS_SSE, CreateTabRequest,
    CreateWorkspaceRequest, DaemonCaps, PtyInputRequest, RestartTabRequest, StructuredProtocol,
    TabDto, TabRole, TabStatus, TabTransport, is_valid_artifact_id,
};

/// The New tab "Transport" choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransportChoice {
    #[default]
    Auto,
    Pty,
    Structured,
}

impl TransportChoice {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Pty, Self::Structured];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Pty => "Terminal",
            Self::Structured => "Structured",
        }
    }

    pub const fn available(self, driver: AgentDriverKind) -> bool {
        !matches!(self, Self::Structured) || StructuredProtocol::for_driver(driver).is_some()
    }

    /// What goes into `CreateTabRequest::transport`; `Auto` leaves it to the daemon.
    pub fn transport(self, driver: AgentDriverKind) -> Result<Option<TabTransport>, &'static str> {
        match self {
            Self::Auto => Ok(None),
            Self::Pty => Ok(Some(TabTransport::Pty)),
            Self::Structured => StructuredProtocol::for_driver(driver)
                .map(|protocol| Some(TabTransport::Structured { protocol }))
                .ok_or("A shell has no structured transport."),
        }
    }
}

/// Only the structured-events daemon reads `transport` on create; the old one would ignore it.
pub fn offers_transport(caps: &DaemonCaps, mock: bool) -> bool {
    mock || caps.structured_daemon()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MuxOp {
    CreateWorkspace(CreateWorkspaceRequest),
    RenameWorkspace {
        id: String,
        name: String,
    },
    CloseWorkspace {
        id: String,
    },
    CreateTab(CreateTabRequest),
    RenameTab {
        id: String,
        title: String,
    },
    RestartTab {
        id: String,
        req: RestartTabRequest,
    },
    CloseTab {
        id: String,
    },
    PruneTabs,
    /// Interrupts the running turn; structured-era daemons only.
    Cancel {
        id: String,
    },
    /// Raw bytes into a PTY pane, the interrupt path on daemons without `/cancel`.
    PaneInput {
        pane_id: String,
        bytes: Vec<u8>,
    },
    /// Drops a prompt from the daemon's queue for tab `id`.
    CancelQueued {
        id: String,
        queued_id: String,
    },
    /// Moves a daemon-queued prompt to the front and interrupts the running turn.
    SteerQueued {
        id: String,
        queued_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MuxRequest {
    pub method: &'static str,
    pub path: String,
    pub body: Option<Value>,
}

fn post(path: String, body: Value) -> MuxRequest {
    MuxRequest {
        method: "POST",
        path,
        body: Some(body),
    }
}

fn to_value(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

impl MuxOp {
    /// Ids that end up in the request path. Validated so a hostile title or id can never
    /// reach another route.
    fn path_ids(&self) -> Vec<&str> {
        match self {
            Self::RenameWorkspace { id, .. }
            | Self::CloseWorkspace { id }
            | Self::RenameTab { id, .. }
            | Self::RestartTab { id, .. }
            | Self::CloseTab { id }
            | Self::Cancel { id } => vec![id],
            Self::PaneInput { pane_id, .. } => vec![pane_id],
            Self::CancelQueued { id, queued_id } | Self::SteerQueued { id, queued_id } => {
                vec![id, queued_id]
            }
            Self::CreateWorkspace(_) | Self::CreateTab(_) | Self::PruneTabs => Vec::new(),
        }
    }

    pub fn request(&self) -> Result<MuxRequest, String> {
        if let Some(bad) = self
            .path_ids()
            .into_iter()
            .find(|id| !is_valid_artifact_id(id))
        {
            return Err(format!("refusing id {bad:?}"));
        }
        Ok(match self {
            Self::CreateWorkspace(req) => post("/v1/mux/workspaces".into(), to_value(req)),
            Self::RenameWorkspace { id, name } => post(
                format!("/v1/mux/workspaces/{id}/rename"),
                serde_json::json!({ "name": name }),
            ),
            Self::CloseWorkspace { id } => post(
                format!("/v1/mux/workspaces/{id}/close"),
                serde_json::json!({}),
            ),
            Self::CreateTab(req) => post("/v1/mux/tabs".into(), to_value(req)),
            Self::RenameTab { id, title } => post(
                format!("/v1/mux/tabs/{id}/rename"),
                serde_json::json!({ "title": title }),
            ),
            Self::RestartTab { id, req } => {
                post(format!("/v1/mux/tabs/{id}/restart"), to_value(req))
            }
            Self::CloseTab { id } => {
                post(format!("/v1/mux/tabs/{id}/close"), serde_json::json!({}))
            }
            Self::PruneTabs => post("/v1/mux/tabs/prune".into(), serde_json::json!({})),
            Self::Cancel { id } => post(format!("/v1/mux/tabs/{id}/cancel"), serde_json::json!({})),
            Self::PaneInput { pane_id, bytes } => post(
                format!("/v1/mux/panes/{pane_id}/input"),
                to_value(&PtyInputRequest {
                    data_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                }),
            ),
            Self::CancelQueued { id, queued_id } => MuxRequest {
                method: "DELETE",
                path: format!("/v1/mux/tabs/{id}/queue/{queued_id}"),
                body: None,
            },
            Self::SteerQueued { id, queued_id } => post(
                format!("/v1/mux/tabs/{id}/queue/{queued_id}/steer"),
                serde_json::json!({}),
            ),
        })
    }

    /// Daemon capability the route needs, when older daemons lack it.
    pub const fn needs(&self) -> Option<&'static str> {
        match self {
            Self::Cancel { .. } => Some(CAP_TAB_EVENTS_SSE),
            Self::CancelQueued { .. } | Self::SteerQueued { .. } => Some(CAP_PROMPT_QUEUE),
            _ => None,
        }
    }

    /// Short verb for toasts.
    pub fn label(&self) -> &'static str {
        match self {
            Self::CreateWorkspace(_) => "new workspace",
            Self::RenameWorkspace { .. } => "rename workspace",
            Self::CloseWorkspace { .. } => "close workspace",
            Self::CreateTab(req) if req.role == TabRole::Subdirector => "spawn sub-director",
            Self::CreateTab(_) => "new tab",
            Self::RenameTab { .. } => "rename",
            Self::RestartTab { .. } => "restart",
            Self::CloseTab { .. } => "close",
            Self::PruneTabs => "prune exited",
            Self::Cancel { .. } | Self::PaneInput { .. } => "stop",
            Self::CancelQueued { .. } => "cancel queued prompt",
            Self::SteerQueued { .. } => "steer",
        }
    }
}

/// How to stop the tab's current turn on this daemon: `/cancel` where it exists, otherwise
/// Ctrl+C into the pane, which is what `/cancel` itself does for PTY tabs.
pub fn interrupt_op(tab: &TabDto, caps: &DaemonCaps) -> Option<MuxOp> {
    if caps.has(CAP_TAB_EVENTS_SSE) {
        return Some(MuxOp::Cancel { id: tab.id.clone() });
    }
    tab.has_pty().then(|| MuxOp::PaneInput {
        pane_id: tab.pane_id.clone(),
        bytes: vec![
            if matches!(tab.driver, AgentDriverKind::Hrn | AgentDriverKind::Agy) {
                0x1b
            } else {
                0x03
            },
        ],
    })
}

/// What `POST /v1/mux/tabs/prune` closes: exited or errored sessions, never orchestrators.
pub fn is_prunable(tab: &TabDto) -> bool {
    matches!(tab.status, TabStatus::Exited | TabStatus::Error)
        && !matches!(
            tab.effective_role(),
            TabRole::Director | TabRole::Subdirector
        )
}

/// Turn in flight: closing it loses work, so the UI asks first.
pub fn is_busy(tab: &TabDto) -> bool {
    matches!(
        tab.status,
        TabStatus::Working | TabStatus::WaitingInput | TabStatus::Starting
    )
}

/// Trimmed form field, `None` when blank so the daemon picks its default.
pub fn optional(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AgentDriverKind;

    fn tab(json: Value) -> TabDto {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn create_tab_body_omits_empty_fields() {
        let op = MuxOp::CreateTab(CreateTabRequest {
            driver: AgentDriverKind::Agy,
            cwd: "C:/work/x".into(),
            workspace_id: Some("ws_1".into()),
            title: optional("  "),
            model: optional("gemini-3"),
            role: TabRole::Session,
            initial_prompt: None,
            transport: None,
            auto_approve: None,
        });
        let req = op.request().unwrap();
        assert_eq!((req.method, req.path.as_str()), ("POST", "/v1/mux/tabs"));
        assert_eq!(
            req.body.unwrap(),
            serde_json::json!({"driver": "agy", "cwd": "C:/work/x", "workspace_id": "ws_1",
                "model": "gemini-3", "role": "session"})
        );
    }

    #[test]
    fn transport_choice_becomes_the_create_field() {
        assert_eq!(
            TransportChoice::Auto.transport(AgentDriverKind::Codex),
            Ok(None)
        );
        assert_eq!(
            TransportChoice::Pty.transport(AgentDriverKind::Shell),
            Ok(Some(TabTransport::Pty))
        );
        let op = MuxOp::CreateTab(CreateTabRequest {
            driver: AgentDriverKind::Hrn,
            cwd: "C:/w".into(),
            workspace_id: None,
            title: None,
            model: None,
            role: TabRole::Session,
            initial_prompt: None,
            transport: TransportChoice::Structured
                .transport(AgentDriverKind::Hrn)
                .unwrap(),
            auto_approve: None,
        });
        assert_eq!(
            op.request().unwrap().body.unwrap()["transport"],
            serde_json::json!({"kind": "structured", "protocol": "hrn_acp"})
        );
        assert!(
            TransportChoice::Structured
                .transport(AgentDriverKind::Shell)
                .is_err()
        );
        assert!(!TransportChoice::Structured.available(AgentDriverKind::Shell));
        assert!(TransportChoice::Structured.available(AgentDriverKind::Agy));
    }

    #[test]
    fn transport_is_offered_only_by_the_structured_daemon() {
        let old = DaemonCaps::from_list(&["file_diff".into()]);
        let new = DaemonCaps::from_list(&[CAP_TAB_EVENTS_SSE.into()]);
        assert!(!offers_transport(&old, false));
        assert!(offers_transport(&new, false));
        assert!(offers_transport(&DaemonCaps::default(), true));
    }

    #[test]
    fn every_driver_serializes_to_the_daemon_name() {
        let names: Vec<Value> = AgentDriverKind::ALL.iter().map(to_value).collect();
        assert_eq!(
            names,
            ["claude", "agy", "codex", "hrn", "shell"].map(Value::from)
        );
    }

    #[test]
    fn paths_and_bodies_match_the_daemon_routes() {
        let cases = [
            (
                MuxOp::CreateWorkspace(CreateWorkspaceRequest {
                    cwd: "C:/a".into(),
                    name: Some("A".into()),
                }),
                "/v1/mux/workspaces",
                serde_json::json!({"cwd": "C:/a", "name": "A"}),
            ),
            (
                MuxOp::RenameWorkspace {
                    id: "ws_1".into(),
                    name: "B".into(),
                },
                "/v1/mux/workspaces/ws_1/rename",
                serde_json::json!({"name": "B"}),
            ),
            (
                MuxOp::CloseWorkspace { id: "ws_1".into() },
                "/v1/mux/workspaces/ws_1/close",
                serde_json::json!({}),
            ),
            (
                MuxOp::RenameTab {
                    id: "tab_2".into(),
                    title: "t".into(),
                },
                "/v1/mux/tabs/tab_2/rename",
                serde_json::json!({"title": "t"}),
            ),
            (
                MuxOp::RestartTab {
                    id: "tab_2".into(),
                    req: RestartTabRequest::default(),
                },
                "/v1/mux/tabs/tab_2/restart",
                serde_json::json!({"fresh": false}),
            ),
            (
                MuxOp::CloseTab { id: "tab_2".into() },
                "/v1/mux/tabs/tab_2/close",
                serde_json::json!({}),
            ),
            (
                MuxOp::PruneTabs,
                "/v1/mux/tabs/prune",
                serde_json::json!({}),
            ),
            (
                MuxOp::Cancel { id: "tab_2".into() },
                "/v1/mux/tabs/tab_2/cancel",
                serde_json::json!({}),
            ),
            (
                MuxOp::PaneInput {
                    pane_id: "pane_9".into(),
                    bytes: vec![3],
                },
                "/v1/mux/panes/pane_9/input",
                serde_json::json!({"data_base64": "Aw=="}),
            ),
        ];
        for (op, path, body) in cases {
            let req = op.request().unwrap();
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, path);
            assert_eq!(req.body.unwrap(), body, "{path}");
        }
    }

    #[test]
    fn hostile_ids_never_build_a_request() {
        for id in ["../health", "tab 1", "", "a/b", "x?y=1"] {
            assert!(MuxOp::CloseTab { id: id.into() }.request().is_err(), "{id}");
        }
    }

    #[test]
    fn interrupt_falls_back_to_ctrl_c_on_old_daemons() {
        let pty = tab(
            serde_json::json!({"id": "tab_1", "title": "t", "driver": "claude",
            "status": "working", "pane_id": "pane_1"}),
        );
        let structured = tab(
            serde_json::json!({"id": "tab_2", "title": "t", "driver": "codex",
            "status": "working", "transport": {"kind": "structured", "protocol": "codex_app_server"}}),
        );
        let old = DaemonCaps::default();
        let new = DaemonCaps::from_list(&[CAP_TAB_EVENTS_SSE.to_owned()]);
        assert_eq!(
            interrupt_op(&pty, &old),
            Some(MuxOp::PaneInput {
                pane_id: "pane_1".into(),
                bytes: vec![3]
            })
        );
        assert_eq!(interrupt_op(&structured, &old), None);
        assert_eq!(
            interrupt_op(&pty, &new),
            Some(MuxOp::Cancel { id: "tab_1".into() })
        );
        assert_eq!(
            MuxOp::Cancel { id: "x".into() }.needs(),
            Some(CAP_TAB_EVENTS_SSE)
        );
    }

    #[test]
    fn prune_spares_orchestrators_and_live_tabs() {
        let mk = |status: &str, role: &str| {
            tab(
                serde_json::json!({"id": "t", "title": "t", "driver": "shell",
                "status": status, "role": role}),
            )
        };
        assert!(is_prunable(&mk("exited", "session")));
        assert!(is_prunable(&mk("error", "session")));
        assert!(!is_prunable(&mk("exited", "subdirector")));
        assert!(!is_prunable(&mk("idle", "session")));
    }
}
