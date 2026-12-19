//! Normalized client store: `Workspace -> Tab -> Turn -> Step -> Item`, plus the Inbox
//! projection and the fleet tree. Pure data, no IO, so every rule here is unit tested.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::client::ArtifactBody;
use crate::protocol::{
    ApprovalDecision, ApprovalRequest, ArtifactRef, AskRequest, ChatTurnEntry, DaemonCaps,
    DiagnosticSeverity, DiffState, MuxEvent, SubagentStatus, TabAttention, TabDto, TabEvent,
    TabEventEnvelope, TabRole, TabStatus, TodoPhase, ToolStatus, Usage, WorkspaceDto,
    diff_line_counts,
};

const TOOL_TAIL_BYTES: usize = 4096;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub output: String,
    pub done: bool,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
    pub exit_code: Option<i32>,
    /// Last `tool_update` status; `None` from daemons that do not send it.
    pub status: Option<ToolStatus>,
    pub title: Option<String>,
    pub kind: Option<String>,
    /// Full output lives here; `output` is the daemon's preview.
    pub artifact: Option<ArtifactRef>,
}

impl ToolCall {
    pub fn state(&self) -> ToolStatus {
        if self.done {
            return if self.is_error || self.exit_code.is_some_and(|c| c != 0) {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            };
        }
        match self.status {
            Some(s @ (ToolStatus::Pending | ToolStatus::Running)) => s,
            _ => ToolStatus::Running,
        }
    }

