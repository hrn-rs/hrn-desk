//! Structured turns from the agent's own session log.
//!
//! The ec4ffe7 daemon only exposes a flat `chat_history`, but every tab also reports its
//! `transcript_path`: the JSONL the agent CLI writes for itself (antigravity
//! `transcript_full.jsonl` or a Claude Code project session). Both carry thinking, tool calls
//! with their results and token usage, so the feed can be structured before the daemon
//! speaks `tab_events`.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use crate::protocol::{DiagnosticSeverity, DiffState, TodoItem, TodoPhase, TodoStatus, Usage};
use crate::store::{Item, Step, ToolCall, Turn, TurnState};

/// How much of an existing log is read on attach. Older turns stay on disk.
pub const INITIAL_TAIL_BYTES: u64 = 3 * 1024 * 1024;

const TOOL_OUTPUT_CAP: usize = 16 * 1024;
const DIFF_LINE_CAP: usize = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Agy,
    Claude,
}

impl Format {
    pub fn sniff(record: &Value) -> Option<Self> {
        if record.get("step_index").is_some() {
            Some(Self::Agy)
        } else if record.get("sessionId").is_some() || record.get("uuid").is_some() {
            Some(Self::Claude)
        } else {
            None
        }
    }
}

/// Where a tool call lives, so its result can find it later.
#[derive(Clone, Copy, Debug)]
struct Slot {
    turn: usize,
    step: usize,
    item: usize,
    started_ms: Option<u64>,
}

#[derive(Default)]
pub struct TranscriptBuilder {
    format: Option<Format>,
    turns: Vec<Arc<Turn>>,
    slots: HashMap<String, Slot>,
    /// Antigravity results carry no call id: they arrive in call order.
    agy_queue: VecDeque<String>,
    last_ms: Option<u64>,
    version: u64,
}

impl TranscriptBuilder {
    pub fn turns(&self) -> &[Arc<Turn>] {
        &self.turns
    }

    pub fn format(&self) -> Option<Format> {
        self.format
    }

