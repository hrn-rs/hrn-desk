//! Parser and view helpers for daemon-injected wakeup notices.
//!
//! The daemon injects notices into an agent's feed as user turns using one of:
//! - New single-line digests: `[hrn-event #N | ...] tab=... ws=... driver=... title="..." state=... msg="..."`
//! - Coalesced multi-update digests: `[hrn-event #N | 2 updates] ...; ...`
//! - Rate-limit notices: `[hrn-event rate-limit] ...`
//! - Legacy notifications: `[hrn-notify] ...` or `[hrn-notify]\n- ...`
//! - Harness task envelopes: `<task-notification>...</task-notification>`
//!
//! Matching is strictly anchored at the start of the trimmed message so normal user prompts
//! that merely mention `[hrn-event]` or `[hrn-notify]` in prose or quotes are untouched.

const SUMMARY_MAX_CHARS: usize = 160;
const PREVIEW_MAX_CHARS: usize = 180;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Event,
    RateLimit,
    Notify,
    Task,
}

impl NoticeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::RateLimit => "rate-limit",
            Self::Notify => "notify",
            Self::Task => "task",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoticeTone {
    #[default]
    Neutral = 0,
    Ok = 1,
    Warn = 2,
    Error = 3,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventUpdate {
    pub tab: Option<String>,
    pub ws: Option<String>,
    pub driver: Option<String>,
    pub title: Option<String>,
    pub state: Option<String>,
    pub msg: Option<String>,
    pub exit_code: Option<String>,
    pub raw_line: String,
    has_kv: bool,
}

impl EventUpdate {
    pub fn has_structured_fields(&self) -> bool {
        self.has_kv
            || self.tab.is_some()
            || self.ws.is_some()
            || self.driver.is_some()
            || self.title.is_some()
            || self.state.is_some()
            || self.msg.is_some()
    }

    pub fn display_title(&self) -> String {
        if let Some(title) = self.title.as_deref().filter(|s| !s.trim().is_empty()) {
            return truncate_chars(title.trim(), SUMMARY_MAX_CHARS);
        }
        if let Some(tab) = self.tab.as_deref().filter(|s| !s.trim().is_empty()) {
            return truncate_chars(tab.trim(), SUMMARY_MAX_CHARS);
        }
        if let Some(msg) = self.msg.as_deref().filter(|s| !s.trim().is_empty()) {
            return truncate_chars(first_nonempty_line(msg), SUMMARY_MAX_CHARS);
        }
        truncate_chars(first_nonempty_line(&self.raw_line), SUMMARY_MAX_CHARS)
    }

    pub fn status_pill(&self) -> Option<(String, NoticeTone)> {
        if let Some(state) = self.state.as_deref().filter(|s| !s.trim().is_empty()) {
            return Some(normalize_state(state, self.exit_code.as_deref()));
        }
        if let Some(code) = self.exit_code.as_deref().filter(|s| !s.trim().is_empty()) {
            return Some(normalize_state("exited", Some(code)));
        }
        if !self.raw_line.trim().is_empty() {
            return infer_status_from_text(&self.raw_line);
        }
        None
    }

    pub fn preview(&self) -> Option<String> {
        let candidate = self
            .msg
            .as_deref()
            .map(first_nonempty_line)
            .filter(|s| !s.is_empty())?;
        let title = self.display_title();
        if candidate == title {
            return None;
        }
        Some(truncate_chars(candidate, PREVIEW_MAX_CHARS))
    }

    /// Compact metadata line like `t_42 · hrn-desk · claude`.
    pub fn meta_line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(tab) = self.tab.as_deref().filter(|s| !s.is_empty()) {
            parts.push(tab);
        }
        if let Some(ws) = self.ws.as_deref().filter(|s| !s.is_empty()) {
            parts.push(ws);
        }
        if let Some(driver) = self.driver.as_deref().filter(|s| !s.is_empty()) {
            parts.push(driver);
        }
        (!parts.is_empty()).then(|| parts.join(" \u{00B7} "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemNotice {
    pub kind: NoticeKind,
    /// Optional numeric event id (e.g. `2` for `[hrn-event #2 | ...]`).
    pub event_id: Option<u64>,
    /// Optional header qualifier inside brackets (e.g. `2 updates` or `3 dropped`).
    pub header_meta: Option<String>,
    /// Parsed structured or bullet updates.
    pub updates: Vec<EventUpdate>,
    /// Concise single-line fallback summary when there are no updates.
    pub summary: String,
    /// Aggregated status pill label + tone.
    pub status_pill: Option<(String, NoticeTone)>,
    /// Optional 1-line truncated preview text.
    pub preview: Option<String>,
    /// Full raw text preserved verbatim for expand-to-inspect.
    pub raw: String,
}

impl SystemNotice {
    pub fn overall_tone(&self) -> NoticeTone {
        if let Some((_, tone)) = self.status_pill {
            return tone;
        }
        self.updates
            .iter()
            .filter_map(|u| u.status_pill().map(|(_, t)| t))
            .max()
            .unwrap_or(NoticeTone::Neutral)
    }

    pub fn tag_label(&self) -> String {
        match (self.kind, self.event_id) {
            (NoticeKind::Event, Some(id)) => format!("event #{id}"),
            _ => self.kind.label().to_owned(),
        }
    }

    pub fn is_multi(&self) -> bool {
        self.updates.len() > 1
    }

    /// Human-readable count label for coalesced notices (e.g. `2 updates`).
    pub fn count_label(&self) -> Option<String> {
        if self.updates.len() > 1 {
            return Some(format!("{} updates", self.updates.len()));
        }
        self.header_meta
            .as_deref()
            .filter(|m| {
                let low = m.to_ascii_lowercase();
                low.contains("update") || low.contains("drop") || low.contains("suppress")
            })
            .map(str::to_owned)
    }

    /// Compact inline title summary for the collapsed strip.
    pub fn display_title(&self) -> String {
        if self.updates.is_empty() {
            return truncate_chars(&self.summary, SUMMARY_MAX_CHARS);
        }
        if self.updates.len() == 1 {
            return self.updates[0].display_title();
        }
        let titles: Vec<String> = self
            .updates
            .iter()
            .take(3)
            .map(EventUpdate::display_title)
            .filter(|s| !s.is_empty())
            .collect();
        if titles.is_empty() {
            return truncate_chars(&self.summary, SUMMARY_MAX_CHARS);
        }
        let extra = self.updates.len().saturating_sub(titles.len());
        let joined = titles.join(", ");
        if extra > 0 {
            format!("{joined} +{extra} more")
        } else {
            joined
        }
    }

    /// Compact 1-line preview shown after the title/pill when space allows.
    pub fn display_preview(&self) -> Option<String> {
        if self.updates.len() == 1 {
            return self.updates[0].preview();
        }
        if self.updates.len() > 1 {
            return None;
        }
        self.preview.clone()
    }
}

/// Returns `true` when `text` is a daemon-injected wakeup notice rather than a normal user prompt.
#[allow(dead_code)]
pub fn is_system_notice(text: &str) -> bool {
    parse_system_notice(text).is_some()
}

/// Parses a daemon-injected wakeup notice (`[hrn-event ...]`, `[hrn-notify]`, `<task-notification>`).
///
/// Returns `None` for normal user messages, including prompts that mention `[hrn-event]` or
/// `[hrn-notify]` inside prose or quotes.
pub fn parse_system_notice(text: &str) -> Option<SystemNotice> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(notice) = parse_hrn_event(trimmed) {
        return Some(notice);
    }
    if let Some(notice) = parse_hrn_notify(trimmed) {
        return Some(notice);
    }
    if let Some(notice) = parse_task_notification(trimmed) {
        return Some(notice);
    }
    None
}

fn parse_hrn_event(text: &str) -> Option<SystemNotice> {
    let after_prefix = text.strip_prefix("[hrn-event ")?;
    let (header, rest) = after_prefix.split_once(']')?;
    let header = header.trim();
    let body = rest.trim();

    // Rate-limit variant: `[hrn-event rate-limit]` or `[hrn-event rate-limit | ...]`
    if let Some(rl_tail) = header.strip_prefix("rate-limit")
        && (rl_tail.is_empty() || rl_tail.starts_with('|') || rl_tail.starts_with(' '))
    {
        let meta = rl_tail
            .trim_start()
            .strip_prefix('|')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let summary = if !body.is_empty() {
            truncate_chars(first_nonempty_line(body), SUMMARY_MAX_CHARS)
        } else if let Some(m) = &meta {
            m.clone()
        } else {
            "Events rate-limited".to_owned()
        };
        let preview = if !body.is_empty() && meta.is_some() {
            meta.clone()
        } else {
            None
        };
        return Some(SystemNotice {
            kind: NoticeKind::RateLimit,
            event_id: None,
            header_meta: meta,
            updates: Vec::new(),
            summary,
            status_pill: Some(("rate-limit".to_owned(), NoticeTone::Warn)),
            preview,
            raw: text.to_owned(),
        });
    }

    // Standard digest variant: `[hrn-event #N | ...]` or `[hrn-event #N]` followed by kv fields.
    let after_hash = header.strip_prefix('#')?;
    let digits_len = after_hash
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits_len == 0 {
        return None;
    }
    let event_id: u64 = after_hash[..digits_len].parse().ok()?;
    let after_id = after_hash[digits_len..].trim_start();

    let (has_pipe, mut header_meta) = if let Some(pipe_rest) = after_id.strip_prefix('|') {
        let meta = pipe_rest.trim();
        (true, (!meta.is_empty()).then(|| meta.to_owned()))
    } else if after_id.is_empty() {
        (false, None)
    } else {
        // Reject malformed prose like `[hrn-event #1 is weird]`
        return None;
    };

    // Some daemon variants place `key=value` fields inside the header brackets after `|`.
    let effective_body = if body.is_empty()
        && let Some(meta) = header_meta.as_deref()
        && looks_like_kv_digest(meta)
    {
        let meta_owned = header_meta.take().unwrap_or_default();
        parse_event_updates(&meta_owned)
    } else {
        parse_event_updates(body)
    };

    // Without `|`, require at least one structured kv field so prose like
    // `[hrn-event #1] looks broken` stays a regular user message.
    if !has_pipe
        && !effective_body
            .iter()
            .any(EventUpdate::has_structured_fields)
    {
        return None;
    }

    let status_pill = aggregate_status_pill(&effective_body);
    let summary = if !effective_body.is_empty() {
        effective_body[0].display_title()
    } else if let Some(meta) = &header_meta {
        meta.clone()
    } else {
        format!("Event #{event_id}")
    };

    Some(SystemNotice {
        kind: NoticeKind::Event,
        event_id: Some(event_id),
        header_meta,
        updates: effective_body,
        summary,
        status_pill,
        preview: None,
        raw: text.to_owned(),
    })
}

fn parse_hrn_notify(text: &str) -> Option<SystemNotice> {
    let rest = text.strip_prefix("[hrn-notify]")?;
    if !rest.is_empty() && !rest.starts_with(['\n', '\r', ' ', '\t']) {
        return None;
    }
    let body = rest.trim();
    if body.is_empty() {
        return Some(SystemNotice {
            kind: NoticeKind::Notify,
            event_id: None,
            header_meta: None,
            updates: Vec::new(),
            summary: "Notification".to_owned(),
            status_pill: None,
            preview: None,
            raw: text.to_owned(),
        });
    }

    let mut updates = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed)
            .trim();
        if cleaned.is_empty() {
            continue;
        }
        if looks_like_kv_digest(cleaned) {
            updates.extend(parse_event_updates(cleaned));
        } else {
            let (tag_state, remainder) = strip_leading_state_tag(cleaned);
            updates.push(EventUpdate {
                state: tag_state,
                raw_line: remainder.to_owned(),
                ..EventUpdate::default()
            });
        }
    }

    let status_pill = aggregate_status_pill(&updates);
    let summary = updates
        .first()
        .map(EventUpdate::display_title)
        .unwrap_or_else(|| truncate_chars(first_nonempty_line(body), SUMMARY_MAX_CHARS));

    Some(SystemNotice {
        kind: NoticeKind::Notify,
        event_id: None,
        header_meta: None,
        updates,
        summary,
        status_pill,
        preview: None,
        raw: text.to_owned(),
    })
}

fn parse_task_notification(text: &str) -> Option<SystemNotice> {
    if !text.starts_with("<task-notification>") {
        return None;
    }
    let tag = |name: &str| {
        let open = format!("<{name}>");
        let close = format!("</{name}>");
        text.split_once(&open)
            .and_then(|(_, r)| r.split_once(&close))
            .map(|(v, _)| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let status = tag("status");
    let status_pill = status.as_deref().map(|s| normalize_state(s, None));
    let summary = tag("summary")
        .or_else(|| status.clone())
        .unwrap_or_else(|| "background task".to_owned());
    Some(SystemNotice {
        kind: NoticeKind::Task,
        event_id: None,
        header_meta: None,
        updates: Vec::new(),
        summary: truncate_chars(first_nonempty_line(&summary), SUMMARY_MAX_CHARS),
        status_pill,
        preview: None,
        raw: text.to_owned(),
    })
}

fn parse_event_updates(body: &str) -> Vec<EventUpdate> {
    let mut updates = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed)
            .trim();
        for seg in split_outside_quotes(cleaned, ';') {
            let seg = seg.trim();
            if seg.is_empty() {
                continue;
            }
            updates.push(parse_update_segment(seg));
        }
    }
    updates
}

fn parse_update_segment(seg: &str) -> EventUpdate {
    let mut out = EventUpdate {
        raw_line: seg.to_owned(),
        ..EventUpdate::default()
    };
    let bytes = seg.as_bytes();
    let mut i = 0;
    let mut parsed_any = false;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let key = &seg[key_start..i];
        if !key.is_empty() && i < bytes.len() && bytes[i] == b'=' && is_known_kv_key(key) {
            i += 1; // skip '='
            let (val, next) = read_value(seg, i);
            i = next;
            parsed_any = true;
            match key.to_ascii_lowercase().as_str() {
                "tab" | "tab_id" => out.tab = non_empty(val),
                "ws" | "workspace" => out.ws = non_empty(val),
                "driver" | "agent" => out.driver = non_empty(val),
                "title" | "name" => out.title = non_empty(val),
                "state" | "status" => out.state = non_empty(val),
                "msg" | "message" | "summary" | "text" => out.msg = non_empty(val),
                "exit" | "exit_code" => out.exit_code = non_empty(val),
                _ => {}
            }
        } else {
            // Skip unknown token (respecting quotes if any) to keep scanning safely.
            let (_, next) = read_value(seg, i);
            i = next.max(i + 1);
            // Advance to next whitespace if `i` stopped mid-token.
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
    }

    out.has_kv = parsed_any;
    out
}

fn is_known_kv_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "tab"
            | "tab_id"
            | "ws"
            | "workspace"
            | "driver"
            | "agent"
            | "title"
            | "name"
            | "state"
            | "status"
            | "msg"
            | "message"
            | "summary"
            | "text"
            | "exit"
            | "exit_code"
    )
}

