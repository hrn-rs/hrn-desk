//! The structured conversation feed: user prompt cards, rendered assistant markdown,
//! thinking pills, tool rows that expand to their output, inline diffs and plans.

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontStyle, FontWeight, Hsla, SharedString, Stateful,
    StyledText, TextRun, Window, div, font, px,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use hrn_desk_core::client::ArtifactBody;
use hrn_desk_core::protocol::{
    ArtifactRef, DiagnosticSeverity, DiffState, SubagentStatus, TabStatus, TodoStatus, ToolStatus,
};
use hrn_desk_core::queue::{QueueState, QueuedPrompt, daemon_queued};
use hrn_desk_core::settings::ToolCards;
#[cfg(test)]
use hrn_desk_core::store::RowKey;
use hrn_desk_core::store::{ArtifactState, Item, ToolCall};
use hrn_desk_core::{Turn, TurnState};

use crate::desk::Desk;
use crate::diff::{self, LineKind};
use crate::markdown;
use crate::notice::{
    EventUpdate, NoticeKind, NoticeTone, SystemNotice, is_system_notice, parse_system_notice,
};
use crate::select::{SegKey, Segment, copy_button_lazy};
use crate::theme::{
    STAGE_MAX_WIDTH, W1, W2, W3, W4, W5, accent, code_bg, fail, ink, mono, mono_family, ok, tone,
    warn, warn_ink,
};

/// Which feed rows count as jump stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpFilter {
    /// Both user prompts and agent text replies (skips tool-only / thinking-only rows).
    AllMessages,
    /// Only agent text replies (skips user prompts and tool-only / thinking-only rows).
    AgentReplies,
}

/// Direction for message-to-message jumps in the feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpDir {
    Prev,
    Next,
}

/// Duration of the brief accent highlight after jumping to a message.
pub const JUMP_FLASH_DURATION: Duration = Duration::from_millis(750);

/// Smooth opacity curve (0..1) for the jump highlight: 150ms hold then 600ms cubic ease-out.
pub fn jump_flash_alpha(elapsed: Duration) -> f32 {
    if elapsed >= JUMP_FLASH_DURATION {
        return 0.0;
    }
    let ms = elapsed.as_secs_f32() * 1000.0;
    if ms <= 150.0 {
        1.0
    } else {
        let t = ((ms - 150.0) / 600.0).clamp(0.0, 1.0);
        let inv = 1.0 - t;
        inv * inv * inv
    }
}

/// Sorted list-row indices in `rows` that represent navigable messages under `filter`.
#[cfg(test)]
pub fn message_stops(rows: &[RowKey], turns: &[Arc<Turn>], filter: JumpFilter) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter_map(|(ix, key)| {
            let turn = turns.get(key.turn)?;
            if key.step == PROMPT {
                if filter == JumpFilter::AgentReplies {
                    return None;
                }
                let text = turn.user_text.trim();
                let has_user_msg = (!text.is_empty() && !is_system_notice(text))
                    || !turn.images.is_empty()
                    || !turn.files.is_empty();
                has_user_msg.then_some(ix)
            } else {
                let step = turn.steps.get(key.step)?;
                let has_reply = step.items.iter().any(
                    |item| matches!(item, Item::Message { text, .. } if !text.trim().is_empty()),
                );
                has_reply.then_some(ix)
            }
        })
        .collect()
}

/// Picks the next/previous row index to jump to from the current scroll or focused-jump anchor.
pub fn pick_jump_target(
    stops: &[usize],
    anchor_row: usize,
    anchor_offset_px: f32,
    pinned_bottom: bool,
    last_stop_top_offscreen: bool,
    focused: Option<usize>,
    dir: JumpDir,
) -> Option<usize> {
    if stops.is_empty() {
        return None;
    }
    if let Some(focused_row) = focused {
        return match dir {
            JumpDir::Prev => stops.iter().rev().copied().find(|&s| s < focused_row),
            JumpDir::Next => stops.iter().copied().find(|&s| s > focused_row),
        };
    }
    if pinned_bottom {
        return match dir {
            JumpDir::Prev => {
                let last = *stops.last()?;
                if last_stop_top_offscreen || stops.len() < 2 {
                    Some(last)
                } else {
                    Some(stops[stops.len() - 2])
                }
            }
            JumpDir::Next => None,
        };
    }
    match dir {
        JumpDir::Prev => {
            if anchor_offset_px > 32.0 && stops.binary_search(&anchor_row).is_ok() {
                return Some(anchor_row);
            }
            stops.iter().rev().copied().find(|&s| s < anchor_row)
        }
        JumpDir::Next => stops.iter().copied().find(|&s| s > anchor_row),
    }
}

/// 1-based `(current, total)` position among `stops` for the compact header indicator.
pub fn current_stop_position(
    stops: &[usize],
    top_ix: usize,
    pinned_bottom: bool,
    focused: Option<usize>,
) -> Option<(usize, usize)> {
    if stops.is_empty() {
        return None;
    }
    let total = stops.len();
    if let Some(focused_row) = focused {
        let idx = stops
            .binary_search(&focused_row)
            .unwrap_or_else(|ins| ins.saturating_sub(1));
        return Some((idx + 1, total));
    }
    if pinned_bottom {
        return Some((total, total));
    }
    let idx = stops.partition_point(|&s| s <= top_ix).saturating_sub(1);
    Some((idx + 1, total))
}

/// Expansion key: (turn, step, item). Steps use `usize::MAX` for the prompt row.
pub type Key = (usize, usize, usize);

const PROMPT: usize = usize::MAX;
const GROUP_BASE: usize = usize::MAX / 2;
const COLLAPSED_PROMPT_CHARS: usize = 900;
const COLLAPSED_PROMPT_LINES: usize = 10;
const DIFF_PREVIEW_LINES: usize = 14;
const DIFF_FULL_LINES: usize = 400;
const DIFF_CHUNK_LINES: usize = 20;
const TOOL_PREVIEW_LINES: usize = 10;
const TOOL_COMMAND_PREVIEW_LINES: usize = 6;
const TOOL_COMMAND_PREVIEW_CHARS: usize = 600;
const TOOL_CHUNK_LINES: usize = 24;
const THINKING_CHUNK_LINES: usize = 24;
const PREVIEW_SLACK: usize = 2;
const TOOL_OUTPUT_LINES: usize = 400;
const ARTIFACT_VIEW_LINES: usize = 1200;
const DIFF_ARTIFACT_LINES: usize = 2000;

/// One virtualized row in the stage `ListState`.
///
/// Steps with dozens or hundreds of items (such as long Claude Code turns where the daemon
/// emits `step_id: null` across 200+ tool calls and messages) are projected into small,
/// bounded-height rows so GPUI only lays out, shapes and paints the ~4–10 rows intersecting
/// the viewport instead of a monolithic 80,000 px container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedRow {
    pub turn: usize,
    /// `usize::MAX` for prompt / turn tail / queued rows; otherwise the `Turn::steps` index.
    pub step: usize,
    pub kind: FeedRowKind,
    /// Top spacing in logical pixels (`0`, `8`, `10`, `14`, `16`, `34`).
    pub top_pad: u16,
    /// Content fingerprint for minimal prefix+suffix `ListState::splice` updates.
    pub version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedRowKind {
    Prompt,
    MessageChunk {
        item: usize,
        block_start: usize,
        block_end: usize,
        is_first: bool,
        is_last: bool,
    },
    ThinkingSingle {
        item: usize,
    },
    ThinkingHeader {
        item: usize,
    },
    ThinkingChunk {
        item: usize,
        chunk_ix: usize,
        byte_start: usize,
        byte_end: usize,
    },
    ToolGroupHeader {
        first_item: usize,
        count: usize,
        open: bool,
    },
    ToolCard {
        item: usize,
        nested: bool,
        is_first_in_group: bool,
        is_last_in_group: bool,
    },
    ToolHeader {
        item: usize,
        nested: bool,
        is_first_in_group: bool,
    },
    ToolArtifactBar {
        item: usize,
        nested: bool,
    },
    ToolCommandChunk {
        item: usize,
        nested: bool,
        line_start: usize,
        line_end: usize,
        is_first: bool,
        is_last: bool,
    },
    ToolOutputChunk {
        item: usize,
        nested: bool,
        line_start: usize,
        line_end: usize,
        hidden_earlier: usize,
        hidden_more: usize,
        is_first: bool,
        is_last: bool,
    },
    ToolFooter {
        item: usize,
        nested: bool,
        is_last_in_group: bool,
    },
    DiffCard {
        item: usize,
    },
    DiffHeader {
        item: usize,
    },
    DiffChunk {
        item: usize,
        line_start: usize,
        line_end: usize,
        is_first: bool,
        is_last: bool,
    },
    DiffFooter {
        item: usize,
    },
    Item {
        item: usize,
    },
    TurnTail,
    Queued,
}

/// Minimal `(old_range, new_count)` splice transforming `old` into `new`, preserving both
/// unchanged prefix and unchanged suffix so expanding a card mid-feed or streaming at the
/// tail keeps every untouched row's measured height in `ListState`.
pub(crate) fn splice_feed_rows(
    old: &[FeedRow],
    new: &[FeedRow],
) -> Option<(std::ops::Range<usize>, usize)> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let max_suffix = (old.len() - prefix).min(new.len() - prefix);
    let suffix = old[old.len() - max_suffix..]
        .iter()
        .rev()
        .zip(new[new.len() - max_suffix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    Some((prefix..old_end, new_end - prefix))
}

/// Sorted list-row indices in virtualized `FeedRow`s that represent navigable messages.
pub(crate) fn feed_message_stops(
    rows: &[FeedRow],
    turns: &[Arc<Turn>],
    filter: JumpFilter,
) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter_map(|(ix, row)| match row.kind {
            FeedRowKind::Prompt => {
                if filter == JumpFilter::AgentReplies {
                    return None;
                }
                let turn = turns.get(row.turn)?;
                let text = turn.user_text.trim();
                let has_user_msg = (!text.is_empty() && !is_system_notice(text))
                    || !turn.images.is_empty()
                    || !turn.files.is_empty();
                has_user_msg.then_some(ix)
            }
            FeedRowKind::MessageChunk {
                item,
                is_first: true,
                ..
            } => {
                let msg = turns.get(row.turn)?.steps.get(row.step)?.items.get(item)?;
                matches!(msg, Item::Message { text, .. } if !text.trim().is_empty()).then_some(ix)
            }
            _ => None,
        })
        .collect()
}

/// Fast O(1) content fingerprint for cache validation without hashing megabytes on every check.
fn fast_str_sig(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    let b = s.as_bytes();
    b.len().hash(&mut h);
    let head = b.len().min(64);
    b[..head].hash(&mut h);
    if b.len() > 64 {
        b[b.len() - 64..].hash(&mut h);
    }
    h.finish()
}

/// Byte `(start, end)` range of every logical line in `text`, matching `str::lines()`.
fn line_byte_ranges(text: &str) -> Vec<(usize, usize)> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            out.push((start, end));
            start = i + 1;
        }
    }
    if start < bytes.len() {
        let mut end = bytes.len();
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        out.push((start, end));
    }
    out
}

const TOOL_OUTPUT_LINE_MAX_CHARS: usize = 240;
const TOOL_COMMAND_LINE_MAX_CHARS: usize = 600;

/// Joins `ranges[slice]` from `source` with `'\n'` in one allocation, capping individual
/// display lines at `max_line_chars` so a 26 KB single-line minified output does not force
/// HarfBuzz to shape tens of thousands of horizontally clipped off-screen glyphs.
fn join_line_ranges(
    source: &str,
    ranges: &[(usize, usize)],
    slice: std::ops::Range<usize>,
    max_line_chars: usize,
) -> String {
    let end = slice.end.min(ranges.len());
    let start = slice.start.min(end);
    let sub = &ranges[start..end];
    if sub.is_empty() {
        return String::new();
    }
    let cap: usize = sub
        .iter()
        .map(|(a, b)| (b - a).min(max_line_chars.saturating_mul(4)) + 4)
        .sum();
    let mut out = String::with_capacity(cap);
    for (i, &(a, b)) in sub.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let line = &source[a..b];
        if line.len() <= max_line_chars {
            out.push_str(line);
        } else if let Some((cut, _)) = line.char_indices().nth(max_line_chars) {
            out.push_str(&line[..cut]);
            out.push('\u{2026}');
        } else {
            out.push_str(line);
        }
    }
    out
}

fn preview_command_text(command: &str, ranges: &[(usize, usize)]) -> (SharedString, usize) {
    if ranges.is_empty() {
        return (SharedString::default(), 0);
    }
    let take_lines = ranges.len().min(TOOL_COMMAND_PREVIEW_LINES);
    let mut out = join_line_ranges(command, ranges, 0..take_lines, TOOL_COMMAND_LINE_MAX_CHARS);
    let mut hidden_lines = ranges.len().saturating_sub(take_lines);
    let char_count = out.chars().count();
    if char_count > TOOL_COMMAND_PREVIEW_CHARS {
        let cut: String = out.chars().take(TOOL_COMMAND_PREVIEW_CHARS).collect();
        out = format!("{}\u{2026}", cut.trim_end());
        if hidden_lines == 0 {
            hidden_lines = 1;
        }
    }
    (SharedString::from(out), hidden_lines)
}

/// Parsed metadata for one `ToolCall`, cached per `(turn, step, item)` so `serde_json::from_str`
/// and `.lines()` scanning run once instead of twice per tool on every 180Hz scroll frame.
#[derive(Clone, Debug)]
pub(crate) struct ToolMeta {
    args_sig: u64,
    out_sig: u64,
    title_sig: u64,
    pub subject: SharedString,
    pub command: SharedString,
    pub command_preview: SharedString,
    pub command_hidden_lines: usize,
    pub long_command: bool,
    pub has_nonempty_output: bool,
    pub multi_line_output: bool,
    pub command_line_ranges: Vec<(usize, usize)>,
    pub output_line_ranges: Vec<(usize, usize)>,
}

impl ToolMeta {
    fn compute(tool: &ToolCall, args_sig: u64, out_sig: u64, title_sig: u64) -> Self {
        let parsed: Option<serde_json::Value> = serde_json::from_str(&tool.arguments).ok();
        let (mut subject, command) = match parsed {
            Some(v) => {
                let raw_main = main_arg(&v);
                let mut subj = first_line(&raw_main, 160);
                if let (Some(start), Some(end)) = (
                    v.get("StartLine").and_then(serde_json::Value::as_u64),
                    v.get("EndLine").and_then(serde_json::Value::as_u64),
                ) {
                    subj.push_str(&format!(":{start}-{end}"));
                }
                if let Some(server) = v.get("ServerName").and_then(|x| x.as_str()) {
                    subj = format!("{server} \u{00B7} {subj}");
                }
                (subj, raw_main.trim().to_owned())
            }
            None => (
                first_line(&tool.arguments, 160),
                tool.arguments.trim().to_owned(),
            ),
        };
        if subject.is_empty()
            && let Some(title) = &tool.title
        {
            subject = first_line(title, 160);
        }
        let long_command = command.chars().count() > 80 || command.contains('\n');
        let command_line_ranges = line_byte_ranges(&command);
        let (command_preview, command_hidden_lines) =
            preview_command_text(&command, &command_line_ranges);
        let trimmed_out = tool.output.trim_end();
        let has_nonempty_output = !trimmed_out.trim().is_empty();
        let output_line_ranges = line_byte_ranges(trimmed_out);
        let multi_line_output = tool.output.trim().lines().nth(1).is_some();
        Self {
            args_sig,
            out_sig,
            title_sig,
            subject: SharedString::from(subject),
            command: SharedString::from(command),
            command_preview,
            command_hidden_lines,
            long_command,
            has_nonempty_output,
            multi_line_output,
            command_line_ranges,
            output_line_ranges,
        }
    }
}

