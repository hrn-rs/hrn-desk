//! Normalized client store: `Workspace -> Tab -> Turn -> Step -> Item`, plus the Inbox
//! projection and the fleet tree. Pure data, no IO, so every rule here is unit tested.

use std::collections::HashMap;

use crate::protocol::{
    ApprovalDecision, ApprovalRequest, ChatTurnEntry, DiagnosticSeverity, DiffState, MuxEvent,
    SubagentStatus, TabAttention, TabDto, TabEvent, TabEventEnvelope, TabRole, TabStatus,
    TodoPhase, Usage, WorkspaceDto,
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
    },
    Approval {
        request: ApprovalRequest,
        resolution: Option<String>,
    },
    Ask {
        id: String,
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
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timeline {
    pub turns: Vec<Turn>,
    pub last_seq: u64,
    pub generation: u64,
    pub pending_approvals: Vec<ApprovalRequest>,
    pub todos: Vec<TodoPhase>,
    pub context_window: Option<u64>,
    pub context_used: Option<u64>,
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
        self.version += 1;
        let version = self.version;
        let at = (env.timestamp_ms > 0).then_some(env.timestamp_ms);

        if let TabEvent::TurnStart {
            turn_id, user_text, ..
        } = &env.event
        {
            self.turns.push(Turn {
                id: turn_id.clone(),
                user_text: user_text.clone(),
                version,
                started_ms: at,
                ..Turn::default()
            });
            return true;
        }

        match &env.event {
            TabEvent::ApprovalRequested { request } => {
                self.pending_approvals.retain(|r| r.id != request.id);
                self.pending_approvals.push(request.clone());
            }
            TabEvent::ApprovalResolved { id, .. } => self.pending_approvals.retain(|r| &r.id != id),
            TabEvent::TodosUpdated { phases } => self.todos.clone_from(phases),
            TabEvent::LlmCall {
                usage,
                context_window,
                ..
            } => {
                if let Some(usage) = usage {
                    self.context_used = Some(usage.prompt_tokens);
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
                if let Some(tool) = find_tool(turn, call_id) {
                    append_tail(&mut tool.output, delta);
                    bump_step_of_tool(turn, call_id, version);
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
                ..
            } => {
                if let Some(tool) = find_tool(turn, call_id) {
                    tool.done = true;
                    tool.is_error = *is_error;
                    tool.duration_ms = *duration_ms;
                    tool.exit_code = *exit_code;
                    if !output.is_empty() {
                        tool.output.clone_from(output);
                    }
                    bump_step_of_tool(turn, call_id, version);
                    return true;
                }
                let step = step_for(turn, env.step_id.as_deref(), version);
                step.items.push(Item::Tool(ToolCall {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                    output: output.clone(),
                    done: true,
                    is_error: *is_error,
                    duration_ms: *duration_ms,
                    exit_code: *exit_code,
                }));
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
                output: String::new(),
                done: false,
                is_error: false,
                duration_ms: None,
                exit_code: None,
            })),
            TabEvent::FileDiff {
                call_id,
                path,
                unified_diff,
                state,
                ..
            } => {
                let existing = step.items.iter_mut().find(|item| {
                    matches!(item, Item::Diff { call_id: c, path: p, .. } if c == call_id && p == path)
                });
                let diff = Item::Diff {
                    call_id: call_id.clone(),
                    path: path.clone(),
                    diff: unified_diff.clone(),
                    state: *state,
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
                severity, message, ..
            } => step.items.push(Item::Diagnostic {
                severity: *severity,
                message: message.clone(),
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
            Some(i) => &mut self.turns[i],
            None => {
                self.turns.push(Turn {
                    id: turn_id.unwrap_or("background").to_owned(),
                    version,
                    ..Turn::default()
                });
                self.turns.last_mut().expect("just pushed")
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

fn find_tool<'a>(turn: &'a mut Turn, call_id: &str) -> Option<&'a mut ToolCall> {
    turn.steps
        .iter_mut()
        .rev()
        .flat_map(|s| s.items.iter_mut())
        .find_map(|item| match item {
            Item::Tool(tool) if tool.call_id == call_id => Some(tool),
            _ => None,
        })
}

fn bump_step_of_tool(turn: &mut Turn, call_id: &str, version: u64) {
    for step in &mut turn.steps {
        if step
            .items
            .iter()
            .any(|i| matches!(i, Item::Tool(t) if t.call_id == call_id))
        {
            step.version = version;
        }
    }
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
pub fn legacy_turns(history: &[ChatTurnEntry]) -> Vec<Turn> {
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
    turns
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

#[derive(Default)]
pub struct Store {
    pub connection: Connection,
    pub workspaces: Vec<WorkspaceDto>,
    pub tabs: Vec<TabDto>,
    pub timelines: HashMap<String, Timeline>,
    /// `turn_done_at_ms` the user has already seen per tab.
    pub seen_done: HashMap<String, u64>,
    pub revision: u64,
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
        self.sort();
        self.revision += 1;
    }

    pub fn apply_mux(&mut self, event: &MuxEvent) {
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
            }
            MuxEvent::SubagentUpdated { tab_id, subagent } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tab_id) {
                    match tab.subagents.iter_mut().find(|s| s.id == subagent.id) {
                        Some(slot) => *slot = subagent.clone(),
                        None => tab.subagents.push(subagent.clone()),
                    }
                }
            }
            MuxEvent::ChatMessage { tab_id, entry } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tab_id) {
                    tab.chat_history.push(entry.clone());
                }
            }
            MuxEvent::Unknown => return,
        }
        self.sort();
        self.revision += 1;
    }

    pub fn apply_tab_events(&mut self, tab_id: &str, events: &[TabEventEnvelope]) -> bool {
        let timeline = self.timelines.entry(tab_id.to_owned()).or_default();
        let mut changed = false;
        for env in events {
            changed |= timeline.apply(env);
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub fn mark_seen(&mut self, tab_id: &str) {
        if let Some(done) = self.tab(tab_id).and_then(|t| t.turn_done_at_ms) {
            self.seen_done.insert(tab_id.to_owned(), done);
            self.revision += 1;
        }
    }

    pub fn priority(&self, tab: &TabDto) -> Priority {
        let pending = tab.pending_approvals
            + self
                .timelines
                .get(&tab.id)
                .map_or(0, |t| t.pending_approvals.len());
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

/// Stable row keys for the stage list: one row per step. `ListState::splice` gets the
/// smallest tail range that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowKey {
    pub turn: usize,
    pub step: usize,
    pub version: u64,
}

pub fn row_keys(turns: &[Turn]) -> Vec<RowKey> {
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
        assert_eq!(ids(waiting), ["tab_core_dag"]);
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
}