    fn placeholder(call_id: &str) -> Self {
        Self {
            call_id: call_id.to_owned(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Thinking {
        text: String,
        live: bool,
        duration_ms: Option<u64>,
    },
    Message {
        text: String,
        live: bool,
    },
    Tool(ToolCall),
    Diff {
        call_id: String,
        path: String,
        diff: String,
        state: DiffState,
        added: u64,
        removed: u64,
        artifact: Option<ArtifactRef>,
    },
    Approval {
        request: ApprovalRequest,
        resolution: Option<String>,
    },
    Ask {
        id: String,
        question: String,
        resolution: Option<String>,
    },
    Todos(Vec<TodoPhase>),
    Subagent {
        sub_id: String,
        role: String,
        status: SubagentStatus,
        summary: Option<String>,
    },
    Diagnostic {
        severity: DiagnosticSeverity,
        message: String,
        artifact: Option<ArtifactRef>,
    },
    Note(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Step {
    pub id: Option<String>,
    pub items: Vec<Item>,
    pub version: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnState {
    #[default]
    Running,
    Done,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Turn {
    pub id: String,
    pub user_text: String,
    pub steps: Vec<Step>,
    pub state: TurnState,
    pub model: Option<String>,
    pub usage: Option<Usage>,
    pub error: Option<String>,
    pub version: u64,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub attachments: usize,
    /// Paths from the daemon's `[image: <path>]` lines.
    pub images: Vec<String>,
    /// Paths from `[file: <path>]` document marker lines.
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timeline {
    pub turns: Vec<Arc<Turn>>,
    pub last_seq: u64,
    pub generation: u64,
    pub pending_approvals: Vec<ApprovalRequest>,
    /// Open `ask` forms, oldest first.
    pub pending_asks: Vec<AskRequest>,
    pub todos: Vec<TodoPhase>,
    pub context_window: Option<u64>,
    pub context_used: Option<u64>,
    /// `context_used` came from the daemon's own field, so usage-derived guesses stop.
    pub context_exact: bool,
    pub version: u64,
}

impl Timeline {
    /// Applies one envelope. Persisted events at or below `last_seq` are duplicates from a
    /// replay overlap and are ignored; ephemeral deltas (`seq == 0`) always apply.
    pub fn apply(&mut self, env: &TabEventEnvelope) -> bool {
        if env.seq > 0 {
            if env.seq <= self.last_seq {
                return false;
            }
            self.last_seq = env.seq;
        }
        if env.generation > self.generation {
            self.generation = env.generation;
        }
        if env.event == TabEvent::Unknown {
            return false;
        }
        self.version += 1;
        let version = self.version;
        let at = (env.timestamp_ms > 0).then_some(env.timestamp_ms);

        if let TabEvent::TurnStart {
            turn_id, user_text, ..
        } = &env.event
        {
            let (user_text, images, files) = crate::protocol::split_prompt_markers(user_text);
            self.turns.push(Arc::new(Turn {
                id: turn_id.clone(),
                user_text,
                version,
                started_ms: at,
                attachments: images.len() + files.len(),
                images,
                files,
                ..Turn::default()
            }));
            return true;
        }

        match &env.event {
            TabEvent::ApprovalRequested { request } => {
                self.pending_approvals.retain(|r| r.id != request.id);
                self.pending_approvals.push(request.clone());
            }
            TabEvent::ApprovalResolved { id, .. } => self.pending_approvals.retain(|r| &r.id != id),
            TabEvent::AskRequested { request } => {
                self.pending_asks.retain(|r| r.id != request.id);
                self.pending_asks.push(request.clone());
            }
            TabEvent::AskResolved { id, .. } => self.pending_asks.retain(|r| &r.id != id),
            TabEvent::TodosUpdated { phases } => self.todos.clone_from(phases),
            TabEvent::LlmCall {
                usage,
                context_window,
                context_used,
                ..
            } => {
                if let Some(used) = context_used {
                    self.context_used = Some(*used);
                    self.context_exact = true;
                } else if let Some(usage) = usage
                    && !self.context_exact
                {
                    self.context_used = Some(usage.prompt_tokens);
                }
                if context_window.is_some() {
                    self.context_window = *context_window;
                }
            }
            // `usage` here is the turn total, never a context size.
            TabEvent::TurnDone {
                context_window,
                context_used,
                ..
            } => {
                if let Some(used) = context_used {
                    self.context_used = Some(*used);
                    self.context_exact = true;
                }
                if context_window.is_some() {
                    self.context_window = *context_window;
                }
            }
            _ => {}
        }

        let turn = self.turn_for(env.turn_id.as_deref(), version);
        turn.version = version;
        match &env.event {
            TabEvent::TurnDone {
                model, usage, text, ..
            } => {
                turn.state = TurnState::Done;
                turn.ended_ms = at;
                turn.model.clone_from(model);
                turn.usage = *usage;
                finalize_live(turn, text);
                return true;
            }
            TabEvent::TurnError { code, message, .. } => {
                turn.state = TurnState::Error;
                turn.ended_ms = at;
                turn.error = Some(format!("{code}: {message}"));
                finalize_live(turn, "");
                return true;
            }
            TabEvent::LlmCall { model, usage, .. } => {
                turn.model = Some(model.clone());
                if usage.is_some() {
                    turn.usage = *usage;
                }
                return true;
            }
            TabEvent::ToolDelta { call_id, delta, .. } => {
                if let Some(tool) = find_tool_and_bump(turn, call_id, version) {
                    append_tail(&mut tool.output, delta);
                }
                return true;
            }
            TabEvent::ToolDone {
                call_id,
                name,
                output,
                is_error,
                duration_ms,
                exit_code,
                artifact,
            } => {
                let fill = |tool: &mut ToolCall| {
                    tool.done = true;
                    tool.is_error = *is_error;
                    if duration_ms.is_some() {
                        tool.duration_ms = *duration_ms;
                    }
                    tool.exit_code = *exit_code;
                    if tool.name.is_empty() {
                        tool.name.clone_from(name);
                    }
                    if !output.is_empty() {
                        tool.output.clone_from(output);
                    }
                    if artifact.is_some() {
                        tool.artifact.clone_from(artifact);
                    }
                };
                if let Some(tool) = find_tool_and_bump(turn, call_id, version) {
                    fill(tool);
                    return true;
                }
                let mut tool = ToolCall::placeholder(call_id);
                fill(&mut tool);
                step_for(turn, env.step_id.as_deref(), version)
                    .items
                    .push(Item::Tool(tool));
                return true;
            }
            TabEvent::ToolUpdate {
                call_id,
                status,
                title,
                kind,
            } => {
                let apply = |tool: &mut ToolCall| {
                    tool.status = Some(*status);
                    if title.is_some() {
                        tool.title.clone_from(title);
                    }
                    if kind.is_some() {
                        tool.kind.clone_from(kind);
                    }
                    // ToolDone may still follow with output and duration.
                    match status {
                        ToolStatus::Ok => tool.done = true,
                        ToolStatus::Error => {
                            tool.done = true;
                            tool.is_error = true;
                        }
                        _ => {}
                    }
                };
                if let Some(tool) = find_tool_and_bump(turn, call_id, version) {
                    apply(tool);
                    return true;
                }
                let mut tool = ToolCall::placeholder(call_id);
                apply(&mut tool);
                step_for(turn, env.step_id.as_deref(), version)
                    .items
                    .push(Item::Tool(tool));
                return true;
            }
            TabEvent::ToolStart {
                call_id,
                name,
                arguments,
            } if has_tool(turn, call_id) => {
                if let Some(tool) = find_tool_and_bump(turn, call_id, version) {
                    tool.name.clone_from(name);
                    if !arguments.is_empty() {
                        tool.arguments.clone_from(arguments);
                    }
                }
                return true;
            }
            TabEvent::ApprovalResolved {
                id,
                decision,
                resolved_by,
            } => {
                let label = decision_label(decision, resolved_by.as_deref());
                for step in &mut turn.steps {
                    for item in &mut step.items {
                        if let Item::Approval {
                            request,
                            resolution,
                        } = item
                            && &request.id == id
                        {
                            *resolution = Some(label.clone());
                            step.version = version;
                        }
                    }
                }
                return true;
            }
            TabEvent::AskResolved {
                id,
                answered,
                resolved_by,
            } => {
                for step in &mut turn.steps {
                    for item in &mut step.items {
                        if let Item::Ask {
                            id: ask_id,
                            resolution,
                            ..
                        } = item
                            && ask_id == id
                        {
                            *resolution = Some(format!(
                                "{} by {}",
                                if *answered { "answered" } else { "dismissed" },
                                resolved_by.as_deref().unwrap_or("user")
                            ));
                            step.version = version;
                        }
                    }
                }
                return true;
            }
            _ => {}
        }

        let step = step_for(turn, env.step_id.as_deref(), version);
        match &env.event {
            TabEvent::ThinkingDelta { delta, .. } => match step.items.last_mut() {
                Some(Item::Thinking {
                    text, live: true, ..
                }) => text.push_str(delta),
                _ => step.items.push(Item::Thinking {
                    text: delta.clone(),
                    live: true,
                    duration_ms: None,
                }),
            },
            TabEvent::TextDelta { delta, .. } => match step.items.last_mut() {
                Some(Item::Message { text, live: true }) => text.push_str(delta),
                _ => step.items.push(Item::Message {
                    text: delta.clone(),
                    live: true,
                }),
            },
            TabEvent::AssistantMessage { text, thinking } => {
                if let Some(thinking) = thinking {
                    replace_live(step, true, thinking);
                }
                replace_live(step, false, text);
            }
            TabEvent::ToolStart {
                call_id,
                name,
                arguments,
            } => step.items.push(Item::Tool(ToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                ..ToolCall::default()
            })),
            TabEvent::FileDiff {
                call_id,
                path,
                unified_diff,
                state,
                artifact,
                added,
                removed,
            } => {
                let (local_added, local_removed) = match (added, removed) {
                    (Some(a), Some(r)) => (*a, *r),
                    _ => diff_line_counts(unified_diff),
                };
                let existing = step.items.iter_mut().find(|item| {
                    matches!(item, Item::Diff { call_id: c, path: p, .. } if c == call_id && p == path)
                });
                let diff = Item::Diff {
                    call_id: call_id.clone(),
                    path: path.clone(),
                    diff: unified_diff.clone(),
                    state: *state,
                    added: added.unwrap_or(local_added),
                    removed: removed.unwrap_or(local_removed),
                    artifact: artifact.clone(),
                };
                match existing {
                    Some(slot) => *slot = diff,
                    None => step.items.push(diff),
                }
            }
            TabEvent::ApprovalRequested { request } => step.items.push(Item::Approval {
                request: request.clone(),
                resolution: None,
            }),
            TabEvent::AskRequested { request } => step.items.push(Item::Ask {
                id: request.id.clone(),
                question: request
                    .parsed_form()
                    .map(|f| f.question())
                    .unwrap_or_default(),
                resolution: None,
            }),
            TabEvent::TodosUpdated { phases } => {
                match step.items.iter_mut().find(|i| matches!(i, Item::Todos(_))) {
                    Some(slot) => *slot = Item::Todos(phases.clone()),
                    None => step.items.push(Item::Todos(phases.clone())),
                }
            }
            TabEvent::SubagentActivity {
                sub_id,
                role,
                status,
                summary,
                ..
            } => {
                let item = Item::Subagent {
                    sub_id: sub_id.clone(),
                    role: role.clone(),
                    status: *status,
                    summary: summary.clone(),
                };
                match step
                    .items
                    .iter_mut()
                    .find(|i| matches!(i, Item::Subagent { sub_id: s, .. } if s == sub_id))
                {
                    Some(slot) => *slot = item,
                    None => step.items.push(item),
                }
            }
            TabEvent::Diagnostic {
                severity,
                message,
                artifact,
            } => step.items.push(Item::Diagnostic {
                severity: *severity,
                message: message.clone(),
                artifact: artifact.clone(),
            }),
            TabEvent::TransportSwitched {
                from,
                to,
                generation,
            } => step.items.push(Item::Note(format!(
                "transport {} -> {} (gen {generation})",
                from.label(),
                to.label()
            ))),
            _ => {}
        }
        true
    }

    fn turn_for(&mut self, turn_id: Option<&str>, version: u64) -> &mut Turn {
        let index = match turn_id {
            Some(id) => self.turns.iter().rposition(|t| t.id == id),
            None => self.turns.len().checked_sub(1),
        };
        match index {
            Some(i) => Arc::make_mut(&mut self.turns[i]),
            None => {
                self.turns.push(Arc::new(Turn {
                    id: turn_id.unwrap_or("background").to_owned(),
                    version,
                    ..Turn::default()
                }));
                Arc::make_mut(self.turns.last_mut().expect("just pushed"))
            }
        }
    }

    pub fn running(&self) -> bool {
        self.turns
            .last()
            .is_some_and(|t| t.state == TurnState::Running)
    }
}

fn step_for<'a>(turn: &'a mut Turn, step_id: Option<&str>, version: u64) -> &'a mut Step {
    let reuse = match (turn.steps.last(), step_id) {
        (Some(last), Some(id)) => last.id.as_deref() == Some(id),
        (Some(_), None) => true,
        (None, _) => false,
    };
    if !reuse {
        turn.steps.push(Step {
            id: step_id.map(str::to_owned),
            items: Vec::new(),
            version,
        });
    }
    let step = turn.steps.last_mut().expect("step exists");
    step.version = version;
    step
}

fn replace_live(step: &mut Step, thinking: bool, final_text: &str) {
    let slot = step.items.iter_mut().find(|item| match item {
        Item::Thinking { live: true, .. } => thinking,
        Item::Message { live: true, .. } => !thinking,
        _ => false,
    });
    let item = if thinking {
        Item::Thinking {
            text: final_text.to_owned(),
            live: false,
            duration_ms: None,
        }
    } else {
        Item::Message {
            text: final_text.to_owned(),
            live: false,
        }
    };
    match slot {
        Some(slot) => *slot = item,
        None if !final_text.is_empty() => step.items.push(item),
        None => {}
    }
}

fn finalize_live(turn: &mut Turn, final_text: &str) {
    let mut has_message = false;
    for step in &mut turn.steps {
        for item in &mut step.items {
            match item {
                Item::Thinking { live, .. } => *live = false,
                Item::Message { live, .. } => {
                    *live = false;
                    has_message = true;
                }
                _ => {}
            }
        }
    }
    if !has_message
        && !final_text.is_empty()
        && let Some(step) = turn.steps.last_mut()
    {
        step.items.push(Item::Message {
            text: final_text.to_owned(),
            live: false,
        });
    }
}

fn find_tool_and_bump<'a>(
    turn: &'a mut Turn,
    call_id: &str,
    version: u64,
) -> Option<&'a mut ToolCall> {
    for step in turn.steps.iter_mut().rev() {
        if let Some(tool) = step.items.iter_mut().rev().find_map(|item| match item {
            Item::Tool(tool) if tool.call_id == call_id => Some(tool),
            _ => None,
        }) {
            step.version = version;
            return Some(tool);
        }
    }
    None
}

fn has_tool(turn: &Turn, call_id: &str) -> bool {
    turn.steps
        .iter()
        .rev()
        .flat_map(|s| s.items.iter().rev())
        .any(|i| matches!(i, Item::Tool(t) if t.call_id == call_id))
}

fn append_tail(buf: &mut String, delta: &str) {
    buf.push_str(delta);
    if buf.len() > TOOL_TAIL_BYTES {
        let mut cut = buf.len() - TOOL_TAIL_BYTES;
        while !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }
}

fn decision_label(decision: &ApprovalDecision, by: Option<&str>) -> String {
    let what = match decision {
        ApprovalDecision::Approve { scope } => format!("approved ({scope:?})").to_lowercase(),
        ApprovalDecision::Deny => "denied".into(),
        ApprovalDecision::DenyAndSend { .. } => "denied with note".into(),
    };
    format!("{what} by {}", by.unwrap_or("user"))
}

/// Items as the stage draws them: two or more consecutive tool calls collapse into one batch
/// row.
#[derive(Debug, PartialEq, Eq)]
pub enum ItemGroup<'a> {
    Single(&'a Item),
    ToolBatch(Vec<&'a ToolCall>),
}

pub fn group_items(items: &[Item]) -> Vec<ItemGroup<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let run: Vec<&ToolCall> = items[i..]
            .iter()
            .map_while(|item| match item {
                Item::Tool(tool) => Some(tool),
                _ => None,
            })
            .collect();
        if run.len() >= 2 {
            i += run.len();
            out.push(ItemGroup::ToolBatch(run));
        } else {
            out.push(ItemGroup::Single(&items[i]));
            i += 1;
        }
    }
    out
}

/// Chat history of PTY-era tabs as read-only turns.
pub fn legacy_turns(history: &[ChatTurnEntry]) -> Vec<Arc<Turn>> {
    let mut turns: Vec<Turn> = Vec::new();
    for (i, entry) in history.iter().enumerate() {
        if entry.role == "user" || turns.is_empty() {
            turns.push(Turn {
                id: format!("chat_{i}"),
                user_text: if entry.role == "user" {
                    entry.text.clone()
                } else {
                    String::new()
                },
                state: TurnState::Done,
                ..Turn::default()
            });
            if entry.role == "user" {
                continue;
            }
        }
        let turn = turns.last_mut().expect("turn exists");
        if turn.steps.is_empty() {
            turn.steps.push(Step::default());
        }
        let item = if entry.role == "assistant" {
            Item::Message {
                text: entry.text.clone(),
                live: false,
            }
        } else {
            Item::Note(entry.text.clone())
        };
        turn.steps[0].items.push(item);
        // Row keys must change when an entry grows in place, so the stage list re-measures.
        turn.steps[0].version += 1 + entry.text.len() as u64;
    }
    turns.into_iter().map(Arc::new).collect()
}

/// Inbox priority. Lower sorts first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    /// Waiting for the user: approvals, asks, input prompts.
    Waiting,
    /// Errors and stalls.
    Error,
    /// Finished a turn the user has not looked at yet.
    Done,
    Quiet,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Connection {
    #[default]
    Connecting,
    Live {
        addr: String,
        protocol_version: u32,
        version: String,
    },
    Offline(String),
    /// Lost a live daemon and retrying; the run file is re-read on every attempt.
    Reconnecting(String),
    Demo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetTab {
    pub tab_id: String,
    /// 0 director (L3), 1 sub-director (L2), 2 session (L1).
    pub depth: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetGroup {
    pub workspace: Option<WorkspaceDto>,
    pub tabs: Vec<FleetTab>,
}

/// Largest artifact body kept per fetch.
pub const ARTIFACT_FETCH_MAX_BYTES: usize = 4 << 20;
const ARTIFACT_CACHE_MAX_BYTES: usize = 24 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactState {
    Loading,
    Ready(Arc<ArtifactBody>),
    Failed(String),
}

/// Fetched artifact bodies for this session, keyed by `(tab_id, artifact_id)` and evicted
/// oldest first once their total passes a byte budget.
#[derive(Default)]
pub struct ArtifactCache {
    entries: HashMap<(String, String), ArtifactState>,
    order: VecDeque<(String, String)>,
    bytes: usize,
}

impl ArtifactCache {
    pub fn get(&self, tab_id: &str, artifact_id: &str) -> Option<&ArtifactState> {
        self.entries
            .get(&(tab_id.to_owned(), artifact_id.to_owned()))
    }

    /// Marks a fetch as started. `false` when one is loading or already done.
    pub fn begin(&mut self, tab_id: &str, artifact_id: &str) -> bool {
        let key = (tab_id.to_owned(), artifact_id.to_owned());
        match self.entries.get(&key) {
            Some(ArtifactState::Loading | ArtifactState::Ready(_)) => false,
            _ => {
                self.entries.insert(key, ArtifactState::Loading);
                true
            }
        }
    }

    pub fn finish(
        &mut self,
        tab_id: &str,
        artifact_id: &str,
        result: Result<ArtifactBody, String>,
    ) {
        let key = (tab_id.to_owned(), artifact_id.to_owned());
        let state = match result {
            Ok(body) => {
                self.bytes += body.text.len();
                self.order.retain(|k| k != &key);
                self.order.push_back(key.clone());
                ArtifactState::Ready(Arc::new(body))
            }
            Err(err) => ArtifactState::Failed(err),
        };
        if let Some(ArtifactState::Ready(old)) = self.entries.insert(key.clone(), state) {
            self.bytes -= old.text.len();
        }
        while self.bytes > ARTIFACT_CACHE_MAX_BYTES && self.order.len() > 1 {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(ArtifactState::Ready(body)) = self.entries.remove(&old) {
                self.bytes -= body.text.len();
            }
        }
    }

    pub fn forget_tab(&mut self, tab_id: &str) {
        self.order.retain(|(t, _)| t != tab_id);
        let mut freed = 0;
        self.entries.retain(|(t, _), state| {
            let keep = t != tab_id;
            if let (false, ArtifactState::Ready(body)) = (keep, &*state) {
                freed += body.text.len();
            }
            keep
        });
        self.bytes -= freed;
    }

    pub const fn bytes(&self) -> usize {
        self.bytes
    }
}

#[derive(Default)]
pub struct Store {
    pub connection: Connection,
    /// Empty until the daemon's health answers, and for daemons without the field.
    pub caps: DaemonCaps,
    pub artifacts: ArtifactCache,
    pub workspaces: Vec<WorkspaceDto>,
    pub tabs: Vec<TabDto>,
    pub timelines: HashMap<String, Timeline>,
    /// `turn_done_at_ms` the user has already seen per tab.
    pub seen_done: HashMap<String, u64>,
    pub revision: u64,
    /// Bumps only when data visible in the sidebar rail (workspaces, tabs,
    /// priorities, pending approvals/asks, or seen markers) changes.
    pub rail_revision: u64,
}

impl Store {
    pub fn tab(&self, id: &str) -> Option<&TabDto> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn workspace(&self, id: &str) -> Option<&WorkspaceDto> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    fn sort(&mut self) {
        self.workspaces.sort_by_key(|w| (w.index, w.id.clone()));
        self.tabs.sort_by_key(|t| (t.index, t.id.clone()));
    }

    pub fn set_snapshot(&mut self, workspaces: Vec<WorkspaceDto>, tabs: Vec<TabDto>) {
        self.workspaces = workspaces;
        self.tabs = tabs;
        for tab in &self.tabs {
            // Turns finished before the app started are not news.
            if let Some(done) = tab.turn_done_at_ms {
                self.seen_done.entry(tab.id.clone()).or_insert(done);
            }
        }
        self.timelines
            .retain(|id, _| self.tabs.iter().any(|t| &t.id == id));
        let gone: Vec<String> = self
            .artifacts
            .order
            .iter()
            .map(|(t, _)| t.clone())
            .filter(|id| self.tabs.iter().all(|t| &t.id != id))
            .collect();
        for id in gone {
            self.artifacts.forget_tab(&id);
        }
        self.sort();
        self.revision += 1;
        self.rail_revision += 1;
    }

    pub fn apply_mux(&mut self, event: &MuxEvent) {
        let mut rail_changed = true;
        match event {
            MuxEvent::WorkspaceCreated { workspace } | MuxEvent::WorkspaceUpdated { workspace } => {
                match self.workspaces.iter_mut().find(|w| w.id == workspace.id) {
                    Some(slot) => *slot = workspace.clone(),
                    None => self.workspaces.push(workspace.clone()),
                }
            }
            MuxEvent::WorkspaceClosed { workspace_id } => {
                self.workspaces.retain(|w| &w.id != workspace_id);
            }
            MuxEvent::TabCreated { tab } | MuxEvent::TabUpdated { tab } => {
                match self.tabs.iter_mut().find(|t| t.id == tab.id) {
                    Some(slot) => *slot = (**tab).clone(),
                    None => self.tabs.push((**tab).clone()),
                }
            }
            MuxEvent::TabClosed { tab_id } => {
                self.tabs.retain(|t| &t.id != tab_id);
                self.timelines.remove(tab_id);
                self.artifacts.forget_tab(tab_id);
            }
            MuxEvent::SubagentUpdated { tab_id, subagent } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tab_id) {
                    match tab.subagents.iter_mut().find(|s| s.id == subagent.id) {
                        Some(slot) => *slot = subagent.clone(),
                        None => tab.subagents.push(subagent.clone()),
                    }
                }
                rail_changed = false;
            }
            MuxEvent::ChatMessage { tab_id, entry } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tab_id) {
                    tab.chat_history.push(entry.clone());
                }
                rail_changed = false;
            }
            MuxEvent::ConfigUpdated { .. } | MuxEvent::Unknown => return,
        }
        self.sort();
        self.revision += 1;
        if rail_changed {
            self.rail_revision += 1;
        }
    }