type LineRanges = Arc<Vec<(usize, usize)>>;

#[derive(Default)]
pub(crate) struct ToolMetaCache {
    tools: RefCell<HashMap<Key, Arc<ToolMeta>>>,
    artifact_lines: RefCell<HashMap<(usize, usize), LineRanges>>,
}

impl ToolMetaCache {
    pub fn clear(&self) {
        self.tools.borrow_mut().clear();
        self.artifact_lines.borrow_mut().clear();
    }

    pub fn get(&self, key: Key, tool: &ToolCall) -> Arc<ToolMeta> {
        let args_sig = fast_str_sig(&tool.arguments);
        let out_sig = fast_str_sig(&tool.output);
        let title_sig = tool.title.as_deref().map_or(0, fast_str_sig);
        if let Some(hit) = self.tools.borrow().get(&key)
            && hit.args_sig == args_sig
            && hit.out_sig == out_sig
            && hit.title_sig == title_sig
        {
            return Arc::clone(hit);
        }
        let meta = Arc::new(ToolMeta::compute(tool, args_sig, out_sig, title_sig));
        self.tools.borrow_mut().insert(key, Arc::clone(&meta));
        meta
    }

    pub fn artifact_line_ranges(&self, body: &Arc<ArtifactBody>) -> Arc<Vec<(usize, usize)>> {
        let key = (Arc::as_ptr(body) as usize, body.text.len());
        if let Some(hit) = self.artifact_lines.borrow().get(&key) {
            return Arc::clone(hit);
        }
        let ranges = Arc::new(line_byte_ranges(body.text.trim_end()));
        let mut map = self.artifact_lines.borrow_mut();
        if map.len() > 64 {
            map.clear();
        }
        map.insert(key, Arc::clone(&ranges));
        ranges
    }
}

/// Byte `(start, end)` chunks into `text.trim()` when a thinking block exceeds
/// `THINKING_CHUNK_LINES`, or empty when it fits cleanly in one row.
fn thinking_body_chunks(trimmed: &str) -> Vec<(usize, usize)> {
    let ranges = line_byte_ranges(trimmed);
    if ranges.len() <= THINKING_CHUNK_LINES {
        return Vec::new();
    }
    let mut chunks = Vec::with_capacity(ranges.len().div_ceil(THINKING_CHUNK_LINES));
    let mut i = 0;
    while i < ranges.len() {
        let end_ix = (i + THINKING_CHUNK_LINES).min(ranges.len());
        let byte_start = ranges[i].0;
        let byte_end = ranges[end_ix - 1].1;
        chunks.push((byte_start, byte_end));
        i = end_ix;
    }
    chunks
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Shell,
    Read,
    Search,
    Web,
    Agent,
    Mcp,
    Other,
}

impl ToolKind {
    pub fn of(name: &str) -> Self {
        let n = name.to_ascii_lowercase();
        if n.starts_with("mcp__") || n == "call_mcp_tool" {
            Self::Mcp
        } else if matches!(
            n.as_str(),
            "bash"
                | "run_command"
                | "shell"
                | "powershell"
                | "exec"
                | "command_status"
                | "manage_task"
                | "bashoutput"
                | "killshell"
                | "send_command_input"
        ) {
            Self::Shell
        } else if matches!(
            n.as_str(),
            "read"
                | "read_file"
                | "view_file"
                | "list_dir"
                | "ls"
                | "notebookread"
                | "view_file_outline"
                | "view_code_item"
        ) {
            Self::Read
        } else if matches!(
            n.as_str(),
            "grep"
                | "glob"
                | "search"
                | "find"
                | "grep_search"
                | "codebase_search"
                | "find_by_name"
                | "toolsearch"
        ) {
            Self::Search
        } else if matches!(
            n.as_str(),
            "webfetch"
                | "websearch"
                | "web_fetch"
                | "search_web"
                | "read_url_content"
                | "read_browser_page"
        ) {
            Self::Web
        } else if matches!(
            n.as_str(),
            "task"
                | "agent"
                | "invoke_subagent"
                | "send_message"
                | "manage_subagents"
                | "swarm_wait"
                | "sendmessage"
        ) {
            Self::Agent
        } else {
            Self::Other
        }
    }

    /// Name first; the ACP `kind` only fills in for names this table does not know.
    pub fn of_tool(tool: &ToolCall) -> Self {
        let by_name = Self::of(&tool.name);
        if by_name != Self::Other {
            return by_name;
        }
        match tool.kind.as_deref() {
            Some("read") => Self::Read,
            Some("search") => Self::Search,
            Some("execute") => Self::Shell,
            Some("fetch") => Self::Web,
            _ => by_name,
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Shell => "\u{E756}",
            Self::Read => "\u{E8A5}",
            Self::Search => "\u{E721}",
            Self::Web => "\u{E774}",
            Self::Agent => "\u{E716}",
            Self::Mcp => "\u{E943}",
            Self::Other => "\u{E90F}",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Shell => "Run",
            Self::Read => "Read",
            Self::Search => "Search",
            Self::Web => "Web",
            Self::Agent => "Agent",
            Self::Mcp => "MCP",
            Self::Other => "Tool",
        }
    }
}

/// The most telling argument of a tool call: a command, a path or a pattern.
#[cfg(test)]
pub fn tool_subject(tool: &ToolCall) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_str(&tool.arguments).ok();
    let Some(v) = parsed else {
        return first_line(&tool.arguments, 160);
    };
    let mut subject = first_line(&main_arg(&v), 160);
    if let (Some(start), Some(end)) = (
        v.get("StartLine").and_then(serde_json::Value::as_u64),
        v.get("EndLine").and_then(serde_json::Value::as_u64),
    ) {
        subject.push_str(&format!(":{start}-{end}"));
    }
    if let Some(server) = v.get("ServerName").and_then(|x| x.as_str()) {
        subject = format!("{server} \u{00B7} {subject}");
    }
    subject
}

/// The whole main argument, every line of a multi-line command included.
pub fn tool_command(tool: &ToolCall) -> String {
    match serde_json::from_str::<serde_json::Value>(&tool.arguments) {
        Ok(v) => main_arg(&v).trim().to_owned(),
        Err(_) => tool.arguments.trim().to_owned(),
    }
}

fn main_arg(v: &serde_json::Value) -> String {
    const KEYS: &[&str] = &[
        "command",
        "CommandLine",
        "cmd",
        "file_path",
        "Path",
        "path",
        "AbsolutePath",
        "DirectoryPath",
        "pattern",
        "Pattern",
        "query",
        "Query",
        "url",
        "Url",
        "description",
        "Prompt",
        "prompt",
        "ToolName",
        "TaskId",
        "Message",
    ];
    KEYS.iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_str()).map(str::to_owned))
        .or_else(|| {
            v.as_object()?
                .values()
                .find_map(|x| x.as_str().map(str::to_owned))
        })
        .unwrap_or_default()
}

/// Lines `range` of `total` that a tool card shows, and how many it leaves out. Output that
/// overshoots `limit` by a line or two is shown whole: a "Show all 11 lines" saves nothing.
pub fn output_window(total: usize, limit: usize, tail: bool) -> (std::ops::Range<usize>, usize) {
    if total <= limit + PREVIEW_SLACK {
        return (0..total, 0);
    }
    let hidden = total - limit;
    if tail {
        (hidden..total, hidden)
    } else {
        (0..limit, hidden)
    }
}

pub fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max {
        line.to_owned()
    } else {
        let cut: String = line.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}\u{2026}")
    }
}

pub fn duration(ms: Option<u64>) -> String {
    match ms {
        Some(ms) if ms >= 3_600_000 => {
            format!("{}h{:02}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
        }
        Some(ms) if ms >= 60_000 => format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000),
        Some(ms) if ms >= 1000 => format!("{:.1}s", ms as f32 / 1000.),
        Some(ms) => format!("{ms}ms"),
        None => String::new(),
    }
}

/// Time a running turn has taken, or None when the start can't be a live turn's:
/// mock and replayed logs carry relative or long-past timestamps.
pub fn turn_elapsed(started_ms: Option<u64>, now_ms: u64) -> Option<u64> {
    const MAX_TURN_MS: u64 = 24 * 3_600_000;
    const SKEW_MS: u64 = 5_000;
    let start = started_ms.filter(|s| *s > 1_600_000_000_000)?;
    if start > now_ms + SKEW_MS {
        return None;
    }
    let elapsed = now_ms.saturating_sub(start);
    (elapsed <= MAX_TURN_MS).then_some(elapsed)
}

fn clock(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

pub fn tokens(n: u64) -> String {
    if n > 999_000 {
        let m = format!("{:.1}", n as f32 / 1e6);
        format!("{}M", m.strip_suffix(".0").unwrap_or(&m))
    } else if n >= 1000 {
        format!("{}k", n.div_ceil(1000))
    } else {
        n.to_string()
    }
}

/// Composer pill text. A bare count would read like a limit, so it always says what it is.
pub fn context_label(used: u64, window: Option<u64>) -> String {
    match window {
        Some(window) if window > 0 => format!("{} / {}", tokens(used), tokens(window)),
        _ => format!("{} used", tokens(used)),
    }
}

fn path_parts(path: &str) -> (String, String) {
    let norm = path.replace('\\', "/");
    match norm.rsplit_once('/') {
        Some((dir, file)) => {
            let tail: Vec<&str> = dir.rsplit('/').take(2).collect();
            let dir = tail.into_iter().rev().collect::<Vec<_>>().join("/");
            (file.to_owned(), dir)
        }
        None => (norm, String::new()),
    }
}

pub fn bytes_label(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / f64::from(1u32 << 20))
    } else if n >= 1024 {
        format!("{} KB", n.div_ceil(1024))
    } else {
        format!("{n} B")
    }
}

fn icon(glyph: &'static str, size: f32, level: f32) -> Div {
    crate::icons::glyph(glyph, size).text_color(ink(level))
}

fn hit(id: String) -> Stateful<Div> {
    div().id(SharedString::from(id))
}

/// A hollow ring: announced, not executing yet.
fn pending_mark() -> Div {
    div()
        .size(px(7.))
        .rounded_full()
        .border_1()
        .border_color(tone(0.45))
        .flex_shrink_0()
}

/// Status mark of a tool: a breathing dot while it runs, a check or a cross after.
fn status_mark(done: bool, error: bool, pulse: f32) -> Div {
    if !done {
        return div()
            .size(px(7.))
            .rounded_full()
            .bg(tone(0.35 + 0.6 * pulse))
            .flex_shrink_0();
    }
    if error {
        icon("\u{E711}", 10., W1).text_color(fail(0.9))
    } else {
        icon("\u{E73E}", 10., W4)
    }
}

impl Desk {
    fn turn_state(&self, ti: usize, turn: &Turn) -> TurnState {
        let working = self
            .selected_tab()
            .is_some_and(|t| t.status == TabStatus::Working);
        if ti + 1 == self.turns.len() && working && turn.state == TurnState::Done {
            TurnState::Running
        } else {
            turn.state
        }
    }

    fn is_open(&self, key: Key, default_open: bool) -> bool {
        default_open != self.expanded.contains(&key)
    }