fn looks_like_kv_digest(s: &str) -> bool {
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut token_start = 0usize;
    for (i, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '=' => {
                let key = s[token_start..i].trim();
                if is_known_kv_key(key) {
                    return true;
                }
                token_start = i + 1;
            }
            c if c.is_ascii_whitespace() || c == ';' => {
                token_start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    false
}

fn read_value(s: &str, start: usize) -> (String, usize) {
    let bytes = s.as_bytes();
    if start >= bytes.len() {
        return (String::new(), start);
    }
    let first = bytes[start];
    if first == b'"' || first == b'\'' {
        let quote = first as char;
        let mut out = String::new();
        let mut escaped = false;
        let mut chars = s[start + 1..].char_indices();
        for (rel, ch) in chars.by_ref() {
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                return (out, start + 1 + rel + ch.len_utf8());
            }
            out.push(ch);
        }
        return (out, s.len());
    }
    let mut end = start;
    while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
        end += 1;
    }
    (s[start..end].to_owned(), end)
}

fn split_outside_quotes(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
        } else if ch == sep {
            parts.push(&s[start..i]);
            start = i + ch.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts
}

fn strip_leading_state_tag(s: &str) -> (Option<String>, &str) {
    let Some(after) = s.strip_prefix('[') else {
        return (None, s);
    };
    let Some((tag, rest)) = after.split_once(']') else {
        return (None, s);
    };
    let tag_low = tag.trim().to_ascii_lowercase();
    let known = matches!(
        tag_low.as_str(),
        "done"
            | "completed"
            | "complete"
            | "finished"
            | "ok"
            | "idle"
            | "waiting"
            | "waiting_input"
            | "waiting-input"
            | "approval"
            | "blocked"
            | "error"
            | "err"
            | "failed"
            | "fail"
            | "exited"
            | "running"
            | "working"
            | "cancelled"
            | "canceled"
            | "rate-limit"
            | "rate_limit"
    );
    if known {
        (Some(tag_low), rest.trim())
    } else {
        (None, s)
    }
}