    pub fn apply_tab_events(&mut self, tab_id: &str, events: &[TabEventEnvelope]) -> bool {
        let timeline = self.timelines.entry(tab_id.to_owned()).or_default();
        let waiting_before = timeline.pending_approvals.len() + timeline.pending_asks.len();
        let mut changed = false;
        for env in events {
            changed |= timeline.apply(env);
        }
        let waiting_after = timeline.pending_approvals.len() + timeline.pending_asks.len();
        if changed {
            self.revision += 1;
            if waiting_before != waiting_after {
                self.rail_revision += 1;
            }
        }
        changed
    }

    pub fn remove_timeline(&mut self, tab_id: &str) {
        if let Some(tl) = self.timelines.remove(tab_id) {
            self.revision += 1;
            if !tl.pending_approvals.is_empty() || !tl.pending_asks.is_empty() {
                self.rail_revision += 1;
            }
        }
    }

    /// Replaces the capability set; `true` when it changed.
    pub fn set_caps(&mut self, list: &[String]) -> bool {
        let caps = DaemonCaps::from_list(list);
        if caps == self.caps {
            return false;
        }
        self.caps = caps;
        self.revision += 1;
        true
    }

    /// Tabs that should have a typed event stream under the current capabilities.
    pub fn streamed_tabs(&self) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|t| self.caps.streams_tab(t))
            .map(|t| t.id.clone())
            .collect()
    }

    /// Streamable tabs worth a live stream now: the `pinned` ones (selected, recently viewed),
    /// tabs the daemon reports busy or waiting on the user, and tabs in `streaming` that have
    /// not caught up with the daemon's last seq yet. An idle tab picks up what it missed from
    /// its last seq once it is wanted again.
    pub fn wanted_streams(
        &self,
        pinned: &[String],
        streaming: &HashSet<String>,
    ) -> HashSet<String> {
        self.tabs
            .iter()
            .filter(|t| self.caps.streams_tab(t))
            .filter(|t| {
                if pinned.contains(&t.id) || tab_needs_stream(t) {
                    return true;
                }
                streaming.contains(&t.id)
                    && self.timelines.get(&t.id).map_or(t.last_seq > 0, |tl| {
                        tl.last_seq < t.last_seq || tl.running()
                    })
            })
            .map(|t| t.id.clone())
            .collect()
    }

    /// The daemon has produced turns for this tab.
    pub fn has_events(&self, tab_id: &str) -> bool {
        self.timelines
            .get(tab_id)
            .is_some_and(|t| !t.turns.is_empty())
    }

    pub fn mark_seen(&mut self, tab_id: &str) {
        if let Some(done) = self.tab(tab_id).and_then(|t| t.turn_done_at_ms) {
            self.seen_done.insert(tab_id.to_owned(), done);
            self.revision += 1;
            self.rail_revision += 1;
        }
    }

    pub fn priority(&self, tab: &TabDto) -> Priority {
        let pending = tab.pending_approvals
            + self
                .timelines
                .get(&tab.id)
                .map_or(0, |t| t.pending_approvals.len() + t.pending_asks.len());
        if pending > 0
            || matches!(tab.attention, TabAttention::Approval | TabAttention::Ask)
            || tab.status == TabStatus::WaitingInput
        {
            return Priority::Waiting;
        }
        if matches!(tab.attention, TabAttention::Error | TabAttention::Stalled)
            || tab.status == TabStatus::Error
            || (tab.status == TabStatus::Exited && tab.exit_code.is_some_and(|c| c != 0))
        {
            return Priority::Error;
        }
        let seen = self.seen_done.get(&tab.id).copied().unwrap_or(0);
        if tab.turn_done_at_ms.is_some_and(|done| done > seen) && tab.status != TabStatus::Working {
            return Priority::Done;
        }
        Priority::Quiet
    }

    /// Tabs per inbox bucket, in fleet order.
    pub fn inbox(&self) -> [(Priority, Vec<&TabDto>); 3] {
        let pick = |p: Priority| self.tabs.iter().filter(|t| self.priority(t) == p).collect();
        [
            (Priority::Waiting, pick(Priority::Waiting)),
            (Priority::Error, pick(Priority::Error)),
            (Priority::Done, pick(Priority::Done)),
        ]
    }

    /// Director first, then one group per workspace (sub-directors before sessions), then
    /// tabs whose workspace is unknown.
    pub fn fleet(&self) -> Vec<FleetGroup> {
        let depth = |t: &TabDto| match t.effective_role() {
            TabRole::Director => 0,
            TabRole::Subdirector => 1,
            TabRole::Session | TabRole::Unknown => 2,
        };
        let mut groups = Vec::new();
        let directors: Vec<FleetTab> = self
            .tabs
            .iter()
            .filter(|t| t.effective_role() == TabRole::Director)
            .map(|t| FleetTab {
                tab_id: t.id.clone(),
                depth: 0,
            })
            .collect();
        if !directors.is_empty() {
            groups.push(FleetGroup {
                workspace: None,
                tabs: directors,
            });
        }
        let mut placed: Vec<&str> = Vec::new();
        for ws in &self.workspaces {
            let mut tabs: Vec<&TabDto> = self
                .tabs
                .iter()
                .filter(|t| {
                    t.effective_role() != TabRole::Director
                        && t.workspace_id.as_deref() == Some(ws.id.as_str())
                })
                .collect();
            tabs.sort_by_key(|t| (depth(t), t.index));
            placed.extend(tabs.iter().map(|t| t.id.as_str()));
            groups.push(FleetGroup {
                workspace: Some(ws.clone()),
                tabs: tabs
                    .into_iter()
                    .map(|t| FleetTab {
                        tab_id: t.id.clone(),
                        depth: depth(t),
                    })
                    .collect(),
            });
        }
        let orphans: Vec<FleetTab> = self
            .tabs
            .iter()
            .filter(|t| t.effective_role() != TabRole::Director && !placed.contains(&t.id.as_str()))
            .map(|t| FleetTab {
                tab_id: t.id.clone(),
                depth: depth(t),
            })
            .collect();
        if !orphans.is_empty() {
            groups.push(FleetGroup {
                workspace: None,
                tabs: orphans,
            });
        }
        groups
    }

    /// Where `Ctrl+Enter` goes: the workspace sub-director for a session, otherwise the
    /// director.
    pub fn parent_of(&self, tab_id: &str) -> Option<&TabDto> {
        let tab = self.tab(tab_id)?;
        let director = self
            .tabs
            .iter()
            .find(|t| t.effective_role() == TabRole::Director);
        match tab.effective_role() {
            TabRole::Session | TabRole::Unknown => self
                .tabs
                .iter()
                .find(|t| {
                    t.effective_role() == TabRole::Subdirector
                        && t.workspace_id.is_some()
                        && t.workspace_id == tab.workspace_id
                })
                .or(director),
            TabRole::Subdirector => director,
            TabRole::Director => None,
        }
    }
}

