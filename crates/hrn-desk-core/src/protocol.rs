//! Wire types of the `hrn` daemon mux API (`crates/edge/ipc/src/mux_protocol.rs` and
//! `crates/kernel`), mirrored leniently so one client reads both the ConPTY-era daemon
//! (`ec4ffe7`) and the W3/W4 structured engine. Every enum has an `Unknown` fallback and every
//! field added after `ec4ffe7` has a default.

use serde::{Deserialize, Serialize};

/// Contents of `<data dir>/run.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFile {
    pub pid: u32,
    pub addr: String,
    pub token: String,
    #[serde(default)]
    pub host_key: String,
    #[serde(default)]
    pub started_at_ms: u64,
    /// Absent before W0; such daemons speak protocol 1.
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

const fn default_protocol_version() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthDto {
    pub status: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub sessions: u64,
    /// Additive daemon feature flags; missing on daemons that predate them.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

pub const CAP_FILE_DIFF: &str = "file_diff";
pub const CAP_TOOL_DURATION: &str = "tool_duration";
pub const CAP_TOOL_STATUS: &str = "tool_status";
pub const CAP_PTY_JSONL_TRANSCRIPT: &str = "pty_jsonl_transcript";
pub const CAP_ARTIFACTS: &str = "artifacts";
pub const CAP_TAB_EVENTS_SSE: &str = "tab_events_sse";
pub const CAP_CONTEXT_WINDOW: &str = "context_window";
/// `/v1/mux/events` resumes from `after_seq` and reports gaps as `event: resync`.
pub const CAP_MUX_EVENTS_REPLAY: &str = "mux_events_replay";
/// Error bodies carry a stable `code`.
pub const CAP_TYPED_ERRORS: &str = "typed_errors";
/// A prompt to a busy structured tab waits in `TabDto::queued_prompts`, with cancel and steer
/// routes; PTY tabs still take it as type-ahead.
pub const CAP_PROMPT_QUEUE: &str = "prompt_queue";
/// `POST /v1/mux/tabs/{id}/attachments` and `SendPromptRequest::attachments`.
pub const CAP_ATTACHMENTS: &str = "attachments";

/// Largest image the daemon takes.
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// Largest document referenced by path from the composer (never copied into RAM or daemon storage).
pub const MAX_DOCUMENT_BYTES: usize = 512 * 1024 * 1024;
/// Most attachments one prompt may carry.
pub const MAX_PROMPT_ATTACHMENTS: usize = 8;

/// MIME type and extension of a PNG, JPEG, GIF or WebP image, from its leading bytes.
pub fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", "png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("image/gif", "gif"))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Some(("image/webp", "webp"))
    } else {
        None
    }
}

/// Splits the daemon's `[image: <path>]` lines off a prompt: the text without them, and the
/// paths in order.
pub fn split_image_markers(text: &str) -> (String, Vec<String>) {
    let (kept, images, _) = split_prompt_markers(text);
    (kept, images)
}

/// Splits `[image: <path>]` and `[file: <path>]` marker lines off a prompt: the text without
/// them, the image paths, and the document paths in order.
pub fn split_prompt_markers(text: &str) -> (String, Vec<String>, Vec<String>) {
    let mut images = Vec::new();
    let mut files = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_end();
        if let Some(path) = trimmed
            .strip_prefix("[image: ")
            .and_then(|rest| rest.strip_suffix(']'))
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            images.push(path.to_owned());
        } else if let Some(path) = trimmed
            .strip_prefix("[file: ")
            .and_then(|rest| rest.strip_suffix(']'))
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            files.push(path.to_owned());
        } else {
            kept.push(line);
        }
    }
    if images.is_empty() && files.is_empty() {
        return (text.to_owned(), images, files);
    }
    (kept.join("\n").trim_end().to_owned(), images, files)
}

/// Answer of `POST /v1/mux/tabs/{id}/attachments`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDto {
    pub id: String,
    pub mime: String,
    pub bytes: u64,
    pub path: String,
}

/// Feature flags of the connected daemon. An old daemon advertises none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DaemonCaps(std::collections::BTreeSet<String>);