fn aggregate_status_pill(updates: &[EventUpdate]) -> Option<(String, NoticeTone)> {
    if updates.is_empty() {
        return None;
    }
    if updates.len() == 1 {
        return updates[0].status_pill();
    }
    let pills: Vec<(String, NoticeTone)> = updates
        .iter()
        .filter_map(EventUpdate::status_pill)
        .collect();
    if pills.is_empty() {
        return None;
    }
    // Prefer the highest-severity tone; if all share the same label, keep it clean.
    let first_label = &pills[0].0;
    if pills.iter().all(|(l, _)| l == first_label) {
        return Some(pills[0].clone());
    }
    pills.into_iter().max_by_key(|(_, tone)| *tone)
}

/// Maps raw daemon state strings to a clean short pill label and semantic tone.
pub fn normalize_state(raw: &str, exit_code: Option<&str>) -> (String, NoticeTone) {
    let clean = raw.trim().to_ascii_lowercase();
    let trimmed_code = exit_code.map(str::trim).filter(|s| !s.is_empty());

    // Handle forms like `exited(1)`, `exited 1`, or `exit_1`.
    let parsed_code = trimmed_code.or_else(|| {
        clean
            .strip_prefix("exited ")
            .or_else(|| clean.strip_prefix("exit "))
            .or_else(|| clean.strip_prefix("exit_"))
            .or_else(|| {
                clean
                    .strip_prefix("exited(")
                    .and_then(|r| r.strip_suffix(')'))
            })
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
    });

    match clean.as_str() {
        "done" | "completed" | "complete" | "finished" | "ok" | "success" | "succeeded" => {
            ("done".to_owned(), NoticeTone::Ok)
        }
        "idle" | "ready" => ("idle".to_owned(), NoticeTone::Ok),
        "waiting" | "waiting_input" | "waiting-input" | "waiting_for_input" | "needs_input"
        | "needs-input" | "approval" | "blocked" | "paused" | "attention" => {
            ("waiting".to_owned(), NoticeTone::Warn)
        }
        "rate-limit" | "rate_limit" | "throttled" | "suppressed" => {
            ("rate-limit".to_owned(), NoticeTone::Warn)
        }
        "error" | "err" | "failed" | "fail" | "crashed" | "crash" | "timeout" | "timed_out" => {
            ("error".to_owned(), NoticeTone::Error)
        }
        "running" | "working" | "active" | "starting" | "started" => {
            ("working".to_owned(), NoticeTone::Neutral)
        }
        "cancelled" | "canceled" | "aborted" => ("cancelled".to_owned(), NoticeTone::Neutral),
        s if s == "exited"
            || s == "exit"
            || s == "stopped"
            || s == "closed"
            || s == "terminated"
            || s.starts_with("exited ")
            || s.starts_with("exited(")
            || s.starts_with("exit ")
            || s.starts_with("exit_") =>
        {
            if let Some(code) = parsed_code {
                if code == "0" {
                    ("exited".to_owned(), NoticeTone::Neutral)
                } else {
                    (format!("exited {code}"), NoticeTone::Error)
                }
            } else {
                ("exited".to_owned(), NoticeTone::Neutral)
            }
        }
        _ => (truncate_chars(&clean, 20), NoticeTone::Neutral),
    }
}