    fn toggler(
        &self,
        key: Key,
        cx: &mut Context<Self>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static {
        cx.listener(move |desk, _: &ClickEvent, _, cx| {
            if !desk.expanded.remove(&key) {
                desk.expanded.insert(key);
            }
            desk.on_feed_layout_changed(cx);
        })
    }

    /// Projects the selected tab's turns into bounded-height virtualized `FeedRow`s.
    pub(crate) fn build_feed_rows(&self) -> Vec<FeedRow> {
        let mut out = Vec::new();
        for (ti, turn) in self.turns.iter().enumerate() {
            let state = self.turn_state(ti, turn);
            let prompt_open = self.is_open((ti, PROMPT, 0), false);
            let prompt_ver = {
                let mut h = DefaultHasher::new();
                (state as u8).hash(&mut h);
                turn.ended_ms.hash(&mut h);
                turn.model.hash(&mut h);
                turn.usage.map(|u| u.prompt_tokens).hash(&mut h);
                fast_str_sig(&turn.user_text).hash(&mut h);
                turn.attachments.hash(&mut h);
                turn.images.len().hash(&mut h);
                turn.files.len().hash(&mut h);
                prompt_open.hash(&mut h);
                h.finish()
            };
            let is_notice = is_system_notice(turn.user_text.trim());
            out.push(FeedRow {
                turn: ti,
                step: PROMPT,
                kind: FeedRowKind::Prompt,
                top_pad: if out.is_empty() {
                    16
                } else if is_notice {
                    12
                } else {
                    34
                },
                version: prompt_ver,
            });

            for (si, step) in turn.steps.iter().enumerate() {
                let items = &step.items;
                let mut i = 0usize;
                let mut first_in_step = true;
                while i < items.len() {
                    let top_pad: u16 = if first_in_step { 14 } else { 8 };
                    first_in_step = false;

                    // Consecutive tool runs of >= 3 project into a group header row plus
                    // individually virtualized child tool rows when open.
                    let run_len = items[i..]
                        .iter()
                        .take_while(|it| matches!(it, Item::Tool(_)))
                        .count();
                    if run_len >= 3 {
                        self.push_tool_group_rows(ti, si, i, items, run_len, top_pad, &mut out);
                        i += run_len;
                        continue;
                    }

                    self.push_item_rows(ti, si, i, &items[i], top_pad, &mut out);
                    i += 1;
                }
            }

            if state == TurnState::Running || turn.error.is_some() {
                let mut h = DefaultHasher::new();
                (state as u8).hash(&mut h);
                turn.error.as_deref().map(fast_str_sig).hash(&mut h);
                out.push(FeedRow {
                    turn: ti,
                    step: PROMPT,
                    kind: FeedRowKind::TurnTail,
                    top_pad: 8,
                    version: h.finish(),
                });
            }
        }

        if let Some(tab) = self.selected_tab() {
            let dq = daemon_queued(tab);
            let lq_count = self.queue.for_tab(&tab.id).count();
            if !dq.is_empty() || lq_count > 0 {
                let mut h = DefaultHasher::new();
                dq.len().hash(&mut h);
                for q in &dq {
                    q.id.hash(&mut h);
                    fast_str_sig(&q.text).hash(&mut h);
                }
                lq_count.hash(&mut h);
                for q in self.queue.for_tab(&tab.id) {
                    q.id.hash(&mut h);
                    fast_str_sig(&q.text).hash(&mut h);
                    std::mem::discriminant(&q.state).hash(&mut h);
                }
                out.push(FeedRow {
                    turn: self.turns.len().saturating_sub(1),
                    step: PROMPT,
                    kind: FeedRowKind::Queued,
                    top_pad: 14,
                    version: h.finish(),
                });
            }
        }

        out
    }

    #[allow(clippy::too_many_arguments)]
    fn push_tool_group_rows(
        &self,
        ti: usize,
        si: usize,
        first_item: usize,
        items: &[Item],
        count: usize,
        top_pad: u16,
        out: &mut Vec<FeedRow>,
    ) {
        let mut running = 0usize;
        let mut failed = 0usize;
        let mut total_dur = 0u64;
        for item in &items[first_item..first_item + count] {
            if let Item::Tool(t) = item {
                if !t.done {
                    running += 1;
                }
                if t.state() == ToolStatus::Error {
                    failed += 1;
                }
                if let Some(d) = t.duration_ms {
                    total_dur = total_dur.saturating_add(d);
                }
            }
        }
        let key = (ti, si, GROUP_BASE + first_item);
        let open = self.is_open(
            key,
            self.fold.unwrap_or(
                self.prefs.tool_cards != ToolCards::Collapsed || running > 0 || failed > 0,
            ),
        );
        let mut h = DefaultHasher::new();
        count.hash(&mut h);
        open.hash(&mut h);
        running.hash(&mut h);
        failed.hash(&mut h);
        total_dur.hash(&mut h);
        out.push(FeedRow {
            turn: ti,
            step: si,
            kind: FeedRowKind::ToolGroupHeader {
                first_item,
                count,
                open,
            },
            top_pad,
            version: h.finish(),
        });
        if open {
            for offset in 0..count {
                let ii = first_item + offset;
                if let Item::Tool(tool) = &items[ii] {
                    self.push_tool_rows(
                        ti,
                        si,
                        ii,
                        tool,
                        true,
                        offset == 0,
                        offset + 1 == count,
                        0,
                        out,
                    );
                }
            }
        }
    }

    fn push_item_rows(
        &self,
        ti: usize,
        si: usize,
        ii: usize,
        item: &Item,
        top_pad: u16,
        out: &mut Vec<FeedRow>,
    ) {
        match item {
            Item::Tool(tool) => {
                self.push_tool_rows(ti, si, ii, tool, false, false, false, top_pad, out);
            }
            Item::Message { text, live } => {
                let blocks = markdown::parse_cached(text);
                let chunks = markdown::block_chunks(&blocks);
                let sig = {
                    let mut h = DefaultHasher::new();
                    fast_str_sig(text).hash(&mut h);
                    live.hash(&mut h);
                    blocks.len().hash(&mut h);
                    h.finish()
                };
                if chunks.is_empty() {
                    out.push(FeedRow {
                        turn: ti,
                        step: si,
                        kind: FeedRowKind::MessageChunk {
                            item: ii,
                            block_start: 0,
                            block_end: 0,
                            is_first: true,
                            is_last: true,
                        },
                        top_pad,
                        version: sig,
                    });
                } else {
                    let n = chunks.len();
                    for (ci, range) in chunks.into_iter().enumerate() {
                        out.push(FeedRow {
                            turn: ti,
                            step: si,
                            kind: FeedRowKind::MessageChunk {
                                item: ii,
                                block_start: range.start,
                                block_end: range.end,
                                is_first: ci == 0,
                                is_last: ci + 1 == n,
                            },
                            top_pad: if ci == 0 { top_pad } else { 10 },
                            version: sig,
                        });
                    }
                }
            }
            Item::Thinking {
                text,
                live,
                duration_ms,
            } => {
                let trimmed = text.trim();
                let has_text = !trimmed.is_empty();
                let open = has_text
                    && self.is_open((ti, si, ii), self.fold.unwrap_or(self.prefs.full_reasoning));
                let mut h = DefaultHasher::new();
                fast_str_sig(text).hash(&mut h);
                live.hash(&mut h);
                duration_ms.hash(&mut h);
                open.hash(&mut h);
                let ver = h.finish();
                let chunks = if open {
                    thinking_body_chunks(trimmed)
                } else {
                    Vec::new()
                };
                if chunks.is_empty() {
                    out.push(FeedRow {
                        turn: ti,
                        step: si,
                        kind: FeedRowKind::ThinkingSingle { item: ii },
                        top_pad,
                        version: ver,
                    });
                } else {
                    out.push(FeedRow {
                        turn: ti,
                        step: si,
                        kind: FeedRowKind::ThinkingHeader { item: ii },
                        top_pad,
                        version: ver,
                    });
                    for (chunk_ix, (byte_start, byte_end)) in chunks.into_iter().enumerate() {
                        out.push(FeedRow {
                            turn: ti,
                            step: si,
                            kind: FeedRowKind::ThinkingChunk {
                                item: ii,
                                chunk_ix,
                                byte_start,
                                byte_end,
                            },
                            top_pad: 0,
                            version: ver,
                        });
                    }
                }
            }
            Item::Diff {
                path,
                diff: body,
                state,
                added,
                removed,
                artifact,
                ..
            } => {
                let key = (ti, si, ii);
                let open = self.is_open(key, false);
                let full = artifact
                    .as_ref()
                    .and_then(|a| self.artifact_body(a))
                    .filter(|_| open);
                let art_state = artifact
                    .as_ref()
                    .and_then(|a| {
                        let tab = self.selected.as_deref()?;
                        self.store.artifacts.get(tab, &a.id)
                    })
                    .map(std::mem::discriminant);
                let mut h = DefaultHasher::new();
                fast_str_sig(path).hash(&mut h);
                fast_str_sig(body).hash(&mut h);
                (*state as u8).hash(&mut h);
                added.hash(&mut h);
                removed.hash(&mut h);
                open.hash(&mut h);
                full.as_ref().map(|b| b.bytes).hash(&mut h);
                art_state.hash(&mut h);
                let ver = h.finish();

                if !open {
                    out.push(FeedRow {
                        turn: ti,
                        step: si,
                        kind: FeedRowKind::DiffCard { item: ii },
                        top_pad,
                        version: ver,
                    });
                    return;
                }
                let src = full.as_ref().map_or(body.as_str(), |b| b.text.as_str());
                let parsed = diff::parse_cached(src);
                let limit = if full.is_some() {
                    DIFF_ARTIFACT_LINES
                } else {
                    DIFF_FULL_LINES
                };
                let shown = parsed.0.len().min(limit);
                if shown <= DIFF_CHUNK_LINES {
                    out.push(FeedRow {
                        turn: ti,
                        step: si,
                        kind: FeedRowKind::DiffCard { item: ii },
                        top_pad,
                        version: ver,
                    });
                } else {
                    out.push(FeedRow {
                        turn: ti,
                        step: si,
                        kind: FeedRowKind::DiffHeader { item: ii },
                        top_pad,
                        version: ver,
                    });
                    let mut start = 0usize;
                    while start < shown {
                        let end = (start + DIFF_CHUNK_LINES).min(shown);
                        out.push(FeedRow {
                            turn: ti,
                            step: si,
                            kind: FeedRowKind::DiffChunk {
                                item: ii,
                                line_start: start,
                                line_end: end,
                                is_first: start == 0,
                                is_last: end == shown,
                            },
                            top_pad: 0,
                            version: ver,
                        });
                        start = end;
                    }
                    out.push(FeedRow {
                        turn: ti,
                        step: si,
                        kind: FeedRowKind::DiffFooter { item: ii },
                        top_pad: 0,
                        version: ver,
                    });
                }
            }
            other => {
                let mut h = DefaultHasher::new();
                std::mem::discriminant(other).hash(&mut h);
                match other {
                    Item::Approval { resolution, .. } => resolution.hash(&mut h),
                    Item::Ask { id, resolution, .. } => {
                        id.hash(&mut h);
                        resolution.hash(&mut h);
                    }
                    Item::Todos(phases) => {
                        phases.len().hash(&mut h);
                        for p in phases {
                            p.tasks.len().hash(&mut h);
                            for t in &p.tasks {
                                (t.status as u8).hash(&mut h);
                            }
                        }
                    }
                    Item::Subagent {
                        status, summary, ..
                    } => {
                        (*status as u8).hash(&mut h);
                        summary.as_deref().map(fast_str_sig).hash(&mut h);
                    }
                    Item::Diagnostic { message, .. } => fast_str_sig(message).hash(&mut h),
                    Item::Note(text) => {
                        fast_str_sig(text).hash(&mut h);
                        self.is_open((ti, si, ii), false).hash(&mut h);
                    }
                    _ => {}
                }
                out.push(FeedRow {
                    turn: ti,
                    step: si,
                    kind: FeedRowKind::Item { item: ii },
                    top_pad,
                    version: h.finish(),
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_tool_rows(
        &self,
        ti: usize,
        si: usize,
        ii: usize,
        tool: &ToolCall,
        nested: bool,
        is_first_in_group: bool,
        is_last_in_group: bool,
        top_pad: u16,
        out: &mut Vec<FeedRow>,
    ) {
        let key = (ti, si, ii);
        let meta = self.tool_meta.get(key, tool);
        let state = tool.state();
        let failed = state == ToolStatus::Error;
        let has_output = meta.has_nonempty_output || meta.long_command || tool.artifact.is_some();
        let worth_opening = failed
            || state == ToolStatus::Running
            || meta.long_command
            || tool.artifact.is_some()
            || meta.multi_line_output;
        let open = has_output
            && self.is_open(
                key,
                self.tool_default_open(state) && (worth_opening || self.fold == Some(true)),
            );
        let show_all = open && self.full_output.contains(&key);
        let full = tool
            .artifact
            .as_ref()
            .filter(|_| show_all)
            .and_then(|a| self.artifact_body(a));
        let art_state = tool
            .artifact
            .as_ref()
            .and_then(|a| {
                let tab = self.selected.as_deref()?;
                self.store.artifacts.get(tab, &a.id)
            })
            .map(std::mem::discriminant);

        let mut h = DefaultHasher::new();
        (state as u8).hash(&mut h);
        tool.duration_ms.hash(&mut h);
        tool.exit_code.hash(&mut h);
        meta.args_sig.hash(&mut h);
        meta.out_sig.hash(&mut h);
        meta.title_sig.hash(&mut h);
        open.hash(&mut h);
        show_all.hash(&mut h);
        nested.hash(&mut h);
        is_first_in_group.hash(&mut h);
        is_last_in_group.hash(&mut h);
        full.as_ref().map(|b| b.bytes).hash(&mut h);
        art_state.hash(&mut h);
        let ver = h.finish();

        if !show_all {
            // Closed or compact-preview tool card: bounded to 6 command preview lines +
            // 10 output preview lines in one sleek row.
            out.push(FeedRow {
                turn: ti,
                step: si,
                kind: FeedRowKind::ToolCard {
                    item: ii,
                    nested,
                    is_first_in_group,
                    is_last_in_group,
                },
                top_pad,
                version: ver,
            });
            return;
        }

        // `show_all == true`: chunk large commands / large outputs into virtualized rows of
        // `TOOL_CHUNK_LINES` lines so expanding a 400–1200 line tool output stays at 180 FPS.
        let out_total = match &full {
            Some(body) => self.tool_meta.artifact_line_ranges(body).len(),
            None => meta.output_line_ranges.len(),
        };
        let limit = if full.is_some() {
            ARTIFACT_VIEW_LINES
        } else {
            TOOL_OUTPUT_LINES
        };
        let (out_range, hidden_lines) = output_window(out_total, limit, true);
        let cmd_total = if meta.long_command {
            meta.command_line_ranges.len()
        } else {
            0
        };
        let needs_chunking = cmd_total > TOOL_CHUNK_LINES || out_range.len() > TOOL_CHUNK_LINES;
        if !needs_chunking {
            out.push(FeedRow {
                turn: ti,
                step: si,
                kind: FeedRowKind::ToolCard {
                    item: ii,
                    nested,
                    is_first_in_group,
                    is_last_in_group,
                },
                top_pad,
                version: ver,
            });
            return;
        }

        out.push(FeedRow {
            turn: ti,
            step: si,
            kind: FeedRowKind::ToolHeader {
                item: ii,
                nested,
                is_first_in_group,
            },
            top_pad,
            version: ver,
        });
        if cmd_total > 0 {
            let mut start = 0usize;
            while start < cmd_total {
                let end = (start + TOOL_CHUNK_LINES).min(cmd_total);
                out.push(FeedRow {
                    turn: ti,
                    step: si,
                    kind: FeedRowKind::ToolCommandChunk {
                        item: ii,
                        nested,
                        line_start: start,
                        line_end: end,
                        is_first: start == 0,
                        is_last: end == cmd_total,
                    },
                    top_pad: 0,
                    version: ver,
                });
                start = end;
            }
        }
        if tool.artifact.is_some() {
            out.push(FeedRow {
                turn: ti,
                step: si,
                kind: FeedRowKind::ToolArtifactBar { item: ii, nested },
                top_pad: 0,
                version: ver,
            });
        }
        if !out_range.is_empty() {
            let mut start = out_range.start;
            while start < out_range.end {
                let end = (start + TOOL_CHUNK_LINES).min(out_range.end);
                out.push(FeedRow {
                    turn: ti,
                    step: si,
                    kind: FeedRowKind::ToolOutputChunk {
                        item: ii,
                        nested,
                        line_start: start,
                        line_end: end,
                        hidden_earlier: if start == out_range.start {
                            hidden_lines
                        } else {
                            0
                        },
                        hidden_more: 0,
                        is_first: start == out_range.start,
                        is_last: end == out_range.end,
                    },
                    top_pad: 0,
                    version: ver,
                });
                start = end;
            }
        }
        out.push(FeedRow {
            turn: ti,
            step: si,
            kind: FeedRowKind::ToolFooter {
                item: ii,
                nested,
                is_last_in_group,
            },
            top_pad: 0,
            version: ver,
        });
    }

    pub(crate) fn render_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        let flash = self.jump_flash_alpha(ix);
        let column = div().w_full().px(px(28.)).pt(px(f32::from(row.top_pad)));
        let inner = div()
            .w_full()
            .max_w(px(STAGE_MAX_WIDTH))
            .mx_auto()
            .relative()
            .when(flash > 0.005, |d| {
                // Zero-layout-shift highlight overlay that fades out smoothly at 180Hz.
                d.child(
                    div()
                        .absolute()
                        .top(px(-6.))
                        .bottom(px(-6.))
                        .left(px(-14.))
                        .right(px(-14.))
                        .rounded(px(12.))
                        .bg(accent(0.11 * flash))
                        .border_l_2()
                        .border_color(accent(0.75 * flash)),
                )
            });

        if matches!(row.kind, FeedRowKind::Queued) {
            return match self.queued_blocks(cx) {
                Some(queued) => column.child(inner.child(queued)).into_any_element(),
                None => div().into_any_element(),
            };
        }

        let turns = self.turns.clone();
        let Some(turn) = turns.get(row.turn) else {
            return div().into_any_element();
        };
        let state = self.turn_state(row.turn, turn);

        let content: AnyElement = match row.kind {
            FeedRowKind::Prompt => self
                .prompt_block(row.turn, turn, state, cx)
                .into_any_element(),
            FeedRowKind::TurnTail => {
                let mut col = div().flex().flex_col().gap(px(8.));
                if state == TurnState::Running {
                    col = col.child(self.working_row(turn));
                }
                if let Some(err) = &turn.error {
                    col = col.child(diagnostic(err, true));
                }
                col.into_any_element()
            }
            FeedRowKind::Queued => unreachable!(),
            kind => {
                let Some(step) = turn.steps.get(row.step) else {
                    return div().into_any_element();
                };
                self.render_step_row(row.turn, row.step, &step.items, kind, window, cx)
            }
        };

        column.child(inner.child(content)).into_any_element()
    }

    fn render_step_row(
        &self,
        ti: usize,
        si: usize,
        items: &[Item],
        kind: FeedRowKind,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match kind {
            FeedRowKind::MessageChunk {
                item: ii,
                block_start,
                block_end,
                is_first,
                is_last,
            } => {
                let Some(Item::Message { text, .. }) = items.get(ii) else {
                    return div().into_any_element();
                };
                let blocks = markdown::parse_cached(text);
                let has_text = !text.trim().is_empty();
                let view = cx.entity().downgrade();
                div()
                    .when(is_first, |d| d.pt(px(2.)))
                    .when(is_last, |d| d.pb(px(2.)))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(markdown::render_block_range(
                        &format!("md-{ti}-{si}-{ii}"),
                        &blocks,
                        block_start..block_end,
                        &self.sel_scope(),
                        SegKey::item(ti, si, ii),
                    ))
                    .when(is_last && has_text, |d| {
                        d.child(div().flex().ml(px(-8.)).child(copy_button_lazy(
                            format!("copy-md-{ti}-{si}-{ii}"),
                            move |_, cx| {
                                view.read_with(cx, |desk, _| {
                                    let Item::Message { text, .. } =
                                        desk.turns.get(ti)?.steps.get(si)?.items.get(ii)?
                                    else {
                                        return None;
                                    };
                                    Some(text.trim().to_owned())
                                })
                                .ok()
                                .flatten()
                            },
                        )))
                    })
                    .into_any_element()
            }
            FeedRowKind::ThinkingSingle { item: ii } => {
                let Some(Item::Thinking {
                    text,
                    live,
                    duration_ms,
                }) = items.get(ii)
                else {
                    return div().into_any_element();
                };
                self.thinking((ti, si, ii), text, *live, *duration_ms, cx)
            }
            FeedRowKind::ThinkingHeader { item: ii } => {
                let Some(Item::Thinking {
                    text,
                    live,
                    duration_ms,
                }) = items.get(ii)
                else {
                    return div().into_any_element();
                };
                self.thinking_header((ti, si, ii), text, *live, *duration_ms, true, cx)
                    .into_any_element()
            }
            FeedRowKind::ThinkingChunk {
                item: ii,
                chunk_ix,
                byte_start,
                byte_end,
            } => {
                let Some(Item::Thinking { text, .. }) = items.get(ii) else {
                    return div().into_any_element();
                };
                let trimmed = text.trim();
                let slice = trimmed
                    .get(byte_start..byte_end)
                    .unwrap_or_default()
                    .to_owned();
                div()
                    .ml(px(6.))
                    .pl(px(14.))
                    .when(chunk_ix == 0, |d| d.pt(px(4.)))
                    .pb(px(2.))
                    .border_l_2()
                    .border_color(tone(0.07))
                    .text_size(crate::theme::spx(13.))
                    .line_height(crate::theme::spx(21.))
                    .text_color(ink(W4))
                    .child(
                        self.sel_scope()
                            .text(SegKey::item(ti, si, ii).at(chunk_ix, 0), slice),
                    )
                    .into_any_element()
            }
            FeedRowKind::ToolGroupHeader {
                first_item,
                count,
                open,
            } => {
                let end = (first_item + count).min(items.len());
                let run: Vec<(usize, &ToolCall)> = items[first_item..end]
                    .iter()
                    .enumerate()
                    .filter_map(|(k, it)| match it {
                        Item::Tool(t) => Some((first_item + k, t)),
                        _ => None,
                    })
                    .collect();
                if run.is_empty() {
                    return div().into_any_element();
                }
                self.tool_group_header(ti, si, &run, open, cx)
            }
            FeedRowKind::ToolCard {
                item: ii,
                nested,
                is_first_in_group,
                is_last_in_group,
            } => {
                let Some(Item::Tool(tool)) = items.get(ii) else {
                    return div().into_any_element();
                };
                let card = self.tool_row((ti, si, ii), tool, nested, cx);
                if nested {
                    wrap_group_slice(card, is_first_in_group, is_last_in_group).into_any_element()
                } else {
                    card.into_any_element()
                }
            }
            FeedRowKind::ToolHeader {
                item: ii,
                nested,
                is_first_in_group,
            } => {
                let Some(Item::Tool(tool)) = items.get(ii) else {
                    return div().into_any_element();
                };
                let el = self.tool_header_slice((ti, si, ii), tool, nested, cx);
                if nested {
                    wrap_group_slice(el, is_first_in_group, false).into_any_element()
                } else {
                    el.into_any_element()
                }
            }
            FeedRowKind::ToolArtifactBar { item: ii, nested } => {
                let Some(Item::Tool(tool)) = items.get(ii) else {
                    return div().into_any_element();
                };
                let key = (ti, si, ii);
                let Some(artifact) = &tool.artifact else {
                    return div().into_any_element();
                };
                let bar = div()
                    .px(px(14.))
                    .py(px(3.))
                    .child(self.artifact_bar(key, artifact, "output", cx));
                wrap_tool_chunk(bar, nested)
            }
            FeedRowKind::ToolCommandChunk {
                item: ii,
                nested,
                line_start,
                line_end,
                is_first,
                is_last,
            } => {
                let Some(Item::Tool(tool)) = items.get(ii) else {
                    return div().into_any_element();
                };
                let key = (ti, si, ii);
                let meta = self.tool_meta.get(key, tool);
                let kind = ToolKind::of_tool(tool);
                let prompt = if kind == ToolKind::Shell {
                    "$"
                } else {
                    "\u{203A}"
                };
                let chunk_text = join_line_ranges(
                    &meta.command,
                    &meta.command_line_ranges,
                    line_start..line_end,
                    TOOL_COMMAND_LINE_MAX_CHARS,
                );
                let text = if is_first {
                    format!("{prompt} {chunk_text}")
                } else {
                    chunk_text
                };
                let body = div()
                    .px(px(14.))
                    .when(is_first, |d| d.pt(px(2.)))
                    .when(is_last, |d| d.pb(px(6.)))
                    .child(
                        mono(11.5, W2)
                            .line_height(crate::theme::spx(18.))
                            .child(text),
                    );
                wrap_tool_chunk(body, nested)
            }
            FeedRowKind::ToolOutputChunk {
                item: ii,
                nested,
                line_start,
                line_end,
                hidden_earlier,
                hidden_more,
                is_first,
                is_last,
            } => {
                let Some(Item::Tool(tool)) = items.get(ii) else {
                    return div().into_any_element();
                };
                let key = (ti, si, ii);
                let failed = tool.state() == ToolStatus::Error;
                let full = tool.artifact.as_ref().and_then(|a| self.artifact_body(a));
                let chunk_text = match &full {
                    Some(body) => {
                        let ranges = self.tool_meta.artifact_line_ranges(body);
                        join_line_ranges(
                            body.text.trim_end(),
                            &ranges,
                            line_start..line_end,
                            TOOL_OUTPUT_LINE_MAX_CHARS,
                        )
                    }
                    None => {
                        let meta = self.tool_meta.get(key, tool);
                        join_line_ranges(
                            tool.output.trim_end(),
                            &meta.output_line_ranges,
                            line_start..line_end,
                            TOOL_OUTPUT_LINE_MAX_CHARS,
                        )
                    }
                };
                let box_el = div()
                    .mx(px(14.))
                    .px(px(12.))
                    .when(is_first, |d| d.pt(px(8.)).rounded_t(px(8.)))
                    .when(is_last, |d| d.pb(px(8.)).rounded_b(px(8.)))
                    .bg(code_bg())
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .when(hidden_earlier > 0, |d| {
                        d.child(
                            mono(10.5, W5)
                                .pb(px(4.))
                                .child(format!("{hidden_earlier} earlier lines")),
                        )
                    })
                    .child(
                        mono(11.5, if failed { W2 } else { W3 })
                            .whitespace_nowrap()
                            .child(chunk_text),
                    )
                    .when(hidden_more > 0, |d| {
                        d.child(
                            mono(10.5, W5)
                                .pt(px(4.))
                                .child(format!("{hidden_more} more lines")),
                        )
                    });
                wrap_tool_chunk(box_el, nested)
            }
            FeedRowKind::ToolFooter {
                item: ii,
                nested,
                is_last_in_group,
            } => {
                let Some(Item::Tool(tool)) = items.get(ii) else {
                    return div().into_any_element();
                };
                let key = (ti, si, ii);
                let footer = div()
                    .px(px(14.))
                    .pt(px(6.))
                    .pb(px(10.))
                    .bg(tone(0.025))
                    .when(!nested, |d| {
                        d.border_l_1()
                            .border_r_1()
                            .border_b_1()
                            .border_color(tone(0.08))
                            .rounded_b(px(9.))
                    })
                    .child(self.tool_action_bar(key, tool, Some("Show less".to_owned()), true, cx));
                if nested {
                    wrap_group_slice(footer, false, is_last_in_group).into_any_element()
                } else {
                    footer.into_any_element()
                }
            }
            FeedRowKind::DiffCard { item: ii } => {
                let Some(Item::Diff {
                    path,
                    diff: body,
                    state,
                    added,
                    removed,
                    artifact,
                    ..
                }) = items.get(ii)
                else {
                    return div().into_any_element();
                };
                self.diff_card(
                    (ti, si, ii),
                    path,
                    body,
                    *state,
                    (*added, *removed),
                    artifact.as_ref(),
                    cx,
                )
            }
            FeedRowKind::DiffHeader { item: ii } => {
                let Some(Item::Diff {
                    path,
                    state,
                    added,
                    removed,
                    ..
                }) = items.get(ii)
                else {
                    return div().into_any_element();
                };
                div()
                    .flex()
                    .flex_col()
                    .rounded_t(px(10.))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(tone(0.07))
                    .bg(tone(0.02))
                    .overflow_hidden()
                    .child(self.diff_header_bar((ti, si, ii), path, *state, (*added, *removed)))
                    .into_any_element()
            }
            FeedRowKind::DiffChunk {
                item: ii,
                line_start,
                line_end,
                is_first,
                is_last,
            } => {
                let Some(Item::Diff {
                    diff: body,
                    artifact,
                    ..
                }) = items.get(ii)
                else {
                    return div().into_any_element();
                };
                let full = artifact.as_ref().and_then(|a| self.artifact_body(a));
                let parsed = diff::parse_cached(full.as_ref().map_or(body, |b| b.text.as_str()));
                let lines = &parsed.0;
                let end = line_end.min(lines.len());
                let start = line_start.min(end);
                div()
                    .border_l_1()
                    .border_r_1()
                    .border_color(tone(0.07))
                    .bg(tone(0.02))
                    .when(is_first, |d| d.pt(px(6.)))
                    .when(is_last, |d| d.pb(px(6.)))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .children(lines[start..end].iter().map(render_diff_line))
                    .into_any_element()
            }
            FeedRowKind::DiffFooter { item: ii } => {
                let Some(Item::Diff { artifact, .. }) = items.get(ii) else {
                    return div().into_any_element();
                };
                let key = (ti, si, ii);
                let artifact_bar = artifact
                    .as_ref()
                    .map(|a| self.artifact_bar(key, a, "diff", cx));
                div()
                    .flex()
                    .flex_col()
                    .rounded_b(px(10.))
                    .border_b_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(tone(0.07))
                    .bg(tone(0.02))
                    .overflow_hidden()
                    .when_some(artifact_bar, |d, bar| {
                        d.child(div().px(px(14.)).pb(px(6.)).child(bar))
                    })
                    .child(self.diff_toggle_footer(key, "Collapse".to_owned(), cx))
                    .into_any_element()
            }
            FeedRowKind::Item { item: ii } => {
                let Some(item) = items.get(ii) else {
                    return div().into_any_element();
                };
                self.item(ti, si, ii, item, window, cx)
            }
            FeedRowKind::Prompt | FeedRowKind::TurnTail | FeedRowKind::Queued => unreachable!(),
        }
    }

    fn prompt_block(
        &self,
        ti: usize,
        turn: &Turn,
        state: TurnState,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut meta = Vec::new();
        match state {
            TurnState::Running => meta.push("running".to_owned()),
            TurnState::Error => meta.push("failed".to_owned()),
            TurnState::Done => {
                if let (Some(a), Some(b)) = (turn.started_ms, turn.ended_ms)
                    && b > a
                {
                    meta.push(duration(Some(b - a)));
                }
            }
        }
        if let Some(model) = &turn.model {
            meta.push(model.clone());
        }
        if let Some(u) = turn.usage
            && u.prompt_tokens > 0
        {
            meta.push(format!("{} ctx", tokens(u.prompt_tokens)));
        }
        let when = turn.started_ms.map(clock).unwrap_or_default();
        let key = (ti, PROMPT, 0);
        let text = turn.user_text.trim();

        let bubble_images = self.bubble_images(&turn.images, cx);
        let bubble_files = self.bubble_files(&turn.files);
        if text.is_empty() && (bubble_images.is_some() || bubble_files.is_some()) {
            return div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(2.))
                        .child(
                            div()
                                .text_size(crate::theme::spx(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ink(W2))
                                .child("You"),
                        )
                        .child(mono(10.5, W5).child(when)),
                )
                .children(bubble_images)
                .children(bubble_files);
        }
        if text.is_empty() {
            return div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(div().flex_1().h(px(1.)).bg(tone(0.06)))
                .child(mono(10.5, W5).child(if turn.attachments > 0 {
                    format!("{} attachment(s) \u{00B7} {when}", turn.attachments)
                } else {
                    format!("continued \u{00B7} {when}")
                }))
                .child(div().flex_1().h(px(1.)).bg(tone(0.06)));
        }

        if let Some(notice) = parse_system_notice(text) {
            let open = self.is_open(key, false);
            return self.system_notice_strip(ti, key, &notice, &when, open, cx);
        }

        let long =
            text.len() > COLLAPSED_PROMPT_CHARS || text.lines().count() > COLLAPSED_PROMPT_LINES;
        let open = self.is_open(key, false);
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(2.))
                    .child(
                        div()
                            .text_size(crate::theme::spx(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ink(W2))
                            .child("You"),
                    )
                    .child(mono(10.5, W5).child(when))
                    .when(turn.attachments > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(icon("\u{E723}", 10., W4))
                                .child(mono(10.5, W4).child(turn.attachments.to_string())),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        mono(10.5, if state == TurnState::Running { W2 } else { W5 })
                            .child(meta.join("  \u{00B7}  ")),
                    ),
            )
            .child(
                div()
                    .px(px(16.))
                    .py(px(12.))
                    .rounded(px(14.))
                    .bg(tone(0.05))
                    .border_1()
                    .border_color(tone(0.07))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(crate::theme::spx(14.5))
                            .line_height(crate::theme::spx(23.))
                            .text_color(ink(W1))
                            // gpui's line_clamp only budgets soft wraps, so a long multi-paragraph
                            // prompt kept every paragraph and stopped wrapping the late ones.
                            .when(long && !open, |d| {
                                d.max_h(crate::theme::spx(23. * COLLAPSED_PROMPT_LINES as f32))
                                    .overflow_hidden()
                            })
                            .child(
                                self.sel_scope()
                                    .text(SegKey::prompt(ti), prompt_shown(text, long && !open)),
                            ),
                    )
                    .children(bubble_images)
                    .children(bubble_files)
                    .when(long, |d| {
                        d.child(
                            hit(format!("prompt-more-{ti}"))
                                .text_size(crate::theme::spx(11.5))
                                .text_color(ink(W4))
                                .cursor_pointer()
                                .hover(|d| d.text_color(ink(W1)))
                                .on_click(self.toggler(key, cx))
                                .child(if open { "Show less" } else { "Show more" }),
                        )
                    }),
            )
    }

    /// Prompts waiting for the selected tab, under its last turn.
    fn queued_blocks(&self, cx: &mut Context<Self>) -> Option<Div> {
        let tab = self.selected_tab()?.clone();
        let items: Vec<QueuedPrompt> = daemon_queued(&tab)
            .into_iter()
            .chain(self.queue.for_tab(&tab.id).cloned())
            .collect();
        if items.is_empty() {
            return None;
        }
        let can_steer = self.can_steer(&tab);
        let mut col = div().flex().flex_col().gap(px(8.));
        for (i, p) in items.into_iter().enumerate() {
            col = col.child(self.queued_block(p, can_steer && i == 0, cx));
        }
        Some(col)
    }

    fn queued_block(&self, p: QueuedPrompt, can_steer: bool, cx: &mut Context<Self>) -> Div {
        let pulse = self.pulse();
        let (word, note, level) = match &p.state {
            QueueState::Waiting => ("Queued", "sends when the turn ends".to_owned(), W3),
            QueueState::Steering { .. } => ("Steering", "interrupting the turn".to_owned(), W2),
            QueueState::Sending => ("Sending", String::new(), W2),
            QueueState::Sent { .. } => ("Sent", "waiting for the agent".to_owned(), W3),
            QueueState::Failed(err) => ("Not sent", first_line(err, 160), W1),
        };
        let failed = matches!(p.state, QueueState::Failed(_));
        let action = |id: &str, label: &'static str, strong: bool| {
            hit(format!("{id}-{}", p.id))
                .px(px(8.))
                .h(px(22.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .text_size(crate::theme::spx(11.5))
                .text_color(ink(if strong { W1 } else { W3 }))
                .when(strong, |d| d.bg(tone(0.08)))
                .cursor_pointer()
                .hover(|d| d.bg(tone(0.12)).text_color(ink(W1)))
                .child(label)
        };
        let id = p.id.clone();
        let steer = (can_steer && matches!(p.state, QueueState::Waiting)).then(|| {
            let id = id.clone();
            action("q-steer", "Steer now", true).on_click(cx.listener(
                move |desk, _: &ClickEvent, _, cx| {
                    desk.steer_queued(&id, cx);
                    cx.notify();
                },
            ))
        });
        let retry = failed.then(|| {
            let id = id.clone();
            action("q-retry", "Retry", true).on_click(cx.listener(
                move |desk, _: &ClickEvent, _, cx| {
                    desk.queue.retry(&id);
                    desk.pump_queue(cx);
                    cx.notify();
                },
            ))
        });
        let cancel = p.cancellable().then(|| {
            let id = id.clone();
            action("q-cancel", if failed { "Dismiss" } else { "Cancel" }, false).on_click(
                cx.listener(move |desk, _: &ClickEvent, _, cx| {
                    desk.cancel_queued(&id, cx);
                    cx.notify();
                }),
            )
        });
        let live = matches!(
            p.state,
            QueueState::Steering { .. } | QueueState::Sending | QueueState::Sent { .. }
        );
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(2.))
                    .child(
                        icon("\u{E823}", 10., level)
                            .when(live, |d| d.text_color(ink(W1).opacity(0.45 + 0.55 * pulse))),
                    )
                    .child(
                        div()
                            .text_size(crate::theme::spx(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if failed { fail(0.95) } else { ink(level) })
                            .child(word),
                    )
                    .child(mono(10.5, W5).flex_1().min_w(px(0.)).truncate().child(note))
                    .children(steer)
                    .children(retry)
                    .children(cancel),
            )
            .child(
                div()
                    .px(px(16.))
                    .py(px(10.))
                    .rounded(px(14.))
                    .border_1()
                    .border_color(if failed { fail(0.3) } else { tone(0.1) })
                    .bg(tone(0.025))
                    .text_size(crate::theme::spx(14.))
                    .line_height(crate::theme::spx(22.))
                    .text_color(ink(W2))
                    .max_h(crate::theme::spx(22. * 8.))
                    .overflow_hidden()
                    .child(p.text.clone()),
            )
    }

    fn working_row(&self, turn: &Turn) -> Div {
        let pulse = self.pulse();
        let elapsed = duration(turn_elapsed(turn.started_ms, crate::desk::now_ms()));
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(26.))
            .pl(px(2.))
            .child(
                div()
                    .size(px(7.))
                    .rounded_full()
                    .bg(tone(0.3 + 0.65 * pulse)),
            )
            .child(
                div()
                    .text_size(crate::theme::spx(12.5))
                    .text_color(ink(W2).opacity(0.6 + 0.4 * pulse))
                    .child("Working"),
            )
            .child(mono(10.5, W5).child(elapsed))
    }

    fn item(
        &self,
        ti: usize,
        si: usize,
        ii: usize,
        item: &Item,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = (ti, si, ii);
        match item {
            Item::Thinking {
                text,
                live,
                duration_ms,
            } => self.thinking(key, text, *live, *duration_ms, cx),
            Item::Message { text, .. } => {
                let view = cx.entity().downgrade();
                div()
                    .py(px(2.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(markdown::render(
                        &format!("md-{ti}-{si}-{ii}"),
                        text,
                        &self.sel_scope(),
                        SegKey::item(ti, si, ii),
                    ))
                    .when(!text.trim().is_empty(), |d| {
                        d.child(div().flex().ml(px(-8.)).child(copy_button_lazy(
                            format!("copy-md-{ti}-{si}-{ii}"),
                            move |_, cx| {
                                view.read_with(cx, |desk, _| {
                                    let Item::Message { text, .. } =
                                        desk.turns.get(ti)?.steps.get(si)?.items.get(ii)?
                                    else {
                                        return None;
                                    };
                                    Some(text.trim().to_owned())
                                })
                                .ok()
                                .flatten()
                            },
                        )))
                    })
                    .into_any_element()
            }
            Item::Tool(tool) => self.tool_row(key, tool, false, cx).into_any_element(),
            Item::Diff {
                path,
                diff: body,
                state,
                added,
                removed,
                artifact,
                ..
            } => self.diff_card(
                key,
                path,
                body,
                *state,
                (*added, *removed),
                artifact.as_ref(),
                cx,
            ),
            Item::Approval {
                request,
                resolution,
            } => {
                let (level, tail) = match resolution {
                    None => (W1, "awaiting approval".to_owned()),
                    Some(r) => (W4, r.clone()),
                };
                card()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .h(px(32.))
                            .px(px(12.))
                            .child(icon("\u{E72E}", 11., level))
                            .child(mono(12., level).child(request.tool_name.clone()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(crate::theme::spx(12.5))
                                    .text_color(ink(W3))
                                    .child(request.summary.clone()),
                            )
                            .child(mono(10.5, W4).flex_shrink_0().child(tail)),
                    )
                    .into_any_element()
            }
            Item::Ask {
                id,
                question,
                resolution,
            } => self.ask_item(id, question, resolution.as_deref(), window, cx),
            Item::Todos(phases) => {
                let total: usize = phases.iter().map(|p| p.tasks.len()).sum();
                let done: usize = phases
                    .iter()
                    .flat_map(|p| &p.tasks)
                    .filter(|t| t.status == TodoStatus::Completed)
                    .count();
                let mut el = card()
                    .px(px(14.))
                    .py(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon("\u{E9D5}", 11., W3))
                            .child(
                                div()
                                    .text_size(crate::theme::spx(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ink(W2))
                                    .child("Plan"),
                            )
                            .child(mono(10.5, W5).child(format!("{done}/{total}"))),
                    );
                for phase in phases {
                    if !phase.name.is_empty() {
                        el = el.child(mono(10.5, W5).pt(px(4.)).child(phase.name.to_uppercase()));
                    }
                    for task in &phase.tasks {
                        let (glyph, level) = match task.status {
                            TodoStatus::Completed => ("\u{E73E}", W4),
                            TodoStatus::InProgress => ("\u{E768}", W1),
                            TodoStatus::Abandoned => ("\u{E711}", W5),
                            _ => ("\u{E739}", W4),
                        };
                        el = el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(icon(glyph, 10., level).w(px(12.)))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(crate::theme::spx(13.))
                                        .line_height(crate::theme::spx(20.))
                                        .text_color(ink(if task.status == TodoStatus::InProgress {
                                            W1
                                        } else {
                                            level.max(W3)
                                        }))
                                        .when(task.status == TodoStatus::Completed, |d| {
                                            d.line_through()
                                        })
                                        .child(task.content.clone()),
                                ),
                        );
                    }
                }
                el.into_any_element()
            }
            Item::Subagent {
                role,
                status,
                summary,
                ..
            } => {
                let (word, level) = match status {
                    SubagentStatus::Running => ("running", W1),
                    SubagentStatus::Queued => ("queued", W4),
                    SubagentStatus::Completed => ("done", W4),
                    SubagentStatus::Failed => ("failed", W2),
                    SubagentStatus::Cancelled => ("cancelled", W5),
                    SubagentStatus::Unknown => ("?", W5),
                };
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(28.))
                    .px(px(10.))
                    .child(icon(ToolKind::Agent.glyph(), 11., W3))
                    .child(mono(12., level).child(format!("{role} \u{00B7} {word}")))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(crate::theme::spx(12.5))
                            .text_color(ink(W3))
                            .child(summary.clone().unwrap_or_default()),
                    )
                    .into_any_element()
            }
            Item::Diagnostic {
                severity, message, ..
            } => diagnostic(message, *severity == DiagnosticSeverity::Error).into_any_element(),
            Item::Note(text) => {
                let open = self.is_open(key, false);
                let multi = text.lines().count() > 1 || text.len() > 120;
                hit(format!("note-{ti}-{si}-{ii}"))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .when(multi, |d| {
                        d.cursor_pointer().on_click(self.toggler(key, cx))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .h(px(22.))
                            .child(icon("\u{E946}", 10., W5))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(crate::theme::spx(12.))
                                    .text_color(ink(W4))
                                    .child(first_line(text, 180)),
                            ),
                    )
                    .when(open && multi, |d| {
                        d.child(
                            div()
                                .ml(px(18.))
                                .pl(px(12.))
                                .border_l_1()
                                .border_color(tone(0.08))
                                .flex()
                                .flex_col()
                                .children(
                                    text.lines()
                                        .take(60)
                                        .map(|l| mono(11., W4).child(l.to_owned())),
                                ),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    fn thinking_header(
        &self,
        key: Key,
        text: &str,
        live: bool,
        duration_ms: Option<u64>,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let has_text = !text.trim().is_empty();
        let label = if live {
            "Thinking".to_owned()
        } else {
            match duration_ms {
                Some(ms) if ms >= 1000 => format!("Thought for {}", duration(Some(ms))),
                Some(_) => "Thought briefly".to_owned(),
                None => "Thought".to_owned(),
            }
        };
        let pulse = self.pulse();
        let preview = if open {
            String::new()
        } else {
            first_line(text, 140)
        };
        hit(format!("think-{}-{}-{}", key.0, key.1, key.2))
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(24.))
            .px(px(2.))
            .rounded(px(6.))
            .when(has_text, |d| {
                d.cursor_pointer()
                    .hover(|d| d.bg(tone(0.03)))
                    .on_click(self.toggler(key, cx))
            })
            .child(
                icon("\u{E945}", 10., if live { W2 } else { W4 })
                    .when(live, |d| d.text_color(ink(W1).opacity(0.45 + 0.55 * pulse))),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(crate::theme::spx(12.))
                    .text_color(ink(W3))
                    .child(label),
            )
            .when(has_text, |d| {
                d.child(icon(if open { "\u{E70E}" } else { "\u{E70D}" }, 8., W5))
            })
            .when(!preview.is_empty(), |d| {
                d.child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(crate::theme::spx(12.))
                        .text_color(ink(W5))
                        .child(preview),
                )
            })
    }

    fn thinking(
        &self,
        key: Key,
        text: &str,
        live: bool,
        duration_ms: Option<u64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_text = !text.trim().is_empty();
        let open = has_text && self.is_open(key, self.fold.unwrap_or(self.prefs.full_reasoning));
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(self.thinking_header(key, text, live, duration_ms, open, cx))
            .when(open, |d| {
                d.child(
                    div()
                        .ml(px(6.))
                        .pl(px(14.))
                        .py(px(2.))
                        .border_l_2()
                        .border_color(tone(0.07))
                        .text_size(crate::theme::spx(13.))
                        .line_height(crate::theme::spx(21.))
                        .text_color(ink(W4))
                        .child(
                            self.sel_scope()
                                .text(SegKey::item(key.0, key.1, key.2), text.trim().to_owned()),
                        ),
                )
            })
            .into_any_element()
    }

    /// Whether a tool card starts open, before the user toggles it.
    pub(crate) fn tool_default_open(&self, state: ToolStatus) -> bool {
        if let Some(all) = self.fold {
            return all;
        }
        match self.prefs.tool_cards {
            ToolCards::Expanded => state != ToolStatus::Pending,
            ToolCards::Compact | ToolCards::Collapsed => {
                matches!(state, ToolStatus::Running | ToolStatus::Error)
            }
        }
    }

    fn tool_header_bar(
        &self,
        key: Key,
        tool: &ToolCall,
        meta: &ToolMeta,
        has_output: bool,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let kind = ToolKind::of_tool(tool);
        let state = tool.state();
        let failed = state == ToolStatus::Error;
        let pulse = self.pulse();
        let label = if tool.name.is_empty() {
            kind.label().to_owned()
        } else if kind == ToolKind::Other || kind == ToolKind::Mcp {
            tool.name
                .rsplit("__")
                .next()
                .unwrap_or(&tool.name)
                .to_owned()
        } else {
            kind.label().to_owned()
        };
        let exit = tool
            .exit_code
            .filter(|c| *c != 0)
            .map(|c| format!("exit {c}"));
        hit(format!("tool-h-{}-{}-{}", key.0, key.1, key.2))
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(32.))
            .px(px(12.))
            .when(has_output, |d| {
                d.cursor_pointer().on_click(self.toggler(key, cx))
            })
            .hover(|d| d.bg(tone(0.035)))
            .child(icon(kind.glyph(), 11.5, W3).w(px(14.)))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(crate::theme::spx(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink(W2))
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .font_family(mono_family())
                    .text_size(crate::theme::spx(12.))
                    .text_color(ink(W4))
                    .truncate()
                    .child(meta.subject.clone()),
            )
            .when_some(exit, |d, e| {
                d.child(
                    mono(10.5, W1)
                        .flex_shrink_0()
                        .px(px(6.))
                        .rounded(px(5.))
                        .bg(fail(0.16))
                        .text_color(fail(0.95))
                        .child(e),
                )
            })
            .when(state == ToolStatus::Pending, |d| {
                d.child(mono(10.5, W3).flex_shrink_0().child("pending"))
            })
            .child(
                mono(10.5, W5)
                    .flex_shrink_0()
                    .child(duration(tool.duration_ms)),
            )
            .when(has_output, |d| {
                d.child(icon(if open { "\u{E70E}" } else { "\u{E70D}" }, 8., W5))
            })
            .child(div().w(px(12.)).flex().justify_center().child(
                if state == ToolStatus::Pending {
                    pending_mark()
                } else {
                    status_mark(tool.done, failed, pulse)
                },
            ))
    }

    fn tool_header_slice(
        &self,
        key: Key,
        tool: &ToolCall,
        nested: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let meta = self.tool_meta.get(key, tool);
        hit(format!("tool-{}-{}-{}", key.0, key.1, key.2))
            .flex()
            .flex_col()
            .when(!nested, |d| {
                d.rounded_t(px(9.))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(tone(0.08))
            })
            .bg(tone(0.025))
            .overflow_hidden()
            .child(self.tool_header_bar(key, tool, &meta, true, true, cx))
    }

    fn tool_action_bar(
        &self,
        key: Key,
        tool: &ToolCall,
        more: Option<String>,
        has_copy: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let (ti, si, ii) = key;
        let view = cx.entity().downgrade();
        let has_artifact = tool.artifact.is_some();
        div()
            .flex()
            .items_center()
            .when_some(more, |d, label| {
                d.child(
                    hit(format!("tool-more-{ti}-{si}-{ii}"))
                        .text_size(crate::theme::spx(11.5))
                        .text_color(ink(W4))
                        .cursor_pointer()
                        .hover(|d| d.text_color(ink(W1)))
                        .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                            if !desk.full_output.remove(&key) {
                                desk.full_output.insert(key);
                            }
                            desk.on_feed_layout_changed(cx);
                        }))
                        .child(label),
                )
            })
            .child(div().flex_1())
            .when(has_copy, |d| {
                d.child(copy_button_lazy(
                    format!("copy-tool-{ti}-{si}-{ii}"),
                    move |_, cx| {
                        view.read_with(cx, |desk, _| {
                            let Item::Tool(tool) =
                                desk.turns.get(ti)?.steps.get(si)?.items.get(ii)?
                            else {
                                return None;
                            };
                            let show_all = desk.full_output.contains(&key);
                            let full = has_artifact
                                .then(|| {
                                    tool.artifact
                                        .as_ref()
                                        .filter(|_| show_all)
                                        .and_then(|a| desk.artifact_body(a))
                                })
                                .flatten();
                            let text = full
                                .as_ref()
                                .map_or(tool.output.as_str(), |b| b.text.as_str())
                                .trim_end();
                            if !text.trim().is_empty() {
                                Some(text.to_owned())
                            } else {
                                let cmd = tool_command(tool);
                                (!cmd.trim().is_empty()).then_some(cmd)
                            }
                        })
                        .ok()
                        .flatten()
                    },
                ))
            })
    }

    fn tool_row(
        &self,
        key: Key,
        tool: &ToolCall,
        nested: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let kind = ToolKind::of_tool(tool);
        let state = tool.state();
        let failed = state == ToolStatus::Error;
        let meta = self.tool_meta.get(key, tool);
        let has_output = meta.has_nonempty_output || meta.long_command || tool.artifact.is_some();
        // A one-line result such as "ok" or "412 lines" says nothing a card would add.
        let worth_opening = failed
            || state == ToolStatus::Running
            || meta.long_command
            || tool.artifact.is_some()
            || meta.multi_line_output;
        let open = has_output
            && self.is_open(
                key,
                self.tool_default_open(state) && (worth_opening || self.fold == Some(true)),
            );
        let show_all = open && self.full_output.contains(&key);
        let full = tool
            .artifact
            .as_ref()
            .filter(|_| show_all)
            .and_then(|a| self.artifact_body(a));
        // Running and failed calls matter at the end of their output; finished ones at the start.
        let tail = state != ToolStatus::Ok;
        let (output_text, hidden_lines, total) = if open {
            let limit = match (show_all, &full) {
                (false, _) => TOOL_PREVIEW_LINES,
                (true, Some(_)) => ARTIFACT_VIEW_LINES,
                (true, None) => TOOL_OUTPUT_LINES,
            };
            match &full {
                Some(body) => {
                    let ranges = self.tool_meta.artifact_line_ranges(body);
                    let total = ranges.len();
                    let (range, hidden) = output_window(total, limit, tail || show_all);
                    (
                        join_line_ranges(
                            body.text.trim_end(),
                            &ranges,
                            range,
                            TOOL_OUTPUT_LINE_MAX_CHARS,
                        ),
                        hidden,
                        total,
                    )
                }
                None => {
                    let total = meta.output_line_ranges.len();
                    let (range, hidden) = output_window(total, limit, tail || show_all);
                    (
                        join_line_ranges(
                            tool.output.trim_end(),
                            &meta.output_line_ranges,
                            range,
                            TOOL_OUTPUT_LINE_MAX_CHARS,
                        ),
                        hidden,
                        total,
                    )
                }
            }
        } else {
            (String::new(), 0, 0)
        };
        let hidden_cmd = if show_all {
            0
        } else {
            meta.command_hidden_lines
        };
        let more = if !open {
            None
        } else if !show_all && (hidden_lines > 0 || hidden_cmd > 0 || tool.artifact.is_some()) {
            Some(if tool.artifact.is_some() {
                "Show full output".to_owned()
            } else if hidden_lines > 0 {
                format!("Show all {total} lines")
            } else {
                format!(
                    "Show full command ({} lines)",
                    meta.command_line_ranges.len()
                )
            })
        } else if show_all
            && (total > TOOL_PREVIEW_LINES + PREVIEW_SLACK
                || meta.command_hidden_lines > 0
                || tool.artifact.is_some())
        {
            Some("Show less".to_owned())
        } else {
            None
        };
        let artifact_bar = tool
            .artifact
            .as_ref()
            .filter(|_| show_all)
            .map(|a| self.artifact_bar(key, a, "output", cx));
        let prompt = if kind == ToolKind::Shell {
            "$"
        } else {
            "\u{203A}"
        };
        let show_command = meta.long_command && !meta.command.is_empty();
        let command_shown = if show_all {
            meta.command.clone()
        } else {
            meta.command_preview.clone()
        };
        let has_copy =
            open && (meta.has_nonempty_output || !meta.command.is_empty() || full.is_some());
        hit(format!("tool-{}-{}-{}", key.0, key.1, key.2))
            .flex()
            .flex_col()
            .rounded(px(9.))
            .when(!nested, |d| {
                d.border_1()
                    .border_color(tone(if open { 0.08 } else { 0.05 }))
            })
            .when(open, |d| d.bg(tone(0.025)))
            .overflow_hidden()
            .child(self.tool_header_bar(key, tool, &meta, has_output, open, cx))
            .when(open, |d| {
                d.child(
                    div()
                        .px(px(14.))
                        .pt(px(2.))
                        .pb(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .when(show_command, |d| {
                            d.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        mono(11.5, W2)
                                            .line_height(crate::theme::spx(18.))
                                            .child(format!("{prompt} {command_shown}")),
                                    )
                                    .when(hidden_cmd > 0, |d| {
                                        d.child(mono(10.5, W5).child(format!(
                                            "\u{2026} {hidden_cmd} more command lines"
                                        )))
                                    }),
                            )
                        })
                        .when_some(artifact_bar, |d, bar| d.child(bar))
                        .when(!output_text.is_empty(), |d| {
                            d.child(
                                div()
                                    .px(px(12.))
                                    .py(px(8.))
                                    .rounded(px(8.))
                                    .bg(code_bg())
                                    .flex()
                                    .flex_col()
                                    .overflow_hidden()
                                    .when(hidden_lines > 0 && (tail || show_all), |d| {
                                        d.child(
                                            mono(10.5, W5)
                                                .pb(px(4.))
                                                .child(format!("{hidden_lines} earlier lines")),
                                        )
                                    })
                                    .child(
                                        mono(11.5, if failed { W2 } else { W3 })
                                            .whitespace_nowrap()
                                            .child(output_text),
                                    )
                                    .when(hidden_lines > 0 && !tail && !show_all, |d| {
                                        d.child(
                                            mono(10.5, W5)
                                                .pt(px(4.))
                                                .child(format!("{hidden_lines} more lines")),
                                        )
                                    }),
                            )
                        })
                        .when(more.is_some() || has_copy, |d| {
                            d.child(self.tool_action_bar(key, tool, more, has_copy, cx))
                        }),
                )
            })
    }

    fn tool_group_header(
        &self,
        ti: usize,
        si: usize,
        run: &[(usize, &ToolCall)],
        open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = run.iter().filter(|(_, t)| !t.done).count();
        let failed = run
            .iter()
            .filter(|(_, t)| t.state() == ToolStatus::Error)
            .count();
        let key = (ti, si, GROUP_BASE + run[0].0);
        let mut counts: Vec<(ToolKind, usize)> = Vec::new();
        for (_, tool) in run {
            let kind = ToolKind::of_tool(tool);
            match counts.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, n)) => *n += 1,
                None => counts.push((kind, 1)),
            }
        }
        let summary = counts
            .iter()
            .map(|(k, n)| format!("{} {n}", k.label()))
            .collect::<Vec<_>>()
            .join("  \u{00B7}  ");
        let total: u64 = run.iter().filter_map(|(_, t)| t.duration_ms).sum();
        let state = if running > 0 {
            format!("{running} running")
        } else if failed > 0 {
            format!("{failed} failed")
        } else {
            duration(Some(total))
        };
        let pulse = self.pulse();
        hit(format!("group-{ti}-{si}-{}", run[0].0))
            .flex()
            .flex_col()
            .when(open, |d| {
                d.rounded_t(px(9.))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(tone(0.08))
            })
            .when(!open, |d| {
                d.rounded(px(9.)).border_1().border_color(tone(0.05))
            })
            .overflow_hidden()
            .child(
                hit(format!("group-h-{ti}-{si}-{}", run[0].0))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(32.))
                    .px(px(12.))
                    .cursor_pointer()
                    .hover(|d| d.bg(tone(0.035)))
                    .on_click(self.toggler(key, cx))
                    .child(icon(if open { "\u{E70E}" } else { "\u{E70D}" }, 9., W4).w(px(14.)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(crate::theme::spx(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink(W2))
                            .child(format!("{} tool calls", run.len())),
                    )
                    .child(
                        mono(11., W4)
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .child(summary),
                    )
                    .child(
                        mono(10.5, if failed > 0 { W2 } else { W5 })
                            .flex_shrink_0()
                            .child(state),
                    )
                    .child(div().w(px(12.)).flex().justify_center().child(status_mark(
                        running == 0,
                        failed > 0,
                        pulse,
                    ))),
            )
            .into_any_element()
    }

    fn diff_header_bar(
        &self,
        key: Key,
        path: &str,
        state: DiffState,
        (added, removed): (u64, u64),
    ) -> Div {
        let (file, dir) = path_parts(path);
        let (state_word, state_level) = match state {
            DiffState::Proposed => ("editing", W2),
            DiffState::Applied => ("", W4),
            DiffState::Rejected => ("failed", W1),
            DiffState::Unknown => ("", W4),
        };
        let target = path.to_owned();
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(34.))
            .px(px(12.))
            .border_b_1()
            .border_color(tone(0.05))
            .child(icon("\u{E70F}", 11.5, W3).w(px(14.)))
            .child(
                div()
                    .text_size(crate::theme::spx(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink(W2))
                    .child("Edit"),
            )
            .child(
                hit(format!("diff-path-{}-{}-{}", key.0, key.1, key.2))
                    .flex()
                    .items_baseline()
                    .gap(px(6.))
                    .min_w(px(0.))
                    .flex_1()
                    .cursor_pointer()
                    .on_click(move |_, _, cx| markdown::open_target(&target, cx))
                    .child(
                        mono(12., W1)
                            .flex_shrink_0()
                            .hover(|d| d.underline())
                            .child(file),
                    )
                    .child(mono(11., W5).truncate().child(dir)),
            )
            .child(
                mono(11., W1)
                    .text_color(ok(0.95))
                    .child(format!("+{added}")),
            )
            .child(
                mono(11., W1)
                    .text_color(fail(0.95))
                    .child(format!("\u{2212}{removed}")),
            )
            .when(!state_word.is_empty(), |d| {
                d.child(mono(10.5, state_level).child(state_word))
            })
    }

    fn diff_toggle_footer(&self, key: Key, label: String, cx: &mut Context<Self>) -> Stateful<Div> {
        hit(format!("diff-more-{}-{}-{}", key.0, key.1, key.2))
            .px(px(14.))
            .h(px(28.))
            .flex()
            .items_center()
            .border_t_1()
            .border_color(tone(0.05))
            .cursor_pointer()
            .hover(|d| d.bg(tone(0.03)))
            .on_click(self.toggler(key, cx))
            .child(
                div()
                    .text_size(crate::theme::spx(11.5))
                    .text_color(ink(W4))
                    .child(label),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn diff_card(
        &self,
        key: Key,
        path: &str,
        body: &str,
        state: DiffState,
        counts: (u64, u64),
        artifact: Option<&ArtifactRef>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.is_open(key, false);
        let full = artifact
            .and_then(|a| self.artifact_body(a))
            .filter(|_| open);
        let (preview_holder, full_holder);
        let (lines, total_lines): (&[diff::DiffLine], usize) = if !open {
            preview_holder = diff::parse_preview_cached(body, DIFF_PREVIEW_LINES);
            (&preview_holder.0, preview_holder.1)
        } else {
            full_holder = diff::parse_cached(full.as_ref().map_or(body, |b| b.text.as_str()));
            (&full_holder.0, full_holder.0.len())
        };
        let limit = match (open, &full) {
            (true, Some(_)) => DIFF_ARTIFACT_LINES,
            (true, None) => DIFF_FULL_LINES,
            (false, _) => DIFF_PREVIEW_LINES,
        };
        let artifact_bar = artifact
            .filter(|_| open)
            .map(|a| self.artifact_bar(key, a, "diff", cx));
        let shown = lines.len().min(limit);
        let hidden = total_lines.saturating_sub(shown);
        let footer_label = if open {
            "Collapse".to_owned()
        } else if hidden == 0 {
            "Show full diff".to_owned()
        } else {
            format!("Show {hidden} more lines")
        };
        card()
            .child(self.diff_header_bar(key, path, state, counts))
            .child(
                div()
                    .py(px(6.))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .children(lines.iter().take(shown).map(render_diff_line)),
            )
            .when_some(artifact_bar, |d, bar| {
                d.child(div().px(px(14.)).pb(px(6.)).child(bar))
            })
            .when(hidden > 0 || open || artifact.is_some(), |d| {
                d.child(self.diff_toggle_footer(key, footer_label, cx))
            })
            .into_any_element()
    }
}

impl Desk {
    fn artifact_body(&self, artifact: &ArtifactRef) -> Option<Arc<ArtifactBody>> {
        let tab = self.selected.as_deref()?;
        match self.store.artifacts.get(tab, &artifact.id)? {
            ArtifactState::Ready(body) => Some(body.clone()),
            _ => None,
        }
    }

    /// "Preview of N KB" with an action that loads the full body once, off the UI thread.
    fn artifact_bar(
        &self,
        key: Key,
        artifact: &ArtifactRef,
        what: &str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tab = self.selected.clone().unwrap_or_default();
        let size = bytes_label(artifact.bytes);
        let (note, action) = match self.store.artifacts.get(&tab, &artifact.id) {
            None => (
                format!("preview \u{00B7} full {what} {size}"),
                Some("Open full"),
            ),
            Some(ArtifactState::Loading) => (format!("loading {size}\u{2026}"), None),
            Some(ArtifactState::Failed(err)) => (first_line(err, 120), Some("Retry")),
            Some(ArtifactState::Ready(body)) if body.truncated => (
                format!(
                    "first {} of {size} \u{00B7} the rest stays on the daemon",
                    bytes_label(body.bytes as u64)
                ),
                None,
            ),
            Some(ArtifactState::Ready(_)) => (format!("full {what} \u{00B7} {size}"), None),
        };
        let artifact = artifact.clone();
        hit(format!("art-{}-{}-{}", key.0, key.1, key.2))
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(22.))
            .child(icon("\u{E8E5}", 10., W5))
            .child(mono(10.5, W5).truncate().child(note))
            .when_some(action, |d, label| {
                d.child(
                    mono(10.5, W2)
                        .px(px(6.))
                        .rounded(px(5.))
                        .bg(tone(0.06))
                        .hover(|d| d.bg(tone(0.1)))
                        .cursor_pointer()
                        .child(label),
                )
                .cursor_pointer()
                .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                    desk.request_artifact(&tab, &artifact, cx);
                }))
            })
    }
}