    pub fn push_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if self.format.is_none() {
            self.format = Format::sniff(&record);
        }
        match self.format {
            Some(Format::Agy) => self.push_agy(&record),
            Some(Format::Claude) => self.push_claude(&record),
            None => {}
        }
    }

    fn bump(&mut self) -> u64 {
        self.version += 1;
        self.version
    }

    fn new_turn(&mut self, user_text: String, attachments: usize, at: Option<u64>) {
        let (user_text, images, files) = crate::protocol::split_prompt_markers(&user_text);
        let attachments = attachments.max(images.len() + files.len());
        if let Some(last) = self.turns.last_mut()
            && needs_close(last, at)
        {
            close_turn(Arc::make_mut(last), at);
        }
        self.agy_queue.clear();
        let version = self.bump();
        self.turns.push(Arc::new(Turn {
            id: format!("tr_{}", self.turns.len()),
            user_text,
            state: TurnState::Done,
            version,
            started_ms: at,
            attachments,
            images,
            files,
            ..Turn::default()
        }));
    }

    /// The current turn, opening a headless one when the log starts mid-turn.
    fn turn(&mut self) -> usize {
        if self.turns.is_empty() {
            let at = self.last_ms;
            self.new_turn(String::new(), 0, at);
        }
        self.turns.len() - 1
    }

    /// A step for `id`, reusing the last one when the id matches.
    fn step(&mut self, id: Option<&str>) -> (usize, usize) {
        let ti = self.turn();
        let version = self.bump();
        let reuse = matches!(
            (self.turns[ti].steps.last(), id),
            (Some(last), Some(id)) if last.id.as_deref() == Some(id)
        );
        if !reuse {
            let turn = Arc::make_mut(&mut self.turns[ti]);
            turn.steps.push(Step {
                id: id.map(str::to_owned),
                items: Vec::new(),
                version,
            });
        }
        (ti, self.turns[ti].steps.len() - 1)
    }

    fn push_item(&mut self, at: (usize, usize), item: Item) -> usize {
        let version = self.bump();
        let turn = Arc::make_mut(&mut self.turns[at.0]);
        turn.version = turn.version.max(1);
        let step = &mut turn.steps[at.1];
        step.items.push(item);
        step.version = version;
        step.items.len() - 1
    }

    fn touch(&mut self, slot: Slot) {
        let version = self.bump();
        if let Some(step) = self
            .turns
            .get_mut(slot.turn)
            .and_then(|t| Arc::make_mut(t).steps.get_mut(slot.step))
        {
            step.version = version;
        }
    }

    fn push_tool(
        &mut self,
        at: (usize, usize),
        call_id: String,
        name: &str,
        args: &Value,
        when: Option<u64>,
    ) {
        let item = tool_item(&call_id, name, args);
        let ix = self.push_item(at, item);
        self.slots.insert(
            call_id,
            Slot {
                turn: at.0,
                step: at.1,
                item: ix,
                started_ms: when,
            },
        );
    }

    fn finish_tool(&mut self, call_id: &str, result: ToolResult) {
        let Some(slot) = self.slots.remove(call_id) else {
            return;
        };
        let duration = result
            .duration_ms
            .or_else(|| Some(result.at?.saturating_sub(slot.started_ms?)));
        if let Some(item) = self
            .turns
            .get_mut(slot.turn)
            .and_then(|t| Arc::make_mut(t).steps.get_mut(slot.step))
            .and_then(|s| s.items.get_mut(slot.item))
        {
            match item {
                Item::Tool(tool) => {
                    tool.done = true;
                    tool.is_error = result.is_error;
                    tool.exit_code = result.exit_code;
                    tool.duration_ms = duration;
                    tool.output = cap(result.output, TOOL_OUTPUT_CAP);
                }
                Item::Diff { state, .. } => {
                    *state = if result.is_error {
                        DiffState::Rejected
                    } else {
                        DiffState::Applied
                    };
                }
                _ => {}
            }
        }
        self.touch(slot);
    }

    fn set_usage(&mut self, usage: Usage, model: Option<&str>) {
        let ti = self.turn();
        let turn = Arc::make_mut(&mut self.turns[ti]);
        turn.usage = Some(usage);
        if let Some(model) = model {
            turn.model = Some(model.to_owned());
        }
    }

    // Antigravity: one record per step, typed by `type`.
    fn push_agy(&mut self, r: &Value) {
        let at = r
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339);
        let prev = self.last_ms;
        if at.is_some() {
            self.last_ms = at;
        }
        let kind = str_field(r, "type");
        let content = str_field(r, "content");
        let step_id = r.get("step_index").map(|v| format!("s{v}"));
        match kind {
            "USER_INPUT" => {
                let media = r.get("media").and_then(Value::as_array).map_or(0, Vec::len);
                self.new_turn(user_request(content), media, at);
            }
            "PLANNER_RESPONSE" => {
                let step = self.step(step_id.as_deref());
                let thinking = str_field(r, "thinking");
                if !thinking.trim().is_empty() {
                    let duration_ms = at.zip(prev).map(|(a, p)| a.saturating_sub(p));
                    self.push_item(
                        step,
                        Item::Thinking {
                            text: thinking.trim().to_owned(),
                            live: false,
                            duration_ms,
                        },
                    );
                }
                if !content.trim().is_empty() {
                    self.push_item(
                        step,
                        Item::Message {
                            text: content.trim_end().to_owned(),
                            live: false,
                        },
                    );
                }
                if let Some(calls) = r.get("tool_calls").and_then(Value::as_array) {
                    for (i, call) in calls.iter().enumerate() {
                        let id = format!("{}:{i}", step_id.as_deref().unwrap_or("s"));
                        let name = str_field(call, "name");
                        let args = call.get("args").cloned().unwrap_or(Value::Null);
                        self.push_tool(step, id.clone(), name, &args, at);
                        self.agy_queue.push_back(id);
                    }
                }
                let usage = Usage {
                    prompt_tokens: u64_field(r, "input_tokens") + u64_field(r, "cache_read_tokens"),
                    completion_tokens: u64_field(r, "output_tokens"),
                    total_tokens: u64_field(r, "input_tokens")
                        + u64_field(r, "cache_read_tokens")
                        + u64_field(r, "output_tokens"),
                    cache_read_tokens: r.get("cache_read_tokens").and_then(Value::as_u64),
                    reasoning_tokens: None,
                    ..Usage::default()
                };
                self.set_usage(usage, r.get("model").and_then(Value::as_str));
                if str_field(r, "status") == "CANCELED" {
                    let ti = self.turn();
                    Arc::make_mut(&mut self.turns[ti]).error = Some("cancelled".into());
                }
            }
            "GENERIC" => {
                let Some(id) = self.agy_queue.pop_front() else {
                    return;
                };
                let mut result = agy_result(content);
                result.at = at;
                if str_field(r, "status") == "ERROR" {
                    result.is_error = true;
                    if let Some(err) = r.get("error").and_then(Value::as_str)
                        && result.output.is_empty()
                    {
                        result.output = err.to_owned();
                    }
                }
                self.finish_tool(&id, result);
            }
            "SYSTEM_MESSAGE" => {
                let step = self.step(step_id.as_deref());
                self.push_item(step, Item::Note(system_note(content)));
            }
            "ERROR_MESSAGE" => {
                let step = self.step(step_id.as_deref());
                let message = str_field(r, "error").to_owned();
                self.push_item(
                    step,
                    Item::Diagnostic {
                        severity: DiagnosticSeverity::Error,
                        message,
                        artifact: None,
                    },
                );
            }
            "CHECKPOINT" => {
                let step = self.step(step_id.as_deref());
                self.push_item(step, Item::Note("Context checkpoint".into()));
            }
            _ => {}
        }
    }

    // Claude Code: typed records, assistant content split one block per line.
    fn push_claude(&mut self, r: &Value) {
        if r.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let at = r
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339);
        if at.is_some() {
            self.last_ms = at;
        }
        match str_field(r, "type") {
            "user" => self.push_claude_user(r, at),
            "assistant" => self.push_claude_assistant(r, at),
            "system" => match str_field(r, "subtype") {
                "compact_boundary" => {
                    let step = self.step(None);
                    self.push_item(step, Item::Note("Context compacted".into()));
                }
                "turn_duration" => {
                    if let Some(turn) = self.turns.last_mut() {
                        Arc::make_mut(turn).ended_ms = at;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn push_claude_user(&mut self, r: &Value, at: Option<u64>) {
        if r.get("isMeta").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let Some(content) = r.get("message").and_then(|m| m.get("content")) else {
            return;
        };
        if let Some(text) = content.as_str() {
            if let Some(text) = claude_user_text(text) {
                self.new_turn(text, 0, at);
            }
            return;
        }
        let Some(blocks) = content.as_array() else {
            return;
        };
        let mut text = String::new();
        let mut images = 0;
        for block in blocks {
            match str_field(block, "type") {
                "tool_result" => {
                    let id = str_field(block, "tool_use_id").to_owned();
                    let result = ToolResult {
                        output: block_text(block.get("content")),
                        is_error: block.get("is_error").and_then(Value::as_bool) == Some(true),
                        exit_code: None,
                        duration_ms: None,
                        at,
                    };
                    self.finish_tool(&id, result);
                }
                "text" => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(str_field(block, "text"));
                }
                "image" => images += 1,
                _ => {}
            }
        }
        if let Some(text) = claude_user_text(&text) {
            self.new_turn(text, images, at);
        } else if images > 0 {
            self.new_turn(String::new(), images, at);
        }
    }

    fn push_claude_assistant(&mut self, r: &Value, at: Option<u64>) {
        let Some(message) = r.get("message") else {
            return;
        };
        let id = message.get("id").and_then(Value::as_str);
        let model = message.get("model").and_then(Value::as_str);
        if model == Some("<synthetic>") {
            return;
        }
        let step = self.step(id);
        if let Some(blocks) = message.get("content").and_then(Value::as_array) {
            for block in blocks {
                match str_field(block, "type") {
                    "thinking" => {
                        let duration_ms = r.get("thinkingDurationMs").and_then(Value::as_u64);
                        self.push_item(
                            step,
                            Item::Thinking {
                                text: str_field(block, "thinking").trim().to_owned(),
                                live: false,
                                duration_ms,
                            },
                        );
                    }
                    "text" => {
                        let text = str_field(block, "text").trim_end();
                        if !text.is_empty() {
                            self.push_item(
                                step,
                                Item::Message {
                                    text: text.to_owned(),
                                    live: false,
                                },
                            );
                        }
                    }
                    "tool_use" => {
                        let call_id = str_field(block, "id").to_owned();
                        let name = str_field(block, "name");
                        let input = block.get("input").cloned().unwrap_or(Value::Null);
                        self.push_tool(step, call_id, name, &input, at);
                    }
                    _ => {}
                }
            }
        }
        if let Some(u) = message.get("usage") {
            let input = u64_field(u, "input_tokens")
                + u64_field(u, "cache_read_input_tokens")
                + u64_field(u, "cache_creation_input_tokens");
            let output = u64_field(u, "output_tokens");
            let usage = Usage {
                prompt_tokens: input,
                completion_tokens: output,
                total_tokens: input + output,
                cache_read_tokens: u.get("cache_read_input_tokens").and_then(Value::as_u64),
                reasoning_tokens: None,
                ..Usage::default()
            };
            self.set_usage(usage, model);
        }
    }

    /// Marks the last turn as running while the tab works on it.
    pub fn snapshot(&self, working: bool) -> Vec<Arc<Turn>> {
        let mut turns = self.turns.clone();
        if let Some(last) = turns.last_mut() {
            if working {
                if last.state != TurnState::Running || last.ended_ms.is_some() {
                    let last = Arc::make_mut(last);
                    last.state = TurnState::Running;
                    last.ended_ms = None;
                }
            } else if needs_close(last, self.last_ms) {
                close_turn(Arc::make_mut(last), self.last_ms);
            }
        }
        turns
    }
}

fn needs_close(turn: &Turn, at: Option<u64>) -> bool {
    (turn.ended_ms.is_none() && at.is_some())
        || (turn.error.is_some() && turn.state != TurnState::Error)
        || turn.steps.iter().any(|s| {
            s.items
                .iter()
                .any(|item| matches!(item, Item::Tool(tool) if !tool.done))
        })
}

fn close_turn(turn: &mut Turn, at: Option<u64>) {
    if turn.ended_ms.is_none() {
        turn.ended_ms = at;
    }
    for step in &mut turn.steps {
        for item in &mut step.items {
            if let Item::Tool(tool) = item {
                tool.done = true;
            }
        }
    }
    if turn.error.is_some() {
        turn.state = TurnState::Error;
    }
}

struct ToolResult {
    output: String,
    is_error: bool,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    at: Option<u64>,
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn u64_field(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn cap(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut cut = text.len() - max;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.replace_range(..cut, "");
    }
    text
}

fn block_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The prompt inside antigravity's `<USER_REQUEST>` envelope.
fn user_request(content: &str) -> String {
    let inner = content
        .split_once("<USER_REQUEST>")
        .and_then(|(_, rest)| rest.split_once("</USER_REQUEST>"))
        .map_or(content, |(inner, _)| inner);
    inner.trim().to_owned()
}

fn system_note(content: &str) -> String {
    let inner = content
        .split_once("<SYSTEM_MESSAGE>")
        .and_then(|(_, rest)| rest.split_once("</SYSTEM_MESSAGE>"))
        .map_or(content, |(inner, _)| inner);
    inner.trim().to_owned()
}

/// Prompt text without harness envelopes, or `None` for records that are not prompts.
fn claude_user_text(text: &str) -> Option<String> {
    let mut out = strip_tag_blocks(text, "system-reminder");
    if out.trim_start().starts_with("<local-command") {
        return None;
    }
    if let Some((_, rest)) = out.split_once("<command-name>") {
        let name = rest.split_once("</command-name>").map_or("", |(n, _)| n);
        let args = rest
            .split_once("<command-args>")
            .and_then(|(_, a)| a.split_once("</command-args>"))
            .map_or("", |(a, _)| a);
        out = format!("{name} {args}");
    }
    for tag in ["pasted_content", "pasted-content"] {
        out = strip_tag_lines(&out, tag);
    }
    let out = out.trim();
    (!out.is_empty() && !out.starts_with("Caveat:")).then(|| out.to_owned())
}

fn strip_tag_blocks(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        match rest[start..].find(&close) {
            Some(end) => rest = &rest[start + end + close.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Drops the opening and closing tag lines of `tag`, keeping what they wrap.
fn strip_tag_lines(text: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    text.lines()
        .filter(|l| {
            let t = l.trim();
            !(t.starts_with(&open) && t.ends_with('>')) && t != close
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Splits an antigravity tool result into header timings, exit code and output.
fn agy_result(content: &str) -> ToolResult {
    let mut created = None;
    let mut completed = None;
    let mut exit_code = None;
    let mut body = Vec::new();
    let mut in_output = false;
    for line in content.lines() {
        if in_output {
            body.push(line);
            continue;
        }
        if let Some(v) = line.strip_prefix("Created At: ") {
            created = created.or(parse_rfc3339(v.trim()));
        } else if let Some(v) = line.strip_prefix("Completed At: ") {
            completed = completed.or(parse_rfc3339(v.trim()));
        } else if let Some(v) = line.strip_prefix("Command exited with code ") {
            exit_code = v.trim_end_matches('.').trim().parse().ok();
        } else if line.trim() == "Command output:" {
            in_output = true;
            body.clear();
        } else {
            body.push(line);
        }
    }
    let output = body.join("\n").trim_matches('\n').to_owned();
    ToolResult {
        is_error: exit_code.is_some_and(|c| c != 0),
        exit_code,
        duration_ms: created.zip(completed).map(|(a, b)| b.saturating_sub(a)),
        output,
        at: None,
    }
}

/// A tool call item: edits become diffs, plans become todo lists.
fn tool_item(call_id: &str, name: &str, args: &Value) -> Item {
    let path = ["file_path", "Path", "path", "TargetFile"]
        .iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let pairs = |list: &Value, old_key: &str, new_key: &str| -> Vec<(String, String)> {
        list.as_array()
            .map(|edits| {
                edits
                    .iter()
                    .map(|e| {
                        (
                            str_field(e, old_key).to_owned(),
                            str_field(e, new_key).to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let edits: Option<Vec<(String, String)>> = match name {
        "Edit" => Some(vec![(
            str_field(args, "old_string").to_owned(),
            str_field(args, "new_string").to_owned(),
        )]),
        "MultiEdit" => Some(pairs(&args["edits"], "old_string", "new_string")),
        "Write" => Some(vec![(String::new(), str_field(args, "content").to_owned())]),
        "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
            let mut list = pairs(&args["Edits"], "Target", "Replacement");
            if list.is_empty() {
                list.extend(pairs(
                    &args["ReplacementChunks"],
                    "TargetContent",
                    "ReplacementContent",
                ));
            }
            if list.is_empty() {
                list.push((
                    str_field(args, "Target").to_owned(),
                    str_field(args, "Replacement").to_owned(),
                ));
            }
            Some(list)
        }
        "write_file" | "write_to_file" => Some(vec![(
            String::new(),
            ["Content", "CodeContent"]
                .iter()
                .find_map(|k| args.get(*k).and_then(Value::as_str))
                .unwrap_or("")
                .to_owned(),
        )]),
        _ => None,
    };
    if let Some(edits) = edits
        && !path.is_empty()
    {
        let diff = edits
            .iter()
            .map(|(old, new)| unified_diff(old, new, 3))
            .collect::<Vec<_>>()
            .join("\n");
        let (added, removed) = crate::protocol::diff_line_counts(&diff);
        return Item::Diff {
            call_id: call_id.to_owned(),
            path,
            diff,
            state: DiffState::Proposed,
            added,
            removed,
            artifact: None,
        };
    }
    let todos = match name {
        "TodoWrite" => args["todos"].as_array().map(|list| {
            list.iter()
                .map(|t| (str_field(t, "content"), str_field(t, "status")))
                .collect::<Vec<_>>()
        }),
        "update_steps" => args["steps"].as_array().map(|list| {
            list.iter()
                .map(|t| (str_field(t, "title"), str_field(t, "status")))
                .collect::<Vec<_>>()
        }),
        _ => None,
    };
    if let Some(list) = todos {
        let tasks = list
            .into_iter()
            .map(|(content, status)| TodoItem {
                content: content.to_owned(),
                status: match status {
                    "completed" | "done" => TodoStatus::Completed,
                    "in_progress" => TodoStatus::InProgress,
                    "cancelled" | "abandoned" => TodoStatus::Abandoned,
                    _ => TodoStatus::Pending,
                },
            })
            .collect();
        return Item::Todos(vec![TodoPhase {
            name: String::new(),
            tasks,
        }]);
    }
    Item::Tool(ToolCall {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: args.to_string(),
        ..ToolCall::default()
    })
}

/// Line diff of an edit as a unified diff with `context` lines around each change.
pub fn unified_diff(old: &str, new: &str, context: usize) -> String {
    let a: Vec<&str> = if old.is_empty() {
        Vec::new()
    } else {
        old.lines().collect()
    };
    let b: Vec<&str> = if new.is_empty() {
        Vec::new()
    } else {
        new.lines().collect()
    };
    let ops = if a.len() <= DIFF_LINE_CAP && b.len() <= DIFF_LINE_CAP {
        lcs_ops(&a, &b)
    } else {
        a.iter()
            .map(|_| Op::Del)
            .chain(b.iter().map(|_| Op::Add))
            .collect()
    };
    // (op, old line index, new line index)
    let mut rows = Vec::with_capacity(ops.len());
    let (mut i, mut j) = (0, 0);
    for op in ops {
        rows.push((op, i, j));
        match op {
            Op::Same => {
                i += 1;
                j += 1;
            }
            Op::Del => i += 1,
            Op::Add => j += 1,
        }
    }
    let changed: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.0 != Op::Same)
        .map(|(k, _)| k)
        .collect();
    let mut out = String::new();
    let mut k = 0;
    while k < changed.len() {
        let start = changed[k].saturating_sub(context);
        let mut end = changed[k];
        while k < changed.len() && changed[k] <= end + 2 * context + 1 {
            end = changed[k];
            k += 1;
        }
        let end = (end + context + 1).min(rows.len());
        let hunk = &rows[start..end];
        let old_len = hunk.iter().filter(|r| r.0 != Op::Add).count();
        let new_len = hunk.iter().filter(|r| r.0 != Op::Del).count();
        let (_, oi, nj) = hunk[0];
        out.push_str(&format!(
            "@@ -{},{old_len} +{},{new_len} @@\n",
            oi + 1,
            nj + 1
        ));
        for (op, oi, nj) in hunk {
            let (mark, line) = match op {
                Op::Same => (' ', a[*oi]),
                Op::Del => ('-', a[*oi]),
                Op::Add => ('+', b[*nj]),
            };
            out.push(mark);
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Same,
    Del,
    Add,
}

fn lcs_ops(a: &[&str], b: &[&str]) -> Vec<Op> {
    let (n, m) = (a.len(), b.len());
    let mut table = vec![0u16; (n + 1) * (m + 1)];
    let at = |i: usize, j: usize| i * (m + 1) + j;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[at(i, j)] = if a[i] == b[j] {
                table[at(i + 1, j + 1)] + 1
            } else {
                table[at(i + 1, j)].max(table[at(i, j + 1)])
            };
        }
    }
    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push(Op::Same);
            i += 1;
            j += 1;
        } else if table[at(i + 1, j)] >= table[at(i, j + 1)] {
            ops.push(Op::Del);
            i += 1;
        } else {
            ops.push(Op::Add);
            j += 1;
        }
    }
    ops.extend(std::iter::repeat_n(Op::Del, n - i));
    ops.extend(std::iter::repeat_n(Op::Add, m - j));
    ops
}

/// `YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)` to unix milliseconds.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = &s[19..];
    let mut millis = 0i64;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        let ms: String = frac[..digits]
            .chars()
            .chain("000".chars())
            .take(3)
            .collect();
        millis = ms.parse().ok()?;
        rest = &frac[digits..];
    }
    let offset_min = match rest.as_bytes().first()? {
        b'Z' | b'z' => 0,
        sign @ (b'+' | b'-') => {
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            let total = oh * 60 + om;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    // Days from civil, Howard Hinnant's algorithm.
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    u64::try_from(secs * 1000 + millis).ok()
}

/// Follows a session log as it grows. Reads only appended bytes after the first poll.
pub struct TranscriptTail {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    builder: TranscriptBuilder,
}

impl TranscriptTail {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
            partial: Vec::new(),
            builder: TranscriptBuilder::default(),
        }
    }

    pub fn builder(&self) -> &TranscriptBuilder {
        &self.builder
    }

    /// Reads whatever was appended. Returns whether any record arrived.
    pub fn poll(&mut self) -> io::Result<bool> {
        let mut file = File::open(&self.path)?;
        let len = file.metadata()?.len();
        if len < self.offset {
            // Rotated or truncated: start over.
            *self = Self::new(self.path.clone());
        }
        if len == self.offset {
            return Ok(false);
        }
        let mut skip_partial_line = false;
        if self.offset == 0 && len > INITIAL_TAIL_BYTES {
            self.offset = len - INITIAL_TAIL_BYTES;
            skip_partial_line = true;
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        file.take(len - self.offset).read_to_end(&mut buf)?;
        self.offset += buf.len() as u64;
        let mut data = std::mem::take(&mut self.partial);
        data.extend_from_slice(&buf);
        let mut start = 0;
        if skip_partial_line {
            start = data
                .iter()
                .position(|b| *b == b'\n')
                .map_or(data.len(), |p| p + 1);
        }
        let mut any = false;
        while let Some(nl) = data[start..].iter().position(|b| *b == b'\n') {
            let line = &data[start..start + nl];
            if let Ok(text) = std::str::from_utf8(line) {
                self.builder.push_line(text);
                any = true;
            }
            start += nl + 1;
        }
        self.partial = data[start..].to_vec();
        Ok(any)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(lines: &[&str]) -> TranscriptBuilder {
        let mut b = TranscriptBuilder::default();
        for line in lines {
            b.push_line(line);
        }
        b
    }

    #[test]
    fn rfc3339_handles_zones_and_fractions() {
        let utc = parse_rfc3339("2026-12-12T10:30:37Z").unwrap();
        let local = parse_rfc3339("2026-12-12T15:30:37+05:00").unwrap();
        assert_eq!(utc, local);
        assert_eq!(parse_rfc3339("1970-01-01T00:00:01.250Z"), Some(1250));
        assert_eq!(parse_rfc3339("garbage"), None);
    }

    #[test]
    fn agy_records_become_structured_turns() {
        let b = build(&[
            r#"{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-12T10:00:00Z","content":"<USER_REQUEST>\nfix the window\n</USER_REQUEST>\n<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"}"#,
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-12T10:00:04Z","model":"gemini","input_tokens":10,"cache_read_tokens":90,"output_tokens":5,"thinking":"look at hit test","tool_calls":[{"name":"run_command","args":{"CommandLine":"cargo test"}},{"name":"edit_file","args":{"Path":"a.rs","Target":"let a = 1;","Replacement":"let a = 2;"}}]}"#,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-12T10:00:09Z","content":"Created At: 2026-12-12T15:00:05+05:00\nCompleted At: 2026-12-12T15:00:08+05:00\nCommand exited with code 1.\n\nCommand output:\nerror[E0425]"}"#,
            r#"{"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-12T10:00:10Z","content":"Created At: x\nOK"}"#,
            r#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-12T10:00:12Z","model":"gemini","content":"**Done.**"}"#,
        ]);
        assert_eq!(b.format(), Some(Format::Agy));
        let turns = b.snapshot(false);
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn.user_text, "fix the window");
        assert_eq!(turn.model.as_deref(), Some("gemini"));
        let items = &turn.steps[0].items;
        assert!(matches!(
            &items[0],
            Item::Thinking {
                duration_ms: Some(4000),
                ..
            }
        ));
        let Item::Tool(tool) = &items[1] else {
            panic!("{items:?}")
        };
        assert_eq!(tool.exit_code, Some(1));
        assert!(tool.is_error && tool.done);
        assert_eq!(tool.duration_ms, Some(3000));
        assert_eq!(tool.output, "error[E0425]");
        let Item::Diff {
            path, diff, state, ..
        } = &items[2]
        else {
            panic!()
        };
        assert_eq!(path, "a.rs");
        assert_eq!(*state, DiffState::Applied);
        assert!(diff.contains("-let a = 1;\n+let a = 2;"));
        assert!(
            matches!(&turn.steps[1].items[0], Item::Message { text, .. } if text == "**Done.**")
        );
    }

    #[test]
    fn claude_records_pair_tools_and_skip_meta() {
        let b = build(&[
            r#"{"type":"user","sessionId":"s","uuid":"1","timestamp":"2026-12-12T10:00:00.000Z","message":{"role":"user","content":"hello <system-reminder>noise</system-reminder>"}}"#,
            r#"{"type":"user","sessionId":"s","uuid":"m","isMeta":true,"message":{"role":"user","content":"Caveat: meta"}}"#,
            r#"{"type":"assistant","sessionId":"s","uuid":"2","timestamp":"2026-12-12T10:00:01.000Z","thinkingDurationMs":2500,"message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"thinking","thinking":""}]}}"#,
            r#"{"type":"assistant","sessionId":"s","uuid":"3","timestamp":"2026-12-12T10:00:02.000Z","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":3,"cache_read_input_tokens":1000,"output_tokens":20}}}"#,
            r#"{"type":"user","sessionId":"s","uuid":"4","timestamp":"2026-12-12T10:00:03.500Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":"a\nb"}]}}"#,
            r#"{"type":"assistant","sessionId":"s","uuid":"5","isSidechain":true,"message":{"id":"msg_x","content":[{"type":"text","text":"sub"}]}}"#,
            r#"{"type":"assistant","sessionId":"s","uuid":"6","timestamp":"2026-12-12T10:00:04.000Z","message":{"id":"msg_2","model":"claude-opus-5-5","content":[{"type":"text","text":"Готово."}]}}"#,
        ]);
        assert_eq!(b.format(), Some(Format::Claude));
        let turns = b.snapshot(true);
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn.user_text, "hello");
        assert_eq!(turn.state, TurnState::Running);
        assert_eq!(turn.steps.len(), 2);
        assert!(matches!(
            &turn.steps[0].items[0],
            Item::Thinking {
                duration_ms: Some(2500),
                ..
            }
        ));
        let Item::Tool(tool) = &turn.steps[0].items[1] else {
            panic!()
        };
        assert_eq!(
            (tool.output.as_str(), tool.duration_ms),
            ("a\nb", Some(1500))
        );
        assert_eq!(turn.usage.unwrap().prompt_tokens, 1003);
    }

    #[test]
    fn unified_diff_keeps_context_and_counts() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nb\nc\nD\ne\nf\ng\nh\n";
        let diff = unified_diff(old, new, 2);
        assert_eq!(diff, "@@ -2,5 +2,5 @@\n b\n c\n-d\n+D\n e\n f\n");
        assert_eq!(unified_diff("", "x\ny", 3), "@@ -1,0 +1,2 @@\n+x\n+y\n");
    }

    #[test]
    fn tail_reads_only_appended_lines() {
        let dir = std::env::temp_dir().join(format!("hrn-desk-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        std::fs::write(
            &path,
            "{\"step_index\":1,\"type\":\"USER_INPUT\",\"content\":\"one\"}\n{\"step_index\":2,",
        )
        .unwrap();
        let mut tail = TranscriptTail::new(&path);
        assert!(tail.poll().unwrap());
        assert_eq!(tail.builder().turns().len(), 1);
        assert!(!tail.poll().unwrap());
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, b"\"type\":\"USER_INPUT\",\"content\":\"two\"}\n")
            .unwrap();
        assert!(tail.poll().unwrap());
        assert_eq!(tail.builder().turns()[1].user_text, "two");
        std::fs::remove_dir_all(&dir).ok();
    }
}