fn infer_status_from_text(line: &str) -> Option<(String, NoticeTone)> {
    let low = line.to_ascii_lowercase();
    let words: Vec<&str> = low
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|w| !w.is_empty())
        .collect();
    let last = words.last().copied()?;
    let prev = words.len().checked_sub(2).map(|i| words[i]);
    if matches!(prev, Some("not" | "no" | "never" | "without")) {
        return None;
    }
    match last {
        "done" | "finished" | "completed" | "complete" => Some(("done".to_owned(), NoticeTone::Ok)),
        "failed" | "error" | "crashed" => Some(("error".to_owned(), NoticeTone::Error)),
        "exited" => Some(("exited".to_owned(), NoticeTone::Neutral)),
        "waiting" | "waiting_input" | "blocked" => Some(("waiting".to_owned(), NoticeTone::Warn)),
        _ => None,
    }
}

fn non_empty(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn first_nonempty_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}\u{2026}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_hrn_event_digest() {
        let raw = r#"[hrn-event #1 | 1 update] tab=t_42 ws=hrn-desk driver=claude title="Fix build" state=done msg="cargo test passed (142 tests)""#;
        let notice = parse_system_notice(raw).expect("should parse event");
        assert_eq!(notice.kind, NoticeKind::Event);
        assert_eq!(notice.event_id, Some(1));
        assert_eq!(notice.tag_label(), "event #1");
        assert_eq!(notice.header_meta.as_deref(), Some("1 update"));
        assert_eq!(notice.updates.len(), 1);
        assert!(!notice.is_multi());

        let u = &notice.updates[0];
        assert_eq!(u.tab.as_deref(), Some("t_42"));
        assert_eq!(u.ws.as_deref(), Some("hrn-desk"));
        assert_eq!(u.driver.as_deref(), Some("claude"));
        assert_eq!(u.title.as_deref(), Some("Fix build"));
        assert_eq!(u.state.as_deref(), Some("done"));
        assert_eq!(u.msg.as_deref(), Some("cargo test passed (142 tests)"));
        assert_eq!(
            u.meta_line().as_deref(),
            Some("t_42 \u{00B7} hrn-desk \u{00B7} claude")
        );

        assert_eq!(notice.display_title(), "Fix build");
        assert_eq!(
            notice.status_pill,
            Some(("done".to_owned(), NoticeTone::Ok))
        );
        assert_eq!(notice.overall_tone(), NoticeTone::Ok);
        assert_eq!(
            notice.display_preview().as_deref(),
            Some("cargo test passed (142 tests)")
        );
        assert_eq!(notice.raw, raw);
    }

    #[test]
    fn parses_escaped_quotes_and_semicolon_inside_quoted_msg() {
        let raw = r#"[hrn-event #9 | 1 update] tab=t_9 ws=api driver=codex title="Deploy \"prod\"" state=error msg="exit 1; connection reset""#;
        let notice = parse_system_notice(raw).expect("should parse event");
        assert_eq!(notice.updates.len(), 1);
        let u = &notice.updates[0];
        assert_eq!(u.title.as_deref(), Some(r#"Deploy "prod""#));
        assert_eq!(u.msg.as_deref(), Some("exit 1; connection reset"));
        assert_eq!(
            notice.status_pill,
            Some(("error".to_owned(), NoticeTone::Error))
        );
    }

    #[test]
    fn parses_multi_update_coalesced_event() {
        let raw = r#"[hrn-event #2 | 2 updates] tab=t1 ws=core driver=claude title="Parser" state=done msg="all green"; tab=t2 ws=app driver=agy title="UI Check" state=waiting_input msg="needs approval""#;
        let notice = parse_system_notice(raw).expect("should parse multi-update event");
        assert_eq!(notice.kind, NoticeKind::Event);
        assert_eq!(notice.event_id, Some(2));
        assert!(notice.is_multi());
        assert_eq!(notice.updates.len(), 2);
        assert_eq!(notice.count_label().as_deref(), Some("2 updates"));
        assert_eq!(notice.display_title(), "Parser, UI Check");
        // Highest severity tone wins (Warn > Ok)
        assert_eq!(
            notice.status_pill,
            Some(("waiting".to_owned(), NoticeTone::Warn))
        );
        assert_eq!(notice.overall_tone(), NoticeTone::Warn);
        assert_eq!(notice.display_preview(), None);

        assert_eq!(
            notice.updates[0].status_pill(),
            Some(("done".to_owned(), NoticeTone::Ok))
        );
        assert_eq!(
            notice.updates[1].status_pill(),
            Some(("waiting".to_owned(), NoticeTone::Warn))
        );
    }

    #[test]
    fn parses_three_plus_updates_and_exited_with_code() {
        let raw = r#"[hrn-event #5 | 4 updates] tab=t1 title="Build" state=done; tab=t2 title="Lint" state=exited exit_code=2; tab=t3 title="Docs" state=exited exit_code=0; tab=t4 title="Bench" state=working"#;
        let notice = parse_system_notice(raw).expect("should parse event");
        assert_eq!(notice.updates.len(), 4);
        assert_eq!(notice.display_title(), "Build, Lint, Docs +1 more");
        assert_eq!(
            notice.status_pill,
            Some(("exited 2".to_owned(), NoticeTone::Error))
        );
        assert_eq!(
            notice.updates[2].status_pill(),
            Some(("exited".to_owned(), NoticeTone::Neutral))
        );
    }

    #[test]
    fn parses_kv_fields_inside_brackets_and_newline_body() {
        let inside = r#"[hrn-event #7 | tab=t7 ws=x title="Inline" state=waiting msg="confirm"]"#;
        let n1 = parse_system_notice(inside).expect("inline bracket fields");
        assert_eq!(n1.event_id, Some(7));
        assert_eq!(n1.header_meta, None);
        assert_eq!(n1.display_title(), "Inline");
        assert_eq!(
            n1.status_pill,
            Some(("waiting".to_owned(), NoticeTone::Warn))
        );

        let multiline = "[hrn-event #8 | 2 updates]\n- tab=t1 title=\"A\" state=done\n- tab=t2 title=\"B\" state=error";
        let n2 = parse_system_notice(multiline).expect("multiline event");
        assert_eq!(n2.updates.len(), 2);
        assert_eq!(n2.display_title(), "A, B");
        assert_eq!(n2.overall_tone(), NoticeTone::Error);
    }

    #[test]
    fn parses_rate_limit_notices() {
        let bare = "[hrn-event rate-limit]";
        let n1 = parse_system_notice(bare).expect("bare rate-limit");
        assert_eq!(n1.kind, NoticeKind::RateLimit);
        assert_eq!(n1.tag_label(), "rate-limit");
        assert_eq!(
            n1.status_pill,
            Some(("rate-limit".to_owned(), NoticeTone::Warn))
        );
        assert_eq!(n1.display_title(), "Events rate-limited");

        let detail = "[hrn-event rate-limit] 5 events suppressed in last 30s";
        let n2 = parse_system_notice(detail).expect("rate-limit with body");
        assert_eq!(n2.display_title(), "5 events suppressed in last 30s");

        let piped = "[hrn-event rate-limit | 3 dropped] coalesced burst";
        let n3 = parse_system_notice(piped).expect("rate-limit with pipe");
        assert_eq!(n3.count_label().as_deref(), Some("3 dropped"));
        assert_eq!(n3.display_title(), "coalesced burst");
    }

    #[test]
    fn parses_legacy_hrn_notify_variants() {
        let single = "[hrn-notify]\n- background task done";
        let n1 = parse_system_notice(single).expect("legacy notify");
        assert_eq!(n1.kind, NoticeKind::Notify);
        assert_eq!(n1.display_title(), "background task done");
        assert_eq!(n1.status_pill, Some(("done".to_owned(), NoticeTone::Ok)));

        let multi = "[hrn-notify]\n- [done] Fix login\n- [error] Run clippy";
        let n2 = parse_system_notice(multi).expect("multi legacy notify");
        assert_eq!(n2.updates.len(), 2);
        assert_eq!(n2.display_title(), "Fix login, Run clippy");
        assert_eq!(
            n2.status_pill,
            Some(("error".to_owned(), NoticeTone::Error))
        );

        let negated = "[hrn-notify]\n- build not done";
        let n3 = parse_system_notice(negated).expect("negated notify");
        assert_eq!(n3.status_pill, None);

        let inline = "[hrn-notify] Worker finished";
        let n4 = parse_system_notice(inline).expect("inline notify");
        assert_eq!(n4.display_title(), "Worker finished");
        assert_eq!(n4.status_pill, Some(("done".to_owned(), NoticeTone::Ok)));
    }

    #[test]
    fn parses_task_notification_envelope() {
        let raw = "<task-notification><summary>cargo test finished</summary><status>completed</status></task-notification>";
        let n = parse_system_notice(raw).expect("task notification");
        assert_eq!(n.kind, NoticeKind::Task);
        assert_eq!(n.display_title(), "cargo test finished");
        assert_eq!(n.status_pill, Some(("done".to_owned(), NoticeTone::Ok)));
    }

    #[test]
    fn rejects_normal_user_messages_mentioning_event_tags() {
        let cases = [
            "Can you fix how [hrn-event #1 | 1 update] renders?",
            "\"[hrn-event #1 | 1 update]\" is breaking the UI",
            "`[hrn-event #2 | 2 updates]` shows up as a huge bubble",
            "[hrn-event] is mentioned in the docs",
            "[hrn-event #1] looks broken in the feed",
            "[hrn-event #1 is weird] please check",
            "[hrn-event rate-limiter] hit a bug",
            "Please ignore [hrn-notify] mentions in user prose",
            "[hrn-notify]s should be compacted",
            "Just a normal question about Rust lifetimes.",
            "",
            "   ",
        ];
        for case in cases {
            assert!(
                parse_system_notice(case).is_none(),
                "false positive on normal user message: {case:?}"
            );
        }
    }

    #[test]
    fn normalizes_state_labels_and_tones() {
        assert_eq!(
            normalize_state("done", None),
            ("done".into(), NoticeTone::Ok)
        );
        assert_eq!(
            normalize_state("waiting_input", None),
            ("waiting".into(), NoticeTone::Warn)
        );
        assert_eq!(
            normalize_state("failed", None),
            ("error".into(), NoticeTone::Error)
        );
        assert_eq!(
            normalize_state("exited", Some("0")),
            ("exited".into(), NoticeTone::Neutral)
        );
        assert_eq!(
            normalize_state("exited", Some("137")),
            ("exited 137".into(), NoticeTone::Error)
        );
        assert_eq!(
            normalize_state("exit_1", None),
            ("exited 1".into(), NoticeTone::Error)
        );
        assert_eq!(
            normalize_state("exited(0)", None),
            ("exited".into(), NoticeTone::Neutral)
        );
        assert_eq!(
            normalize_state("running", None),
            ("working".into(), NoticeTone::Neutral)
        );
        assert_eq!(
            normalize_state("custom_state", None),
            ("custom_state".into(), NoticeTone::Neutral)
        );
    }
}