impl DaemonCaps {
    pub fn from_list(list: &[String]) -> Self {
        Self(list.iter().map(|s| s.trim().to_owned()).collect())
    }

    pub fn has(&self, cap: &str) -> bool {
        self.0.contains(cap)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// The structured-events daemon: `transport` on tab create and the `ask` route.
    pub fn structured_daemon(&self) -> bool {
        self.has(CAP_TAB_EVENTS_SSE)
    }

    /// Whether an `ask` form of this tab can be answered from the desk.
    pub fn answers_asks(&self, tab: &TabDto) -> bool {
        self.structured_daemon()
            && tab.is_structured()
            && tab.capabilities.as_ref().is_some_and(|c| c.ask_form)
    }

    /// Whether this tab should get a typed event stream from the daemon.
    pub fn streams_tab(&self, tab: &TabDto) -> bool {
        tab.is_structured()
            || (self.has(CAP_PTY_JSONL_TRANSCRIPT)
                && tab.transport.is_pty()
                && matches!(tab.driver, AgentDriverKind::Claude | AgentDriverKind::Agy))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDto {
    pub id: String,
    #[serde(default)]
    pub index: usize,
    pub name: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentDriverKind {
    Claude,
    Codex,
    Agy,
    Hrn,
    Shell,
    #[serde(other)]
    Unknown,
}

impl AgentDriverKind {
    /// Drivers a new tab can be started with, in picker order.
    pub const ALL: [Self; 5] = [Self::Claude, Self::Agy, Self::Codex, Self::Hrn, Self::Shell];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Agy => "AGY",
            Self::Hrn => "HRN",
            Self::Shell => "Shell",
            Self::Unknown => "Unknown",
        }
    }

    /// Agents keep a conversation that a restart can resume; a shell does not.
    pub const fn is_agent(self) -> bool {
        !matches!(self, Self::Shell | Self::Unknown)
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Hrn => "hrn",
            Self::Shell => "sh",
            Self::Unknown => "?",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabRole {
    #[default]
    Session,
    Subdirector,
    Director,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabStatus {
    Starting,
    Idle,
    Working,
    WaitingInput,
    Exited,
    Error,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredProtocol {
    HrnAcp,
    CodexAppServer,
    ClaudeStreamJson,
    AgyAcp,
    #[serde(other)]
    Unknown,
}

impl StructuredProtocol {
    /// The structured backend the daemon runs for `driver`; a shell has none.
    pub const fn for_driver(driver: AgentDriverKind) -> Option<Self> {
        match driver {
            AgentDriverKind::Claude => Some(Self::ClaudeStreamJson),
            AgentDriverKind::Codex => Some(Self::CodexAppServer),
            AgentDriverKind::Agy => Some(Self::AgyAcp),
            AgentDriverKind::Hrn => Some(Self::HrnAcp),
            AgentDriverKind::Shell | AgentDriverKind::Unknown => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HrnAcp => "hrn_acp",
            Self::CodexAppServer => "codex_app_server",
            Self::ClaudeStreamJson => "claude_stream_json",
            Self::AgyAcp => "agy_acp",
            Self::Unknown => "unknown",
        }
    }
}

/// Omitted on the wire for PTY tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TabTransport {
    #[default]
    Pty,
    Acp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<String>,
    },
    Structured {
        protocol: StructuredProtocol,
    },
    #[serde(other)]
    Unknown,
}

impl TabTransport {
    pub const fn is_pty(&self) -> bool {
        matches!(self, Self::Pty)
    }

    pub const fn is_structured(&self) -> bool {
        matches!(self, Self::Structured { .. })
    }

    pub fn label(&self) -> String {
        match self {
            Self::Pty => "pty".into(),
            Self::Acp { client } => format!("acp·{}", client.as_deref().unwrap_or("ide")),
            Self::Structured { protocol } => protocol.as_str().into(),
            Self::Unknown => "unknown".into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCaps {
    #[serde(default)]
    pub structured: bool,
    #[serde(default)]
    pub streaming_thinking: bool,
    #[serde(default)]
    pub tool_approvals: bool,
    #[serde(default)]
    pub fork: bool,
    #[serde(default)]
    pub rewind: bool,
    #[serde(default)]
    pub compact: bool,
    #[serde(default)]
    pub ask_form: bool,
    #[serde(default)]
    pub images: bool,
    #[serde(default)]
    pub switch_to_pty: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabAttention {
    #[default]
    None,
    Approval,
    Ask,
    Error,
    Stalled,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurnEntry {
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentTier {
    TierA,
    TierB,
    TierC,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentPaneDto {
    pub id: String,
    #[serde(default)]
    pub tab_id: String,
    #[serde(default)]
    pub pane_id: Option<String>,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub model: Option<String>,
    pub tier: SubagentTier,
    pub status: SubagentStatus,
    #[serde(default)]
    pub prompt_preview: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabDto {
    pub id: String,
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub workspace_id: Option<String>,
    pub title: String,
    pub driver: AgentDriverKind,
    #[serde(default)]
    pub transport: TabTransport,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub pane_id: String,
    #[serde(default)]
    pub is_conductor: bool,
    #[serde(default)]
    pub role: TabRole,
    pub status: TabStatus,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub last_message: Option<String>,
    #[serde(default)]
    pub chat_history: Vec<ChatTurnEntry>,
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub capabilities: Option<BackendCaps>,
    #[serde(default)]
    pub last_seq: u64,
    #[serde(default)]
    pub pending_approvals: usize,
    #[serde(default)]
    pub attention: TabAttention,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub turn_done_at_ms: Option<u64>,
    #[serde(default)]
    pub queued_prompts: Vec<QueuedPromptDto>,
    #[serde(default)]
    pub subagents: Vec<SubagentPaneDto>,
}

/// A prompt waiting in the daemon's queue for a busy structured tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPromptDto {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub client_msg_id: Option<String>,
    #[serde(default)]
    pub queued_at_ms: u64,
    /// Steered: first in line, and the running turn was interrupted.
    #[serde(default)]
    pub steer: bool,
    #[serde(default)]
    pub attachments: Vec<String>,
}

impl TabDto {
    pub const fn effective_role(&self) -> TabRole {
        if self.is_conductor {
            TabRole::Director
        } else {
            self.role
        }
    }

    /// Tab streams typed events on `GET /v1/mux/tabs/{id}/events`.
    pub fn is_structured(&self) -> bool {
        self.transport.is_structured() || self.capabilities.as_ref().is_some_and(|c| c.structured)
    }

    /// Tab has a live PTY pane to attach a terminal to.
    pub fn has_pty(&self) -> bool {
        !self.pane_id.is_empty() && matches!(self.transport, TabTransport::Pty)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MuxEvent {
    WorkspaceCreated {
        workspace: WorkspaceDto,
    },
    WorkspaceUpdated {
        workspace: WorkspaceDto,
    },
    WorkspaceClosed {
        workspace_id: String,
    },
    TabCreated {
        tab: Box<TabDto>,
    },
    TabUpdated {
        tab: Box<TabDto>,
    },
    TabClosed {
        tab_id: String,
    },
    SubagentUpdated {
        tab_id: String,
        subagent: SubagentPaneDto,
    },
    ChatMessage {
        tab_id: String,
        entry: ChatTurnEntry,
    },
    /// The whole `[mux]` section after someone saved it.
    ConfigUpdated {
        config: serde_json::Value,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MuxEventEnvelope {
    pub seq: u64,
    #[serde(default)]
    pub timestamp_ms: u64,
    pub event: MuxEvent,
}

// ---- kernel types carried inside TabEvent ----

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalGrantScope {
    #[default]
    Once,
    File,
    Directory,
    ToolSession,
    Persistent,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTier {
    Read,
    Write,
    #[default]
    Exec,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub call_id: Option<String>,
    pub tool_name: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub diff: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub choices: Vec<ApprovalGrantScope>,
    #[serde(default)]
    pub tier: Option<ToolTier>,
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve { scope: ApprovalGrantScope },
    Deny,
    DenyAndSend { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskRequest {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub form: serde_json::Value,
}

impl AskRequest {
    /// The kernel's parsed form, or `None` when this build cannot read its shape.
    pub fn parsed_form(&self) -> Option<AskForm> {
        serde_json::from_value(self.form.clone()).ok()
    }
}

/// `hrn_kernel::form::Form`, serialized with serde's default external tagging.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskForm {
    #[serde(default)]
    pub items: Vec<AskItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AskItem {
    Text {
        kind: AskTextKind,
        text: String,
    },
    Table {
        #[serde(default)]
        header: bool,
        #[serde(default)]
        rows: Vec<Vec<String>>,
    },
    Image {
        #[serde(default)]
        alt: String,
    },
    Field(AskField),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AskTextKind {
    Heading,
    Legend,
    Para,
    List,
    Pre,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AskKind {
    One,
    Many,
    Flag,
    Text(Box<AskTextSpec>),
    Hidden(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskField {
    pub name: String,
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub required: bool,
    pub kind: AskKind,
    #[serde(default)]
    pub options: Vec<AskChoice>,
    #[serde(default)]
    pub other: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskChoice {
    pub label: String,
    pub value: String,
    #[serde(default)]
    pub checked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskTextSpec {
    #[serde(default)]
    pub input: String,
    #[serde(default)]
    pub multiline: bool,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub min_len: Option<usize>,
    #[serde(default)]
    pub max_len: Option<usize>,
}

impl AskForm {
    pub fn fields(&self) -> impl Iterator<Item = &AskField> {
        self.items.iter().filter_map(|item| match item {
            AskItem::Field(field) => Some(field),
            _ => None,
        })
    }

    /// Starting choices per field: whatever the form marks `checked`.
    pub fn default_picks(&self) -> Vec<Vec<usize>> {
        self.fields()
            .map(|f| {
                let picked = f.options.iter().enumerate().filter(|(_, c)| c.checked);
                match f.kind {
                    AskKind::One => picked.map(|(i, _)| i).next_back().into_iter().collect(),
                    _ => picked.map(|(i, _)| i).collect(),
                }
            })
            .collect()
    }

    /// The `{name: value}` object the daemon passes back to the agent, or the first unanswered
    /// required question. `picks` and `texts` are indexed like [`AskForm::fields`].
    pub fn answers(
        &self,
        picks: &[Vec<usize>],
        texts: &[String],
    ) -> Result<serde_json::Value, String> {
        let mut map = serde_json::Map::new();
        for (i, field) in self.fields().enumerate() {
            let picked = picks.get(i).map_or(&[][..], Vec::as_slice);
            let text = texts.get(i).map_or("", |t| t.trim());
            let chosen = |i: &usize| {
                field
                    .options
                    .get(*i)
                    .map(|c| serde_json::Value::String(c.value.clone()))
            };
            let value = match &field.kind {
                AskKind::One | AskKind::Flag => picked.first().and_then(chosen),
                AskKind::Many if picked.is_empty() => None,
                AskKind::Many => Some(serde_json::Value::Array(
                    picked.iter().filter_map(chosen).collect(),
                )),
                AskKind::Text(_) if text.is_empty() => None,
                AskKind::Text(spec) if spec.input == "number" => Some(
                    text.parse::<serde_json::Number>()
                        .map_or_else(|_| text.into(), serde_json::Value::Number),
                ),
                AskKind::Text(_) => Some(text.into()),
                AskKind::Hidden(v) => Some(v.clone().into()),
            };
            match value {
                Some(v) => {
                    map.insert(field.name.clone(), v);
                }
                None if field.required && !matches!(field.kind, AskKind::Flag) => {
                    return Err(format!("Answer \"{}\" first.", field.question));
                }
                None => {}
            }
        }
        Ok(serde_json::Value::Object(map))
    }

    pub fn question(&self) -> String {
        self.fields()
            .find(|f| !matches!(f.kind, AskKind::Hidden(_)))
            .map(|f| f.question.clone())
            .or_else(|| {
                self.items.iter().find_map(|item| match item {
                    AskItem::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Abandoned,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    #[serde(default)]
    pub status: TodoStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoPhase {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tasks: Vec<TodoItem>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub cost_micros: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub id: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub mime: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffState {
    Proposed,
    Applied,
    Rejected,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolStatus {
    Pending,
    Running,
    Ok,
    Error,
    #[serde(other)]
    Unknown,
}

/// `(added, removed)` lines of a unified diff, skipping `---` / `+++` file headers. Same
/// rule as the daemon's `diff_line_counts`, for diffs that arrive without counts.
pub fn diff_line_counts(unified_diff: &str) -> (u64, u64) {
    let (mut added, mut removed) = (0u64, 0u64);
    let (mut old_left, mut new_left) = (0u64, 0u64);
    for line in unified_diff.lines() {
        if old_left == 0 && new_left == 0 {
            if let Some((o, n)) = hunk_lengths(line) {
                old_left = o;
                new_left = n;
            }
            continue;
        }
        if line.starts_with('+') {
            added += 1;
            new_left = new_left.saturating_sub(1);
        } else if line.starts_with('-') {
            removed += 1;
            old_left = old_left.saturating_sub(1);
        } else if !line.starts_with('\\') {
            old_left = old_left.saturating_sub(1);
            new_left = new_left.saturating_sub(1);
        }
    }
    (added, removed)
}

fn hunk_lengths(line: &str) -> Option<(u64, u64)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let len = |r: &str| r.split_once(',').map_or(Some(1), |(_, n)| n.parse().ok());
    Some((len(old)?, len(new)?))
}

/// Same rule the daemon enforces on `/artifacts/{id}`, checked before a request is built.
pub fn is_valid_artifact_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Info,
    Warning,
    Error,
    #[serde(other)]
    Unknown,
}

/// Typed per-tab event (`GET /v1/mux/tabs/{id}/events`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TabEvent {
    TurnStart {
        turn_id: String,
        user_text: String,
        #[serde(default)]
        client_msg_id: Option<String>,
    },
    ThinkingDelta {
        delta: String,
        #[serde(default)]
        block_id: Option<String>,
    },
    TextDelta {
        delta: String,
        #[serde(default)]
        block_id: Option<String>,
    },
    AssistantMessage {
        text: String,
        #[serde(default)]
        thinking: Option<String>,
    },
    ToolStart {
        call_id: String,
        name: String,
        #[serde(default)]
        arguments: String,
    },
    ToolDelta {
        call_id: String,
        delta: String,
        #[serde(default)]
        block_id: Option<String>,
    },
    ToolDone {
        call_id: String,
        name: String,
        #[serde(default)]
        output: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        artifact: Option<ArtifactRef>,
    },
    FileDiff {
        call_id: String,
        path: String,
        unified_diff: String,
        state: DiffState,
        #[serde(default)]
        artifact: Option<ArtifactRef>,
        #[serde(default)]
        added: Option<u64>,
        #[serde(default)]
        removed: Option<u64>,
    },
    ToolUpdate {
        call_id: String,
        status: ToolStatus,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        kind: Option<String>,
    },
    ApprovalRequested {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        id: String,
        decision: ApprovalDecision,
        #[serde(default)]
        resolved_by: Option<String>,
    },
    AskRequested {
        request: AskRequest,
    },
    AskResolved {
        id: String,
        answered: bool,
        #[serde(default)]
        resolved_by: Option<String>,
    },
    TodosUpdated {
        phases: Vec<TodoPhase>,
    },
    SubagentActivity {
        sub_id: String,
        #[serde(default)]
        role: String,
        status: SubagentStatus,
        #[serde(default)]
        tier: Option<SubagentTier>,
        #[serde(default)]
        parent_call_id: Option<String>,
        #[serde(default)]
        summary: Option<String>,
    },
    LlmCall {
        model: String,
        #[serde(default)]
        first_token_ms: Option<u64>,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default)]
        usage: Option<Usage>,
        #[serde(default)]
        context_window: Option<u64>,
        /// Prompt tokens of the latest top-level request, cache reads and writes included.
        #[serde(default)]
        context_used: Option<u64>,
    },
    TurnDone {
        turn_id: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        text: String,
        #[serde(default)]
        usage: Option<Usage>,
        #[serde(default)]
        context_window: Option<u64>,
        /// Prompt tokens of the latest top-level request, cache reads and writes included.
        #[serde(default)]
        context_used: Option<u64>,
    },
    TurnError {
        turn_id: String,
        code: String,
        message: String,
    },
    Diagnostic {
        severity: DiagnosticSeverity,
        message: String,
        #[serde(default)]
        artifact: Option<ArtifactRef>,
    },
    TransportSwitched {
        from: TabTransport,
        to: TabTransport,
        generation: u64,
    },
    #[serde(other)]
    Unknown,
}

impl TabEvent {
    pub const fn is_ephemeral(&self) -> bool {
        matches!(
            self,
            Self::ThinkingDelta { .. } | Self::TextDelta { .. } | Self::ToolDelta { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabEventEnvelope {
    pub tab_id: String,
    pub seq: u64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub timestamp_ms: u64,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub step_id: Option<String>,
    #[serde(default)]
    pub sub_id: Option<String>,
    pub event: TabEvent,
}

// ---- requests ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendPromptRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_msg_id: Option<String>,
    /// `"steer"` interrupts a busy tab and sends this next (`prompt_queue` daemons only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Ids from [`AttachmentDto`] (`attachments` daemons only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabApproveRequest {
    pub id: String,
    pub decision: ApprovalDecision,
}

/// Body of `POST /v1/mux/tabs/{id}/ask`; `answers: None` dismisses the form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabAskAnswerRequest {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchTransportRequest {
    pub transport: TabTransport,
    #[serde(default)]
    pub force: bool,
}

/// Body of `POST /v1/mux/tabs/{id}/command`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TabCommand {
    Compact,
    SetMode { mode: String },
    SetModel { model: String },
}

/// JSON control frame on `/v1/mux/panes/{id}/ws`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PtyWsControl {
    Resize { cols: u16, rows: u16 },
    Input { data: String },
}

/// Body of `POST /v1/mux/workspaces`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWorkspaceRequest {
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Body of `POST /v1/mux/tabs`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTabRequest {
    pub driver: AgentDriverKind,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub role: TabRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt: Option<String>,
    /// Omitted: the daemon picks the driver's default. Only the structured-events daemon reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<TabTransport>,
    /// Optional auto-approve (YOLO) override for the spawned agent tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_approve: Option<bool>,
}

/// Body of `POST /v1/mux/tabs/{id}/restart`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartTabRequest {
    /// `false` resumes the driver's saved session in place.
    #[serde(default)]
    pub fresh: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Response of `POST /v1/mux/tabs/prune`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneTabsResponse {
    #[serde(default)]
    pub pruned_tab_ids: Vec<String>,
}

/// Body of `POST /v1/mux/panes/{id}/input`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyInputRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleAgentConfigDto {
    pub driver: AgentDriverKind,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverAvailabilityDto {
    pub driver: AgentDriverKind,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub detail: String,
}

/// The parts of `GET /v1/mux/config` the desk uses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxConfigDto {
    #[serde(default)]
    pub subdirector: Option<RoleAgentConfigDto>,
    #[serde(default)]
    pub default_session_driver: Option<AgentDriverKind>,
    #[serde(default)]
    pub detected_drivers: Vec<DriverAvailabilityDto>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn image_markers_split_off_the_prompt_in_order() {
        let (text, paths) = super::split_image_markers(
            "what is this\n[image: C:\\d\\mux-attachments\\t\\att_1.png]\n[image: /d/att_2.jpg]",
        );
        assert_eq!(text, "what is this");
        assert_eq!(
            paths,
            ["C:\\d\\mux-attachments\\t\\att_1.png", "/d/att_2.jpg"]
        );
        let (text, paths) = super::split_image_markers("[image: /d/a.png]");
        assert_eq!((text.as_str(), paths.len()), ("", 1));
        let plain = "see [image: x] inline\n[image: ]\n  [image: /indented.png]\n\u{200B}[image: /neutralized.png]";
        assert_eq!(
            super::split_image_markers(plain),
            (plain.to_owned(), vec![])
        );
    }

    #[test]
    fn prompt_markers_split_images_and_documents_in_order() {
        let (text, images, files) = super::split_prompt_markers(
            "review these\n[image: /d/att_1.png]\n[file: /home/u/notes.md]\n[file: /home/u/report[final].pdf]\n[file: /home/u/archive.zip]",
        );
        assert_eq!(text, "review these");
        assert_eq!(images, ["/d/att_1.png"]);
        assert_eq!(
            files,
            [
                "/home/u/notes.md",
                "/home/u/report[final].pdf",
                "/home/u/archive.zip"
            ]
        );
        let (text, images, files) = super::split_prompt_markers("[file: /tmp/only.md]");
        assert_eq!(text, "");
        assert!(images.is_empty());
        assert_eq!(files, ["/tmp/only.md"]);
        let plain = "see [file: x] inline\n[file: ]\n  [file: /indented.pdf]";
        assert_eq!(
            super::split_prompt_markers(plain),
            (plain.to_owned(), vec![], vec![])
        );
    }

    #[test]
    fn sniff_knows_four_formats_by_magic_bytes() {
        assert_eq!(
            super::sniff_image(b"\x89PNG\r\n\x1a\n").map(|m| m.0),
            Some("image/png")
        );
        assert_eq!(
            super::sniff_image(b"\xFF\xD8\xFF\xDB").map(|m| m.1),
            Some("jpg")
        );
        assert_eq!(super::sniff_image(b"GIF89a..").map(|m| m.1), Some("gif"));
        assert_eq!(
            super::sniff_image(b"RIFF\0\0\0\0WEBPVP8 ").map(|m| m.1),
            Some("webp")
        );
        assert_eq!(super::sniff_image(b"RIFF\0\0\0\0WAVE"), None);
        assert_eq!(super::sniff_image(b"BM\0\0"), None);
        assert_eq!(super::sniff_image(b""), None);
    }

    #[test]
    fn prompt_attachments_serialize_only_when_present() {
        let mut req = super::SendPromptRequest {
            prompt: "x".into(),
            notify_tab_id: None,
            client_msg_id: None,
            mode: None,
            attachments: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            serde_json::json!({"prompt": "x"})
        );
        req.attachments.push("att_1".into());
        assert_eq!(
            serde_json::to_value(&req).unwrap()["attachments"],
            serde_json::json!(["att_1"])
        );
    }

    use super::*;

    fn lead_ask() -> AskRequest {
        crate::mock::tab_script("tab_core_sd")
            .into_iter()
            .find_map(|env| match env.event {
                TabEvent::AskRequested { request } => Some(request),
                _ => None,
            })
            .expect("mock ask")
    }

    #[test]
    fn kernel_form_shape_parses() {
        let form = lead_ask().parsed_form().expect("form");
        assert_eq!(form.question(), "Which fix should land first?");
        assert_eq!(form.fields().count(), 2);
        assert_eq!(form.default_picks(), [vec![0], vec![]]);
        let junk = AskRequest {
            id: "a".into(),
            session_id: String::new(),
            form: serde_json::json!({"items": [{"Weird": 1}]}),
        };
        assert!(junk.parsed_form().is_none());
    }

    #[test]
    fn answers_follow_the_kernel_value_rules() {
        let form = lead_ask().parsed_form().unwrap();
        assert_eq!(
            form.answers(&[vec![1], vec![]], &[String::new(), "  ship it ".into()]),
            Ok(serde_json::json!({"first": "replay", "note": "ship it"}))
        );
        assert_eq!(
            form.answers(&[vec![0], vec![]], &[]),
            Ok(serde_json::json!({"first": "caps"}))
        );
        let err = form.answers(&[vec![], vec![]], &[]).unwrap_err();
        assert!(err.contains("Which fix"), "{err}");
    }

    #[test]
    fn ask_gating_needs_the_new_daemon_and_a_form_backend() {
        let tabs = crate::mock::tabs();
        let lead = tabs.iter().find(|t| t.id == "tab_core_sd").unwrap();
        let pty = tabs.iter().find(|t| t.id == "tab_ops_tf").unwrap();
        let new = DaemonCaps::from_list(&[CAP_TAB_EVENTS_SSE.into()]);
        assert!(new.answers_asks(lead));
        assert!(!new.answers_asks(pty));
        assert!(!DaemonCaps::from_list(&[CAP_ARTIFACTS.into()]).answers_asks(lead));
        let mut no_forms = lead.clone();
        no_forms.capabilities.as_mut().unwrap().ask_form = false;
        assert!(!new.answers_asks(&no_forms));
    }
}