fn wrap_group_slice(inner: impl IntoElement, is_first: bool, is_last: bool) -> Div {
    let body = if is_first {
        div()
            .border_t_1()
            .border_color(tone(0.05))
            .pt(px(2.))
            .child(inner)
            .into_any_element()
    } else {
        inner.into_any_element()
    };
    div()
        .border_l_1()
        .border_r_1()
        .border_color(tone(0.08))
        .when(is_last, |d| d.pb(px(2.)).rounded_b(px(9.)).border_b_1())
        .overflow_hidden()
        .child(body)
}

fn wrap_tool_chunk(inner: impl IntoElement, nested: bool) -> AnyElement {
    let chunk = div().bg(tone(0.025)).child(inner);
    if nested {
        wrap_group_slice(chunk, false, false).into_any_element()
    } else {
        chunk
            .border_l_1()
            .border_r_1()
            .border_color(tone(0.08))
            .overflow_hidden()
            .into_any_element()
    }
}

fn render_diff_line(line: &diff::DiffLine) -> Div {
    let bg: Hsla = match line.kind {
        LineKind::Added => ok(0.085),
        LineKind::Removed => fail(0.085),
        _ => tone(0.),
    };
    let gutter = match line.kind {
        LineKind::Added => line.new_no.map(|n| format!("{n:>4} +")),
        LineKind::Removed => line.old_no.map(|n| format!("{n:>4} \u{2212}")),
        LineKind::Context => line.new_no.map(|n| format!("{n:>4}  ")),
        LineKind::Hunk => None,
    }
    .unwrap_or_else(|| "      ".into());
    div()
        .flex()
        .bg(bg)
        .px(px(10.))
        .child(mono(11.5, W5).w(px(52.)).flex_shrink_0().child(gutter))
        .child(
            mono(12., W2)
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .child(diff_line_text(line.kind, &line.spans)),
        )
}