fn tab_needs_stream(tab: &TabDto) -> bool {
    matches!(
        tab.status,
        TabStatus::Starting | TabStatus::Working | TabStatus::WaitingInput
    ) || tab.attention != TabAttention::None
        || tab.pending_approvals > 0
        || !tab.queued_prompts.is_empty()
}

/// Stable row keys for the stage list: one row per step. `ListState::splice` gets the
/// smallest tail range that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowKey {
    pub turn: usize,
    pub step: usize,
    pub version: u64,
}

pub fn row_keys(turns: &[Arc<Turn>]) -> Vec<RowKey> {
    let mut out = Vec::new();
    for (ti, turn) in turns.iter().enumerate() {
        // Row for the user prompt and turn footer.
        out.push(RowKey {
            turn: ti,
            step: usize::MAX,
            version: turn.version,
        });
        for (si, step) in turn.steps.iter().enumerate() {
            out.push(RowKey {
                turn: ti,
                step: si,
                version: step.version,
            });
        }
    }
    out
}

/// `(range in old, new count)` to splice, or `None` when nothing changed.
pub fn splice_for(old: &[RowKey], new: &[RowKey]) -> Option<(std::ops::Range<usize>, usize)> {
    let first = old
        .iter()
        .zip(new)
        .position(|(a, b)| a != b)
        .unwrap_or(old.len().min(new.len()));
    if first == old.len() && first == new.len() {
        return None;
    }
    Some((first..old.len(), new.len() - first))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock;

    fn mock_store() -> Store {
        let mut store = Store::default();
        store.set_snapshot(mock::workspaces(), mock::tabs());
        for tab in mock::tabs() {
            let script = mock::tab_script(&tab.id);
            store.apply_tab_events(&tab.id, &script);
        }
        store
    }

    #[test]
    fn inbox_buckets_follow_priority_rules() {
        let mut store = mock_store();
        let [(_, waiting), (_, errors), (_, done)] = store.inbox();
        let ids = |v: Vec<&TabDto>| v.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        // The lead waits on its open ask form, the scheduler on an approval.
        assert_eq!(ids(waiting), ["tab_core_sd", "tab_core_dag"]);
        assert_eq!(ids(errors), ["tab_web_e2e"]);
        // Done before startup is not news; the mock lead finished one ms after the snapshot.
        assert!(ids(done).is_empty());
        let mut tab = store.tab("tab_web_sd").unwrap().clone();
        tab.turn_done_at_ms = Some(mock::NOW_MS + 50);
        store.apply_mux(&MuxEvent::TabUpdated { tab: Box::new(tab) });
        assert_eq!(ids(store.inbox()[2].1.clone()), ["tab_web_sd"]);
        store.mark_seen("tab_web_sd");
        assert!(store.inbox()[2].1.is_empty());
    }

    fn idle_fleet(n: usize) -> Store {
        let template = mock::tabs()
            .into_iter()
            .find(TabDto::is_structured)
            .expect("a structured mock tab");
        let tabs = (0..n)
            .map(|i| TabDto {
                id: format!("t{i}"),
                index: i,
                status: TabStatus::Idle,
                attention: TabAttention::None,
                pending_approvals: 0,
                queued_prompts: Vec::new(),
                last_seq: 10,
                ..template.clone()
            })
            .collect();
        let mut store = Store::default();
        store.set_snapshot(Vec::new(), tabs);
        store
    }

    #[test]
    fn an_idle_fleet_streams_only_the_pinned_tabs() {
        let mut store = idle_fleet(40);
        let none = HashSet::new();
        let pinned = vec!["t3".to_owned(), "t7".to_owned()];
        let mut wanted: Vec<_> = store.wanted_streams(&pinned, &none).into_iter().collect();
        wanted.sort();
        assert_eq!(wanted, ["t3", "t7"]);

        let mut tab = store.tab("t20").unwrap().clone();
        tab.status = TabStatus::Working;
        store.apply_mux(&MuxEvent::TabUpdated { tab: Box::new(tab) });
        let mut tab = store.tab("t21").unwrap().clone();
        tab.attention = TabAttention::Approval;
        store.apply_mux(&MuxEvent::TabUpdated { tab: Box::new(tab) });
        let wanted = store.wanted_streams(&pinned, &none);
        assert_eq!(wanted.len(), 4);
        assert!(wanted.contains("t20") && wanted.contains("t21"));
    }

    #[test]
    fn an_idle_stream_lives_until_it_caught_up() {
        let mut store = idle_fleet(3);
        let streaming: HashSet<String> = ["t1".to_owned()].into();
        // No events yet: the replay is still on its way.
        assert!(store.wanted_streams(&[], &streaming).contains("t1"));
        let event = |seq: u64, event: TabEvent| TabEventEnvelope {
            tab_id: "t1".into(),
            seq,
            generation: 1,
            timestamp_ms: 0,
            turn_id: Some("u1".into()),
            step_id: None,
            sub_id: None,
            event,
        };
        store.apply_tab_events(
            "t1",
            &[event(
                9,
                TabEvent::TurnStart {
                    turn_id: "u1".into(),
                    user_text: "hi".into(),
                    client_msg_id: None,
                },
            )],
        );
        assert!(store.wanted_streams(&[], &streaming).contains("t1"));
        store.apply_tab_events(
            "t1",
            &[event(
                10,
                TabEvent::TurnDone {
                    turn_id: "u1".into(),
                    model: None,
                    text: String::new(),
                    usage: None,
                    context_window: None,
                    context_used: None,
                },
            )],
        );
        assert!(store.wanted_streams(&[], &streaming).is_empty());
    }

    #[test]
    fn fleet_puts_director_first_and_subdirectors_before_sessions() {
        let store = mock_store();
        let fleet = store.fleet();
        assert_eq!(fleet[0].workspace, None);
        assert_eq!(fleet[0].tabs[0].tab_id, "tab_dir");
        let core = &fleet[1];
        assert_eq!(core.workspace.as_ref().unwrap().id, "ws_core");
        let depths: Vec<u8> = core.tabs.iter().map(|t| t.depth).collect();
        assert_eq!(depths, [1, 2, 2]);
        assert_eq!(store.parent_of("tab_core_dag").unwrap().id, "tab_core_sd");
        assert_eq!(store.parent_of("tab_core_sd").unwrap().id, "tab_dir");
        assert!(store.parent_of("tab_dir").is_none());
    }

    #[test]
    fn mock_dag_turn_has_batched_tools_live_tail_and_pending_approval() {
        let store = mock_store();
        let timeline = &store.timelines["tab_core_dag"];
        assert_eq!(timeline.pending_approvals[0].id, "ap_1");
        let turn = &timeline.turns[0];
        assert_eq!(turn.steps.len(), 4);
        let groups = group_items(&turn.steps[1].items);
        assert!(matches!(&groups[..], [ItemGroup::ToolBatch(t)] if t.len() == 3));
        let Item::Tool(test_run) = &turn.steps[2].items[0] else {
            panic!("expected tool");
        };
        assert!(test_run.done && test_run.is_error);
        assert_eq!(test_run.exit_code, Some(101));
        assert!(timeline.running());
    }

    #[test]
    fn tool_tail_is_bounded_on_a_char_boundary() {
        let mut buf = String::new();
        for _ in 0..3000 {
            append_tail(&mut buf, "ж");
        }
        assert!(buf.len() <= TOOL_TAIL_BYTES);
        assert!(buf.chars().all(|c| c == 'ж'));
    }

    #[test]
    fn splice_covers_only_the_changed_tail() {
        let store = mock_store();
        let turns = &store.timelines["tab_core_dag"].turns;
        let old = row_keys(turns);
        assert_eq!(splice_for(&old, &old), None);
        let mut timeline = store.timelines["tab_core_dag"].clone();
        timeline.apply(&TabEventEnvelope {
            tab_id: "tab_core_dag".into(),
            seq: 0,
            generation: 1,
            timestamp_ms: 0,
            turn_id: Some("t1".into()),
            step_id: Some("s4".into()),
            sub_id: None,
            event: TabEvent::TextDelta {
                delta: "x".into(),
                block_id: None,
            },
        });
        let new = row_keys(&timeline.turns);
        // The turn header row and the last step changed.
        assert_eq!(splice_for(&old, &new), Some((0..old.len(), new.len())));
        let (range, count) = splice_for(&old[1..], &new[1..]).unwrap();
        assert_eq!((range.start, count), (old.len() - 2, 1));
    }

    fn env(seq: u64, event: TabEvent) -> TabEventEnvelope {
        TabEventEnvelope {
            tab_id: "t".into(),
            seq,
            generation: 1,
            timestamp_ms: 0,
            turn_id: Some("t1".into()),
            step_id: Some("s1".into()),
            sub_id: None,
            event,
        }
    }

    fn tools(timeline: &Timeline) -> Vec<&ToolCall> {
        timeline
            .turns
            .iter()
            .flat_map(|t| &t.steps)
            .flat_map(|s| &s.items)
            .filter_map(|i| match i {
                Item::Tool(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    fn update(call_id: &str, status: ToolStatus, title: Option<&str>) -> TabEvent {
        TabEvent::ToolUpdate {
            call_id: call_id.into(),
            status,
            title: title.map(Into::into),
            kind: None,
        }
    }

    #[test]
    fn tool_update_drives_status_and_tool_done_keeps_duration() {
        let mut tl = Timeline::default();
        tl.apply(&env(
            1,
            TabEvent::ToolStart {
                call_id: "c1".into(),
                name: "Bash".into(),
                arguments: "{}".into(),
            },
        ));
        assert_eq!(tools(&tl)[0].state(), ToolStatus::Running);
        tl.apply(&env(
            2,
            update("c1", ToolStatus::Pending, Some("cargo test")),
        ));
        let tool = tools(&tl)[0];
        assert_eq!(tool.state(), ToolStatus::Pending);
        assert_eq!(tool.title.as_deref(), Some("cargo test"));
        tl.apply(&env(3, update("c1", ToolStatus::Error, None)));
        let tool = tools(&tl)[0];
        assert!(tool.done && tool.is_error);
        assert_eq!(tool.state(), ToolStatus::Error);
        assert_eq!(tool.title.as_deref(), Some("cargo test"));
        tl.apply(&env(
            4,
            TabEvent::ToolDone {
                call_id: "c1".into(),
                name: "Bash".into(),
                output: "boom".into(),
                is_error: true,
                duration_ms: Some(1234),
                exit_code: Some(1),
                artifact: None,
            },
        ));
        let tool = tools(&tl)[0];
        assert_eq!(
            (tool.duration_ms, tool.output.as_str()),
            (Some(1234), "boom")
        );
        assert_eq!(tools(&tl).len(), 1);
    }

    #[test]
    fn tool_update_before_tool_start_makes_one_card() {
        let mut tl = Timeline::default();
        tl.apply(&env(
            1,
            update("c9", ToolStatus::Pending, Some("Edit a.rs")),
        ));
        tl.apply(&env(
            2,
            TabEvent::ToolStart {
                call_id: "c9".into(),
                name: "Edit".into(),
                arguments: r#"{"file_path":"a.rs"}"#.into(),
            },
        ));
        let all = tools(&tl);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "Edit");
        assert_eq!(all[0].state(), ToolStatus::Pending);
    }

    #[test]
    fn file_diff_takes_daemon_counts_or_counts_locally() {
        let mut tl = Timeline::default();
        let diff = |seq, added, removed, artifact: Option<ArtifactRef>| {
            env(
                seq,
                TabEvent::FileDiff {
                    call_id: "c1".into(),
                    path: "C:/w/a.rs".into(),
                    unified_diff: "--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n-a\n+b\n c\n".into(),
                    state: DiffState::Applied,
                    artifact,
                    added,
                    removed,
                },
            )
        };
        tl.apply(&diff(1, None, None, None));
        let counts = |tl: &Timeline| match &tl.turns[0].steps[0].items[0] {
            Item::Diff {
                added,
                removed,
                path,
                artifact,
                ..
            } => (*added, *removed, path.clone(), artifact.clone()),
            other => panic!("{other:?}"),
        };
        assert_eq!(counts(&tl), (1, 1, "C:/w/a.rs".into(), None));
        let art = ArtifactRef {
            id: "d1".into(),
            bytes: 90_000,
            mime: "text/x-diff".into(),
        };
        tl.apply(&diff(2, Some(300), Some(12), Some(art.clone())));
        assert_eq!(tl.turns[0].steps[0].items.len(), 1);
        assert_eq!(counts(&tl), (300, 12, "C:/w/a.rs".into(), Some(art)));
    }

    #[test]
    fn tool_done_keeps_artifact_ref_with_preview() {
        let store = mock_store();
        let tl = &store.timelines["tab_web_sd"];
        let tsc = tools(tl).into_iter().find(|t| t.call_id == "c1").unwrap();
        let art = tsc.artifact.as_ref().unwrap();
        assert_eq!(art.id, "art_tsc_1");
        assert!(tsc.output.ends_with("Found 0 errors."));
        assert_eq!(tsc.title.as_deref(), Some("pnpm tsc --noEmit"));
        assert_eq!(tsc.state(), ToolStatus::Ok);
        let full = mock::artifact("tab_web_sd", &art.id).unwrap();
        assert_eq!(full.bytes as u64, art.bytes);
        let edit = tools(tl).into_iter().find(|t| t.call_id == "c2").unwrap();
        assert_eq!((edit.state(), edit.duration_ms), (ToolStatus::Ok, Some(38)));
        let diff_art = tl.turns[0]
            .steps
            .iter()
            .flat_map(|s| &s.items)
            .find_map(|i| match i {
                Item::Diff { artifact, .. } => artifact.clone(),
                _ => None,
            })
            .unwrap();
        let full = mock::artifact("tab_web_sd", &diff_art.id).unwrap();
        assert_eq!(full.bytes as u64, diff_art.bytes);
        assert_eq!(diff_line_counts(&full.text), (42, 17));
        assert_eq!(tl.context_window, Some(200_000));
        assert_eq!(tl.context_used, Some(41_802));
    }

    #[test]
    fn artifact_cache_fetches_once_retries_failures_and_evicts() {
        let body = |n: usize| ArtifactBody {
            mime: "text/plain".into(),
            text: "x".repeat(n),
            bytes: n,
            truncated: false,
        };
        let mut cache = ArtifactCache::default();
        assert!(cache.begin("t", "a"));
        assert!(!cache.begin("t", "a"));
        cache.finish("t", "a", Err("HTTP 404".into()));
        assert!(matches!(
            cache.get("t", "a"),
            Some(ArtifactState::Failed(_))
        ));
        assert!(cache.begin("t", "a"));
        cache.finish("t", "a", Ok(body(10 << 20)));
        assert!(!cache.begin("t", "a"));
        cache.finish("t", "b", Ok(body(10 << 20)));
        cache.finish("u", "c", Ok(body(10 << 20)));
        assert!(cache.get("t", "a").is_none());
        assert_eq!(cache.bytes(), 20 << 20);
        cache.forget_tab("t");
        assert_eq!(cache.bytes(), 10 << 20);
        assert!(cache.get("u", "c").is_some());
    }

    #[test]
    fn pty_tabs_stream_only_when_the_daemon_tails_transcripts() {
        let mut store = mock_store();
        let structured: Vec<String> = store
            .tabs
            .iter()
            .filter(|t| t.is_structured())
            .map(|t| t.id.clone())
            .collect();
        // Old daemon: no capabilities, structured tabs only.
        assert!(store.caps.is_empty());
        assert_eq!(store.streamed_tabs(), structured);
        assert!(store.set_caps(&mock::capabilities()));
        assert!(!store.set_caps(&mock::capabilities()));
        let streamed = store.streamed_tabs();
        // Claude PTY tabs join; the shell PTY tab does not.
        for id in ["tab_ops_log", "tab_ops_tf", "tab_ops_pty"] {
            assert!(streamed.iter().any(|s| s == id), "{id}");
        }
        assert!(!streamed.iter().any(|s| s == "tab_core_shell"));
        assert!(store.has_events("tab_ops_pty"));
        assert!(!store.has_events("tab_ops_tf"));
        assert!(store.set_caps(&[]));
        assert_eq!(store.streamed_tabs(), structured);
    }

    #[test]
    fn unknown_tab_events_are_ignored() {
        let mut tl = Timeline::default();
        let raw = r#"{"tab_id":"t","seq":1,"event":{"type":"hologram","x":1}}"#;
        let env: TabEventEnvelope = serde_json::from_str(raw).unwrap();
        assert_eq!(env.event, TabEvent::Unknown);
        assert!(!tl.apply(&env));
        assert!(tl.turns.is_empty());
        assert_eq!(tl.last_seq, 1);
    }

    #[test]
    fn legacy_chat_history_becomes_turns() {
        let store = mock_store();
        let turns = legacy_turns(&store.tab("tab_ops_tf").unwrap().chat_history);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].user_text, "plan the staging diff");
        assert!(
            matches!(&turns[0].steps[0].items[0], Item::Message { text, .. } if text.starts_with("3 to add"))
        );
    }

    #[test]
    fn replay_15k_chunked_events_coalesces_and_shares_unchanged_turn_arcs() {
        use std::io::{BufReader, Read};
        use std::time::Instant;

        use crate::http::{ChunkedReader, SseParser};

        const TURNS: usize = 300;
        const EVENTS_PER_TURN: usize = 50;
        const TOTAL_EVENTS: usize = TURNS * EVENTS_PER_TURN;

        let mut wire = Vec::with_capacity(TOTAL_EVENTS * 320);
        let mut seq = 0u64;
        for t in 0..TURNS {
            let turn_id = format!("turn_{t}");
            for e in 0..EVENTS_PER_TURN {
                seq += 1;
                let event = match e {
                    0 => TabEvent::TurnStart {
                        turn_id: turn_id.clone(),
                        user_text: format!("Prompt #{t}: verify replay storm fix without cloning"),
                        client_msg_id: None,
                    },
                    1 => TabEvent::ThinkingDelta {
                        delta: format!("Reasoning step for turn {t} "),
                        block_id: None,
                    },
                    2 => TabEvent::ToolStart {
                        call_id: format!("c_{t}_1"),
                        name: "Read".into(),
                        arguments: format!(r#"{{"path":"src/file_{t}.rs"}}"#),
                    },
                    3 => TabEvent::ToolDone {
                        call_id: format!("c_{t}_1"),
                        name: "Read".into(),
                        output: "x".repeat(512),
                        is_error: false,
                        duration_ms: Some(12),
                        exit_code: Some(0),
                        artifact: None,
                    },
                    n if n == EVENTS_PER_TURN - 1 => TabEvent::TurnDone {
                        turn_id: turn_id.clone(),
                        model: Some("claude-sonnet-4-5".into()),
                        text: String::new(),
                        usage: None,
                        context_window: Some(200_000),
                        context_used: Some(40_000),
                    },
                    n => TabEvent::TextDelta {
                        delta: format!("chunk-{t}-{n} "),
                        block_id: None,
                    },
                };
                let env = TabEventEnvelope {
                    tab_id: "tab_0".into(),
                    seq,
                    generation: 1,
                    timestamp_ms: 1_700_000_000_000 + seq,
                    turn_id: Some(turn_id.clone()),
                    step_id: Some("s1".into()),
                    sub_id: None,
                    event,
                };
                let json = serde_json::to_string(&env).unwrap();
                let frame = format!("id: {seq}\nevent: tab\ndata: {json}\n\n");
                let header = format!("{:x}\r\n", frame.len());
                wire.extend_from_slice(header.as_bytes());
                wire.extend_from_slice(frame.as_bytes());
                wire.extend_from_slice(b"\r\n");
            }
        }
        wire.extend_from_slice(b"0\r\n\r\n");

        let start = Instant::now();
        let mut reader = ChunkedReader::new(BufReader::with_capacity(64 * 1024, &wire[..]));
        let mut parser = SseParser::default();
        let mut buf = vec![0u8; 64 * 1024];
        let mut sse_batch = Vec::new();
        let mut store = Store::default();
        let mut snapshots: Vec<Arc<Vec<Arc<Turn>>>> = Vec::new();
        let mut reads = 0usize;

        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            reads += 1;
            parser.feed(&buf[..n], &mut sse_batch);
            if sse_batch.is_empty() {
                continue;
            }
            let envelopes: Vec<TabEventEnvelope> = sse_batch
                .drain(..)
                .filter_map(|ev| serde_json::from_str(&ev.data).ok())
                .collect();
            store.apply_tab_events("tab_0", &envelopes);
            let tl = &store.timelines["tab_0"];
            let snap = Arc::new(tl.turns.clone());
            let _keys = row_keys(&snap);
            if let Some(prev) = snapshots.last() {
                // Every completed turn strictly before the previous snapshot's active tail
                // must keep the exact same Arc<Turn> allocation (zero deep cloning).
                for i in 0..prev.len().saturating_sub(1) {
                    assert!(
                        Arc::ptr_eq(&prev[i], &snap[i]),
                        "turn {i} was unnecessarily deep-cloned across snapshots"
                    );
                }
            }
            snapshots.push(snap);
        }

        let elapsed = start.elapsed();
        let tl = &store.timelines["tab_0"];
        assert_eq!(tl.last_seq, TOTAL_EVENTS as u64);
        assert_eq!(tl.turns.len(), TURNS);
        assert!(
            reads < 400,
            "expected 15,000 chunked frames to coalesce into <400 reads, got {reads}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "15,000-event chunked replay took {elapsed:?} (limit <1s)"
        );
        eprintln!(
            "[bench] core 15k chunked replay: wire={:.2} MB, reads={reads}, snapshots={}, elapsed={:.1} ms",
            wire.len() as f64 / (1024.0 * 1024.0),
            snapshots.len(),
            elapsed.as_secs_f64() * 1000.0
        );
    }
}