/// One highlighted diff line as a single text run list, so truncation ends it in one ellipsis.
fn diff_line_text(kind: LineKind, spans: &[(diff::Tok, String)]) -> StyledText {
    let (text, runs) = diff_line_runs(kind, spans);
    StyledText::new(text).with_runs(runs)
}

fn diff_line_runs(kind: LineKind, spans: &[(diff::Tok, String)]) -> (String, Vec<TextRun>) {
    let mut text = String::new();
    let mut runs = Vec::with_capacity(spans.len());
    for (tok, span) in spans {
        if span.is_empty() {
            continue;
        }
        let mut f = font(mono_family());
        if *tok == diff::Tok::Keyword {
            f.weight = FontWeight::SEMIBOLD;
        }
        if *tok == diff::Tok::Comment {
            f.style = FontStyle::Italic;
        }
        runs.push(TextRun {
            len: span.len(),
            font: f,
            color: ink(diff::level(kind, *tok)),
            background_color: None,
            underline: None,
            strikethrough: None,
        });
        text.push_str(span);
    }
    (text, runs)
}

fn prompt_shown(text: &str, collapsed: bool) -> String {
    if collapsed {
        collapsed_prompt(text)
    } else {
        text.to_owned()
    }
}

impl Desk {
    /// The selectable texts of turn `ti` as the feed shows them, in reading order.
    pub(crate) fn turn_segments(&self, ti: usize) -> Vec<Segment> {
        let Some(turn) = self.turns.get(ti) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let text = turn.user_text.trim();
        if !text.is_empty() && !is_system_notice(text) {
            let long = text.len() > COLLAPSED_PROMPT_CHARS
                || text.lines().count() > COLLAPSED_PROMPT_LINES;
            let open = self.is_open((ti, PROMPT, 0), false);
            out.push(Segment::new(
                SegKey::prompt(ti),
                prompt_shown(text, long && !open),
                "\n\n",
            ));
        }
        for (si, step) in turn.steps.iter().enumerate() {
            for (ii, item) in step.items.iter().enumerate() {
                let key = SegKey::item(ti, si, ii);
                match item {
                    Item::Message { text, .. } => out.extend(markdown::segments(key, text)),
                    Item::Thinking { text, .. }
                        if !text.trim().is_empty()
                            && self.is_open(
                                (ti, si, ii),
                                self.fold.unwrap_or(self.prefs.full_reasoning),
                            ) =>
                    {
                        let trimmed = text.trim();
                        let chunks = thinking_body_chunks(trimmed);
                        if chunks.is_empty() {
                            out.push(Segment::new(key, trimmed, "\n\n"));
                        } else {
                            for (ci, (bs, be)) in chunks.into_iter().enumerate() {
                                out.push(Segment::new(
                                    key.at(ci, 0),
                                    &trimmed[bs..be],
                                    if ci == 0 { "\n\n" } else { "\n" },
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }
}

/// The head of a long prompt: at most `COLLAPSED_PROMPT_LINES` lines and
/// `COLLAPSED_PROMPT_CHARS` chars, ending in an ellipsis.
fn collapsed_prompt(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines().take(COLLAPSED_PROMPT_LINES) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if out.chars().count() > COLLAPSED_PROMPT_CHARS {
        out = out.chars().take(COLLAPSED_PROMPT_CHARS).collect();
    }
    let out = out.trim_end().to_owned();
    if out.len() < text.trim_end().len() {
        format!("{out}\u{2026}")
    } else {
        out
    }
}

impl Desk {
    /// Renders a daemon-injected wakeup notice (`[hrn-event ...]`, `[hrn-notify]`,
    /// `<task-notification>`) as a compact, muted, full-width collapsible event strip —
    /// no "You" header and no user bubble framing.
    fn system_notice_strip(
        &self,
        ti: usize,
        key: Key,
        notice: &SystemNotice,
        when: &str,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let overall_tone = notice.overall_tone();
        let preview = notice.display_preview();
        let count_label = notice.count_label();

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_h(px(28.))
            .px(px(10.))
            .py(px(4.))
            .rounded(px(8.))
            .bg(tone(if open { 0.03 } else { 0.018 }))
            .hover(|d| d.bg(tone(0.038)))
            .child(notice_dot(overall_tone));

        match notice.kind {
            NoticeKind::RateLimit => {
                if let Some((pill, p_tone)) = &notice.status_pill {
                    row = row.child(notice_pill(pill.clone(), *p_tone));
                }
                row = row.child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(crate::theme::spx(12.))
                        .text_color(ink(W3))
                        .child(notice.display_title()),
                );
            }
            NoticeKind::Event if notice.updates.len() == 2 => {
                if let Some(count) = &count_label {
                    row = row.child(mono(10.5, W4).flex_shrink_0().child(count.clone()));
                }
                let mut pairs = div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden();
                for (i, u) in notice.updates.iter().enumerate() {
                    if i > 0 {
                        pairs = pairs.child(mono(10.5, W5).flex_shrink_0().child("\u{00B7}"));
                    }
                    pairs = pairs.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .min_w(px(0.))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(crate::theme::spx(12.))
                                    .text_color(ink(W3))
                                    .child(u.display_title()),
                            )
                            .when_some(u.status_pill(), |d, (pill, p_tone)| {
                                d.child(notice_pill(pill, p_tone))
                            }),
                    );
                }
                row = row.child(pairs);
            }
            _ => {
                if let Some(count) = &count_label
                    && notice.is_multi()
                {
                    row = row.child(mono(10.5, W4).flex_shrink_0().child(count.clone()));
                }
                row = row.child(
                    div()
                        .when(preview.is_none(), |d| d.flex_1())
                        .min_w(px(0.))
                        .truncate()
                        .text_size(crate::theme::spx(12.))
                        .text_color(ink(W3))
                        .child(notice.display_title()),
                );
                if let Some((pill, p_tone)) = &notice.status_pill {
                    row = row.child(notice_pill(pill.clone(), *p_tone));
                }
                if let Some(prev) = preview {
                    row = row.child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(crate::theme::spx(11.5))
                            .text_color(ink(W4))
                            .child(prev),
                    );
                }
            }
        }

        if !when.is_empty() {
            row = row.child(mono(10.5, W5).flex_shrink_0().child(when.to_owned()));
        }
        row = row.child(icon(if open { "\u{E70E}" } else { "\u{E70D}" }, 8., W5));

        div().child(
            hit(format!("notify-{ti}"))
                .flex()
                .flex_col()
                .gap(px(6.))
                .cursor_pointer()
                .on_click(self.toggler(key, cx))
                .child(row)
                .when(open, |d| d.child(notice_expanded_detail(notice))),
        )
    }
}

fn notice_dot_color(tone_kind: NoticeTone) -> Hsla {
    match tone_kind {
        NoticeTone::Ok => ok(0.75),
        NoticeTone::Warn => warn(0.82),
        NoticeTone::Error => fail(0.85),
        NoticeTone::Neutral => tone(0.34),
    }
}

fn notice_dot(tone_kind: NoticeTone) -> Div {
    div()
        .size(px(6.))
        .rounded_full()
        .bg(notice_dot_color(tone_kind))
        .flex_shrink_0()
}

fn notice_pill(label: String, tone_kind: NoticeTone) -> Div {
    let (bg, border, fg) = match tone_kind {
        NoticeTone::Ok => (ok(0.10), ok(0.22), ok(0.92)),
        NoticeTone::Warn => (warn(0.10), warn(0.24), warn_ink()),
        NoticeTone::Error => (fail(0.12), fail(0.26), fail(0.95)),
        NoticeTone::Neutral => (tone(0.045), tone(0.09), ink(W4)),
    };
    div()
        .flex_shrink_0()
        .font_family(mono_family())
        .text_size(crate::theme::spx(10.))
        .line_height(crate::theme::spx(14.))
        .px(px(5.5))
        .py(px(1.))
        .rounded(px(4.5))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(fg)
        .child(label)
}

fn notice_update_detail_row(u: &EventUpdate) -> Div {
    let pill = u.status_pill();
    let row_tone = pill.as_ref().map_or(NoticeTone::Neutral, |(_, t)| *t);
    let meta = u.meta_line();
    let preview = u.preview();
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .min_h(px(20.))
        .child(notice_dot(row_tone))
        .child(
            div()
                .flex_shrink_0()
                .text_size(crate::theme::spx(12.))
                .text_color(ink(W2))
                .child(u.display_title()),
        )
        .when_some(pill, |d, (label, p_tone)| {
            d.child(notice_pill(label, p_tone))
        })
        .when_some(meta, |d, m| {
            d.child(mono(10.5, W5).flex_shrink_0().child(m))
        })
        .when_some(preview, |d, p| {
            d.child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(crate::theme::spx(11.5))
                    .text_color(ink(W4))
                    .child(p),
            )
        })
}

fn notice_expanded_detail(notice: &SystemNotice) -> Div {
    let mut header_parts = vec![notice.tag_label()];
    if notice.updates.len() == 1
        && let Some(meta) = notice.updates[0].meta_line()
    {
        header_parts.push(meta);
    } else if let Some(meta) = notice.header_meta.as_deref() {
        header_parts.push(meta.to_owned());
    }
    let header_line = header_parts.join(" \u{00B7} ");
    div()
        .ml(px(12.))
        .pl(px(12.))
        .border_l_1()
        .border_color(tone(0.08))
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(mono(10.5, W4).child(header_line))
        .when(notice.updates.len() > 1, |d| {
            d.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(notice.updates.iter().map(notice_update_detail_row)),
            )
        })
        .child(
            div()
                .px(px(10.))
                .py(px(6.))
                .rounded(px(6.))
                .bg(code_bg())
                .font_family(mono_family())
                .text_size(crate::theme::spx(11.))
                .line_height(crate::theme::spx(17.))
                .text_color(ink(W4))
                .child(notice.raw.clone()),
        )
}

fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(tone(0.07))
        .bg(tone(0.02))
        .overflow_hidden()
}

fn diagnostic(message: &str, error: bool) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(10.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(9.))
        .bg(if error { fail(0.1) } else { tone(0.03) })
        .border_1()
        .border_color(if error { fail(0.22) } else { tone(0.06) })
        .child(icon("\u{E7BA}", 11., W1).mt(px(2.)).text_color(if error {
            fail(0.95)
        } else {
            ink(W3)
        }))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(crate::theme::spx(12.5))
                .line_height(crate::theme::spx(19.))
                .text_color(ink(W2))
                .child(first_line(message, 400)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_timer_shows_only_plausible_turns() {
        let now = 1_765_600_000_000;
        assert_eq!(turn_elapsed(Some(now - 95_000), now), Some(95_000));
        assert_eq!(duration(turn_elapsed(Some(now - 95_000), now)), "1m35s");
        // a year-old start, as in the mock fixtures
        assert_eq!(turn_elapsed(Some(now - 8806 * 3_600_000), now), None);
        assert_eq!(turn_elapsed(Some(0), now), None);
        assert_eq!(turn_elapsed(Some(42), now), None);
        assert_eq!(turn_elapsed(None, now), None);
        assert_eq!(turn_elapsed(Some(now + 60_000), now), None);
        assert_eq!(turn_elapsed(Some(now + 2_000), now), Some(0));
        assert_eq!(duration(turn_elapsed(Some(0), now)), "");
    }

    #[test]
    fn diff_line_runs_cover_the_text_and_style_tokens() {
        let (text, runs) = diff_line_runs(
            LineKind::Added,
            &[
                (diff::Tok::Keyword, "fn".into()),
                (diff::Tok::Plain, String::new()),
                (diff::Tok::Plain, " main()".into()),
                (diff::Tok::Comment, " // x".into()),
            ],
        );
        assert_eq!(text, "fn main() // x");
        assert_eq!(runs.len(), 3);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), text.len());
        assert_eq!(runs[0].font.weight, FontWeight::SEMIBOLD);
        assert_eq!(runs[2].font.style, FontStyle::Italic);
        assert_eq!(runs[1].font.style, FontStyle::Normal);
    }

    #[test]
    fn collapsed_prompt_keeps_whole_lines_and_marks_the_cut() {
        let long: String = (0..30).map(|i| format!("line {i}\n")).collect();
        let head = collapsed_prompt(&long);
        assert_eq!(head.lines().count(), COLLAPSED_PROMPT_LINES);
        assert!(head.starts_with("line 0\nline 1\n"));
        assert!(head.ends_with("line 9\u{2026}"));

        let wide = "x".repeat(COLLAPSED_PROMPT_CHARS * 2);
        let head = collapsed_prompt(&wide);
        assert_eq!(head.chars().count(), COLLAPSED_PROMPT_CHARS + 1);

        assert_eq!(collapsed_prompt("short\n"), "short");
    }

    #[test]
    fn tool_kinds_cover_both_agents() {
        assert_eq!(ToolKind::of("Bash"), ToolKind::Shell);
        assert_eq!(ToolKind::of("run_command"), ToolKind::Shell);
        assert_eq!(ToolKind::of("read_file"), ToolKind::Read);
        assert_eq!(ToolKind::of("Grep"), ToolKind::Search);
        assert_eq!(ToolKind::of("mcp__claude-artifacts__guide"), ToolKind::Mcp);
        assert_eq!(ToolKind::of("search_web"), ToolKind::Web);
    }

    #[test]
    fn subject_prefers_command_then_path_with_lines() {
        let tool = ToolCall {
            name: "read_file".into(),
            arguments: r#"{"Path":"C:\\a\\b.rs","StartLine":3,"EndLine":9}"#.into(),
            ..ToolCall::default()
        };
        assert_eq!(tool_subject(&tool), "C:\\a\\b.rs:3-9");
        let tool = ToolCall {
            name: "Bash".into(),
            arguments: r#"{"description":"x","command":"cargo test"}"#.into(),
            ..ToolCall::default()
        };
        assert_eq!(tool_subject(&tool), "cargo test");
        assert_eq!(duration(Some(61_500)), "1m01s");
        assert_eq!(tokens(210_400), "211k");
        assert_eq!(tokens(999_400), "1M");
        assert_eq!(tokens(1_048_576), "1M");
        assert_eq!(tokens(1_500_000), "1.5M");
        assert_eq!(bytes_label(18_259), "18 KB");
        assert_eq!(bytes_label(2_097_152), "2.0 MB");
        assert_eq!(
            path_parts("C:\\Users\\x\\src\\a.rs"),
            ("a.rs".into(), "x/src".into())
        );
    }

    #[test]
    fn acp_kind_fills_in_for_unknown_tool_names() {
        let tool = ToolCall {
            name: "terminal".into(),
            kind: Some("execute".into()),
            ..ToolCall::default()
        };
        assert_eq!(ToolKind::of_tool(&tool), ToolKind::Shell);
        let tool = ToolCall {
            name: "Grep".into(),
            kind: Some("execute".into()),
            ..ToolCall::default()
        };
        assert_eq!(ToolKind::of_tool(&tool), ToolKind::Search);
    }

    #[test]
    fn output_preview_keeps_ten_lines_and_counts_the_rest() {
        assert_eq!(output_window(0, 10, false), (0..0, 0));
        assert_eq!(output_window(12, 10, false), (0..12, 0));
        assert_eq!(output_window(13, 10, false), (0..10, 3));
        assert_eq!(output_window(13, 10, true), (3..13, 3));
        assert_eq!(output_window(500, 400, true), (100..500, 100));
    }

    #[test]
    fn command_keeps_every_line_the_header_cuts() {
        let tool = ToolCall {
            name: "Bash".into(),
            arguments: r#"{"command":"cd x &&\n  cargo test"}"#.into(),
            ..ToolCall::default()
        };
        assert_eq!(tool_subject(&tool), "cd x &&");
        assert_eq!(tool_command(&tool), "cd x &&\n  cargo test");
        let raw = ToolCall {
            arguments: "not json".into(),
            ..ToolCall::default()
        };
        assert_eq!(tool_command(&raw), "not json");
    }

    #[test]
    fn context_label_never_shows_a_bare_count() {
        assert_eq!(context_label(268_419, Some(1_048_576)), "269k / 1M");
        assert_eq!(context_label(48_211, Some(200_000)), "49k / 200k");
        assert_eq!(context_label(268_419, None), "269k used");
        assert_eq!(context_label(5, Some(0)), "5 used");
    }

    #[test]
    fn message_stops_skip_tool_only_and_system_notification_rows() {
        use hrn_desk_core::store::{Step, row_keys};

        let turns = vec![
            Arc::new(Turn {
                user_text: "Fix the FPS drop".into(),
                steps: vec![
                    Step {
                        items: vec![Item::Thinking {
                            text: "checking...".into(),
                            live: false,
                            duration_ms: None,
                        }],
                        ..Step::default()
                    },
                    Step {
                        items: vec![Item::Tool(ToolCall::default())],
                        ..Step::default()
                    },
                    Step {
                        items: vec![Item::Message {
                            text: "Found the 30fps throttle.".into(),
                            live: false,
                        }],
                        ..Step::default()
                    },
                ],
                ..Turn::default()
            }),
            Arc::new(Turn {
                user_text: "[hrn-notify]\n- background task done".into(),
                steps: vec![Step {
                    items: vec![Item::Message {
                        text: "Merged and tested.".into(),
                        live: false,
                    }],
                    ..Step::default()
                }],
                ..Turn::default()
            }),
        ];
        let rows = row_keys(&turns);
        // rows: [0: user0, 1: think, 2: tool, 3: reply0, 4: hrn-notify(skip), 5: reply1]
        assert_eq!(rows.len(), 6);
        assert_eq!(
            message_stops(&rows, &turns, JumpFilter::AllMessages),
            vec![0, 3, 5]
        );
        assert_eq!(
            message_stops(&rows, &turns, JumpFilter::AgentReplies),
            vec![3, 5]
        );
    }

    #[test]
    fn pick_jump_target_and_counter_handle_pinned_detached_and_focused_states() {
        let stops = [0, 3, 5, 9];

        // Pinned at bottom: counter is 4/4, Prev jumps to 5 (or 9 if 9's top is offscreen).
        assert_eq!(current_stop_position(&stops, 10, true, None), Some((4, 4)));
        assert_eq!(
            pick_jump_target(&stops, 10, 0.0, true, false, None, JumpDir::Prev),
            Some(5)
        );
        assert_eq!(
            pick_jump_target(&stops, 10, 0.0, true, true, None, JumpDir::Prev),
            Some(9)
        );
        assert_eq!(
            pick_jump_target(&stops, 10, 0.0, true, false, None, JumpDir::Next),
            None
        );

        // Chained jumps via `focused` step cleanly across adjacent stops.
        assert_eq!(
            current_stop_position(&stops, 4, false, Some(5)),
            Some((3, 4))
        );
        assert_eq!(
            pick_jump_target(&stops, 4, 0.0, false, false, Some(5), JumpDir::Prev),
            Some(3)
        );
        assert_eq!(
            pick_jump_target(&stops, 4, 0.0, false, false, Some(5), JumpDir::Next),
            Some(9)
        );
        assert_eq!(
            pick_jump_target(&stops, 0, 0.0, false, false, Some(0), JumpDir::Prev),
            None
        );

        // Detached partway down inside a message row -> Prev returns to the top of that row first.
        assert_eq!(
            pick_jump_target(&stops, 3, 80.0, false, false, None, JumpDir::Prev),
            Some(3)
        );
        assert_eq!(
            pick_jump_target(&stops, 3, 0.0, false, false, None, JumpDir::Prev),
            Some(0)
        );
        assert_eq!(
            pick_jump_target(&stops, 4, 0.0, false, false, None, JumpDir::Next),
            Some(5)
        );

        // Flash alpha holds briefly, fades smoothly, and reaches 0 at duration.
        assert_eq!(jump_flash_alpha(Duration::from_millis(50)), 1.0);
        let mid = jump_flash_alpha(Duration::from_millis(450));
        assert!(mid > 0.05 && mid < 0.5, "mid alpha={mid}");
        assert_eq!(jump_flash_alpha(JUMP_FLASH_DURATION), 0.0);
    }

    #[test]
    fn splice_feed_rows_diffs_minimal_range_for_toggle_and_append() {
        let mk = |item: usize, ver: u64| FeedRow {
            turn: 0,
            step: 0,
            kind: FeedRowKind::Item { item },
            top_pad: 8,
            version: ver,
        };
        let a = vec![mk(0, 1), mk(1, 1), mk(2, 1), mk(3, 1)];
        assert_eq!(splice_feed_rows(&a, &a), None);

        // Appending one row only splices the empty tail range.
        let mut appended = a.clone();
        appended.push(mk(4, 1));
        assert_eq!(splice_feed_rows(&a, &appended), Some((4..4, 1)));

        // Expanding row 1 into 3 rows only splices 1..2 with 3 items (preserving rows 0, 2, 3).
        let expanded = vec![
            mk(0, 1),
            mk(1, 2),
            mk(101, 2),
            mk(102, 2),
            mk(2, 1),
            mk(3, 1),
        ];
        assert_eq!(splice_feed_rows(&a, &expanded), Some((1..2, 3)));
    }

    #[test]
    fn tool_meta_caches_json_and_caps_long_nowrap_lines() {
        let long_cmd = (0..25)
            .map(|i| format!("echo step_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let long_single_line_output = "A".repeat(26_000);
        let tool = ToolCall {
            call_id: "c1".into(),
            name: "Bash".into(),
            title: None,
            kind: None,
            arguments: serde_json::json!({ "command": long_cmd }).to_string(),
            output: long_single_line_output.clone(),
            artifact: None,
            done: true,
            is_error: false,
            exit_code: Some(0),
            status: None,
            duration_ms: Some(12),
        };
        let cache = ToolMetaCache::default();
        let meta = cache.get((0, 0, 0), &tool);
        assert_eq!(meta.subject.as_ref(), "echo step_0");
        assert_eq!(meta.command_line_ranges.len(), 25);
        assert_eq!(
            meta.command_preview.lines().count(),
            TOOL_COMMAND_PREVIEW_LINES
        );
        assert_eq!(meta.command_hidden_lines, 25 - TOOL_COMMAND_PREVIEW_LINES);
        assert_eq!(meta.output_line_ranges.len(), 1);

        let displayed = join_line_ranges(
            tool.output.trim_end(),
            &meta.output_line_ranges,
            0..1,
            TOOL_OUTPUT_LINE_MAX_CHARS,
        );
        assert_eq!(displayed.chars().count(), TOOL_OUTPUT_LINE_MAX_CHARS + 1);
        assert!(displayed.ends_with('\u{2026}'));
        // Original tool output stays untouched for clipboard copy.
        assert_eq!(tool.output.len(), 26_000);

        // Cache returns identical Arc on repeat lookup.
        let again = cache.get((0, 0, 0), &tool);
        assert!(Arc::ptr_eq(&meta, &again));
    }

    #[test]
    fn feed_stops_skip_hrn_events_and_keep_user_prose_mentions() {
        use hrn_desk_core::store::{Step, row_keys};

        let turns = vec![
            Arc::new(Turn {
                user_text: r#"Can you fix how [hrn-event #1 | 1 update] renders?"#.into(),
                steps: vec![Step {
                    items: vec![Item::Message {
                        text: "Sure, updating the renderer.".into(),
                        live: false,
                    }],
                    ..Step::default()
                }],
                ..Turn::default()
            }),
            Arc::new(Turn {
                user_text: r#"[hrn-event #1 | 1 update] tab=t1 ws=desk driver=claude title="Build" state=done msg="green""#.into(),
                steps: vec![Step {
                    items: vec![Item::Message {
                        text: "Build finished cleanly.".into(),
                        live: false,
                    }],
                    ..Step::default()
                }],
                ..Turn::default()
            }),
            Arc::new(Turn {
                user_text: "[hrn-event rate-limit] 3 events suppressed".into(),
                steps: vec![],
                ..Turn::default()
            }),
            Arc::new(Turn {
                user_text: "[hrn-event #2 | 2 updates] tab=t1 title=\"A\" state=done; tab=t2 title=\"B\" state=error".into(),
                steps: vec![],
                ..Turn::default()
            }),
            Arc::new(Turn {
                user_text: "\"[hrn-event #9 | 1 update]\" looks wrong".into(),
                steps: vec![],
                ..Turn::default()
            }),
        ];
        let rows = row_keys(&turns);
        // [0: user0, 1: reply0, 2: event#1(skip), 3: reply1, 4: rate-limit(skip), 5: event#2(skip), 6: user4]
        assert_eq!(
            message_stops(&rows, &turns, JumpFilter::AllMessages),
            vec![0, 1, 3, 6]
        );
        assert_eq!(
            message_stops(&rows, &turns, JumpFilter::AgentReplies),
            vec![1, 3]
        );

        let feed_rows = vec![
            FeedRow {
                turn: 0,
                step: PROMPT,
                kind: FeedRowKind::Prompt,
                top_pad: 16,
                version: 1,
            },
            FeedRow {
                turn: 1,
                step: PROMPT,
                kind: FeedRowKind::Prompt,
                top_pad: 12,
                version: 1,
            },
            FeedRow {
                turn: 2,
                step: PROMPT,
                kind: FeedRowKind::Prompt,
                top_pad: 12,
                version: 1,
            },
            FeedRow {
                turn: 3,
                step: PROMPT,
                kind: FeedRowKind::Prompt,
                top_pad: 12,
                version: 1,
            },
            FeedRow {
                turn: 4,
                step: PROMPT,
                kind: FeedRowKind::Prompt,
                top_pad: 34,
                version: 1,
            },
        ];
        assert_eq!(
            feed_message_stops(&feed_rows, &turns, JumpFilter::AllMessages),
            vec![0, 4]
        );
    }

    #[test]
    fn notice_dot_colors_distinguish_semantic_tones() {
        let ok_c = notice_dot_color(NoticeTone::Ok);
        let warn_c = notice_dot_color(NoticeTone::Warn);
        let err_c = notice_dot_color(NoticeTone::Error);
        let neutral_c = notice_dot_color(NoticeTone::Neutral);
        assert_ne!(ok_c, warn_c);
        assert_ne!(warn_c, err_c);
        assert_ne!(ok_c, err_c);
        assert_ne!(neutral_c, err_c);
    }
}
