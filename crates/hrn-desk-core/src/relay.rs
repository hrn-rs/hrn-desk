//! Client contract, JSON models, and pure state machine for `hrn relay` drafts inbox.
//!
//! Communicates with the local `hrn` CLI (`hrn relay drafts|approve|edit|reject --json`) so
//! `hrn-desk` never touches `relay.db` directly and always honors the engine's DLP redaction and
//! atomic CAS invariants. Every subprocess call is intended to run off the UI thread.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

/// Lifecycle state of an `assisted`-mode outbox draft in `hrn relay`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftStatus {
    Pending,
    Sending,
    Sent,
    Rejected,
    Failed,
    #[serde(other)]
    Unknown,
}

impl DraftStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Wire representation of one draft returned by `hrn relay drafts|approve|edit|reject --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayDraft {
    pub id: String,
    pub source_id: String,
    #[serde(default)]
    pub event_id: String,
    pub thread_id: String,
    #[serde(default)]
    pub reply_to_message_id: Option<String>,
    pub target_tab: String,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub skill_used: Option<String>,
    #[serde(default)]
    pub prompt_digest: String,
    pub answer: String,
    #[serde(default)]
    pub redacted: bool,
    pub status: DraftStatus,
    #[serde(default)]
    pub posted_message_id: Option<String>,
    #[serde(default)]
    pub reject_reason: Option<String>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub decided_at_ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Errors produced by [`RelayClient`] or JSON parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayError {
    /// The `hrn` binary is missing or could not be spawned.
    MissingBinary(String),
    /// The `hrn` binary predates the `hrn relay` subcommand family.
    Unsupported(String),
    /// `hrn relay` exited with a non-zero status.
    Command(String),
    /// Unexpected JSON payload from `hrn relay`.
    Decode(String),
}

impl RelayError {
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }
}

impl fmt::Display for RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingBinary(msg)
            | Self::Unsupported(msg)
            | Self::Command(msg)
            | Self::Decode(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RelayError {}

/// CLI argument list for `hrn relay drafts [--all] --json`.
#[must_use]
pub fn drafts_args(include_all: bool) -> Vec<String> {
    let mut args = vec!["relay".to_owned(), "drafts".to_owned()];
    if include_all {
        args.push("--all".to_owned());
    }
    args.push("--json".to_owned());
    args
}

/// CLI argument list for `hrn relay approve <id> --json`.
#[must_use]
pub fn approve_args(id: &str) -> Vec<String> {
    vec![
        "relay".to_owned(),
        "approve".to_owned(),
        id.to_owned(),
        "--json".to_owned(),
    ]
}

/// CLI argument list for `hrn relay reject <id> [--reason <reason>] --json`.
#[must_use]
pub fn reject_args(id: &str, reason: Option<&str>) -> Vec<String> {
    let mut args = vec!["relay".to_owned(), "reject".to_owned(), id.to_owned()];
    if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--reason".to_owned());
        args.push(r.to_owned());
    }
    args.push("--json".to_owned());
    args
}

/// CLI argument list for `hrn relay edit <id> --stdin --json`.
///
/// The replacement answer is sent over stdin so multiline edits never hit argv quoting issues or
/// expose draft contents via process arguments.
#[must_use]
pub fn edit_args(id: &str) -> Vec<String> {
    vec![
        "relay".to_owned(),
        "edit".to_owned(),
        id.to_owned(),
        "--stdin".to_owned(),
        "--json".to_owned(),
    ]
}

/// Parse the JSON array printed by `hrn relay drafts --json`.
pub fn parse_drafts_json(raw: &str) -> Result<Vec<RelayDraft>, RelayError> {
    serde_json::from_str(raw.trim())
        .map_err(|e| RelayError::Decode(format!("invalid drafts JSON: {e}")))
}

/// Parse a single draft JSON object printed by `hrn relay approve|edit|reject --json`.
pub fn parse_draft_json(raw: &str) -> Result<RelayDraft, RelayError> {
    serde_json::from_str(raw.trim())
        .map_err(|e| RelayError::Decode(format!("invalid draft JSON: {e}")))
}

/// Produce a compact single-line preview safe to truncate on UTF-8 char boundaries.
#[must_use]
pub fn preview_text(answer: &str, max_chars: usize) -> String {
    let collapsed = answer.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 {
        return String::new();
    }
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let cut: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    format!("{cut}\u{2026}")
}

/// Classify a non-zero exit message to detect older `hrn` binaries without `hrn relay`.
fn classify_stderr(stderr: &str, stdout: &str, status: Option<i32>) -> RelayError {
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else if !stdout.trim().is_empty() {
        stdout.trim()
    } else {
        "command failed with no output"
    };
    let lower = detail.to_ascii_lowercase();
    if lower.contains("unrecognized subcommand 'relay'")
        || lower.contains("unknown subcommand 'relay'")
        || lower.contains("unrecognized subcommand 'edit'")
        || lower.contains("404")
        || (lower.contains("relay") && lower.contains("not found"))
    {
        return RelayError::Unsupported(detail.to_owned());
    }
    let prefix = status.map_or_else(String::new, |c| format!("exit {c}: "));
    RelayError::Command(format!("{prefix}{detail}"))
}

/// Synchronous subprocess client wrapping the local `hrn` binary.
#[derive(Clone, Debug)]
pub struct RelayClient {
    binary: PathBuf,
    config_path: Option<PathBuf>,
}

impl RelayClient {
    #[must_use]
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            config_path: None,
        }
    }

    #[must_use]
    pub fn with_config(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    #[must_use]
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// List pending drafts (or all drafts when `include_all` is `true`).
    pub fn list_drafts(&self, include_all: bool) -> Result<Vec<RelayDraft>, RelayError> {
        let out = self.run(&drafts_args(include_all), None)?;
        parse_drafts_json(&out)
    }

    /// Atomically approve and publish one pending draft.
    pub fn approve(&self, id: &str) -> Result<RelayDraft, RelayError> {
        let out = self.run(&approve_args(id), None)?;
        parse_draft_json(&out)
    }

    /// Reject one pending draft with an optional reason.
    pub fn reject(&self, id: &str, reason: Option<&str>) -> Result<RelayDraft, RelayError> {
        let out = self.run(&reject_args(id, reason), None)?;
        parse_draft_json(&out)
    }

    /// Edit the response text of one pending draft (DLP redaction runs inside `hrn`).
    pub fn edit(&self, id: &str, new_answer: &str) -> Result<RelayDraft, RelayError> {
        let out = self.run(&edit_args(id), Some(new_answer))?;
        parse_draft_json(&out)
    }

    fn run(&self, args: &[String], stdin_body: Option<&str>) -> Result<String, RelayError> {
        let mut cmd = Command::new(&self.binary);
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin_body.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        if let Some(cfg) = &self.config_path {
            cmd.arg("--relay-config").arg(cfg);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| {
            RelayError::MissingBinary(format!("spawn `{}`: {e}", self.binary.display()))
        })?;
        if let Some(body) = stdin_body
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin
                .write_all(body.as_bytes())
                .map_err(|e| RelayError::Command(format!("write stdin: {e}")))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| RelayError::Command(format!("wait for hrn relay: {e}")))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() {
            return Err(classify_stderr(&stderr, &stdout, output.status.code()));
        }
        Ok(stdout)
    }
}

/// Pure UI state model for the Relay Drafts Inbox pill & expandable popover.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelayInboxState {
    pub open: bool,
    pub loading: bool,
    pub drafts: Vec<RelayDraft>,
    pub busy_draft: Option<String>,
    pub editing_draft: Option<String>,
    pub error: Option<String>,
    pub unsupported: bool,
    pub last_refresh_ms: Option<u64>,
}

impl RelayInboxState {
    /// Count of drafts awaiting human approval.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.drafts
            .iter()
            .filter(|d| d.status == DraftStatus::Pending)
            .count()
    }

    /// Compact monochrome label for the titlebar pill.
    #[must_use]
    pub fn pill_label(&self) -> String {
        let pending = self.pending_count();
        if pending > 0 {
            format!("{pending} relay")
        } else {
            "relay".to_owned()
        }
    }

    /// Toggle the popover open/closed; closes any active inline edit on collapse.
    pub fn toggle_open(&mut self) {
        self.open = !self.open;
        if !self.open {
            self.editing_draft = None;
        }
    }

    /// Begin a background list refresh.
    pub fn begin_refresh(&mut self) {
        self.loading = true;
    }

    /// Apply the result of a background `list_drafts(false)` refresh.
    pub fn apply_refresh(&mut self, result: Result<Vec<RelayDraft>, RelayError>, now_ms: u64) {
        self.loading = false;
        self.last_refresh_ms = Some(now_ms);
        match result {
            Ok(drafts) => {
                self.drafts = drafts
                    .into_iter()
                    .filter(|d| d.status == DraftStatus::Pending)
                    .collect();
                self.error = None;
                self.unsupported = false;
                if let Some(editing) = self.editing_draft.as_deref()
                    && !self.drafts.iter().any(|d| d.id == editing)
                {
                    self.editing_draft = None;
                }
            }
            Err(err) => {
                self.unsupported = err.is_unsupported();
                self.error = Some(err.to_string());
            }
        }
    }

    /// Guard and mark `draft_id` as busy so double-clicks cannot race.
    pub fn begin_action(&mut self, draft_id: &str) -> bool {
        if self.busy_draft.is_some() {
            return false;
        }
        self.busy_draft = Some(draft_id.to_owned());
        self.error = None;
        true
    }

    /// Apply a completed approve/reject/edit action returning the updated draft.
    pub fn apply_action_ok(&mut self, updated: RelayDraft) {
        self.busy_draft = None;
        self.error = None;
        self.unsupported = false;
        if updated.status == DraftStatus::Pending {
            if self.editing_draft.as_deref() == Some(updated.id.as_str()) {
                self.editing_draft = None;
            }
            if let Some(slot) = self.drafts.iter_mut().find(|d| d.id == updated.id) {
                *slot = updated;
            } else {
                self.drafts.insert(0, updated);
            }
        } else {
            self.drafts.retain(|d| d.id != updated.id);
            if self.editing_draft.as_deref() == Some(updated.id.as_str()) {
                self.editing_draft = None;
            }
        }
    }

    /// Record a failed approve/reject/edit action.
    pub fn apply_action_err(&mut self, err: RelayError) {
        self.busy_draft = None;
        self.unsupported = err.is_unsupported();
        self.error = Some(err.to_string());
    }

    /// Open inline editing for `draft_id`.
    pub fn start_edit(&mut self, draft_id: &str) {
        if self.busy_draft.is_none() && self.drafts.iter().any(|d| d.id == draft_id) {
            self.editing_draft = Some(draft_id.to_owned());
            self.error = None;
        }
    }

    /// Close inline editing without saving.
    pub fn cancel_edit(&mut self) {
        self.editing_draft = None;
    }

    /// Synthetic state for `--mock` mode (`HRN_DESK_MOCK_RELAY=drafts|empty|error`).
    #[must_use]
    pub fn mock(scenario: &str, now_ms: u64) -> Self {
        let mut state = Self {
            last_refresh_ms: Some(now_ms),
            ..Self::default()
        };
        match scenario {
            "empty" => {}
            "error" => {
                state.error =
                    Some("exit 1: relay config not found at ~/.harness/relay.toml".to_owned());
            }
            "unsupported" => {
                state.unsupported = true;
                state.error = Some("unrecognized subcommand 'relay'".to_owned());
            }
            _ => {
                state.drafts = vec![
                    RelayDraft {
                        id: "drf_a1b2c3".to_owned(),
                        source_id: "keel-work".to_owned(),
                        event_id: "ev_101".to_owned(),
                        thread_id: "issue-42".to_owned(),
                        reply_to_message_id: Some("msg_9".to_owned()),
                        target_tab: "tab_1".to_owned(),
                        workspace_id: Some("ws_work".to_owned()),
                        provider: "gemini-helium-medium".to_owned(),
                        skill_used: Some("db-review".to_owned()),
                        prompt_digest: "Tab #1 auth-migration".to_owned(),
                        answer: "Migration 004_auth.sql passed rollback checks. Token sample: [REDACTED:ANTHROPIC_KEY].".to_owned(),
                        redacted: true,
                        status: DraftStatus::Pending,
                        posted_message_id: None,
                        reject_reason: None,
                        created_at_ms: now_ms.saturating_sub(180_000),
                        decided_at_ms: None,
                        error: None,
                    },
                    RelayDraft {
                        id: "drf_d4e5f6".to_owned(),
                        source_id: "team-chat".to_owned(),
                        event_id: "ev_102".to_owned(),
                        thread_id: "thread-7".to_owned(),
                        reply_to_message_id: Some("msg_12".to_owned()),
                        target_tab: "tab_2".to_owned(),
                        workspace_id: Some("ws_core".to_owned()),
                        provider: "gemini-helium-medium".to_owned(),
                        skill_used: None,
                        prompt_digest: "Tab #2 ui-polish".to_owned(),
                        answer: "Tests are green after switching the pill poll to off_thread.".to_owned(),
                        redacted: false,
                        status: DraftStatus::Pending,
                        posted_message_id: None,
                        reject_reason: None,
                        created_at_ms: now_ms.saturating_sub(42_000),
                        decided_at_ms: None,
                        error: None,
                    },
                ];
            }
        }
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_draft(id: &str, status: DraftStatus, answer: &str) -> RelayDraft {
        RelayDraft {
            id: id.to_owned(),
            source_id: "keel-work".to_owned(),
            event_id: "ev_1".to_owned(),
            thread_id: "issue-9".to_owned(),
            reply_to_message_id: Some("msg_1".to_owned()),
            target_tab: "tab_1".to_owned(),
            workspace_id: Some("ws_work".to_owned()),
            provider: "gemini-helium-medium".to_owned(),
            skill_used: None,
            prompt_digest: "digest".to_owned(),
            answer: answer.to_owned(),
            redacted: false,
            status,
            posted_message_id: None,
            reject_reason: None,
            created_at_ms: 1000,
            decided_at_ms: None,
            error: None,
        }
    }

    #[test]
    fn cli_args_match_hrn_relay_contract() {
        assert_eq!(drafts_args(false), vec!["relay", "drafts", "--json"]);
        assert_eq!(
            drafts_args(true),
            vec!["relay", "drafts", "--all", "--json"]
        );
        assert_eq!(
            approve_args("drf_1"),
            vec!["relay", "approve", "drf_1", "--json"]
        );
        assert_eq!(
            reject_args("drf_1", None),
            vec!["relay", "reject", "drf_1", "--json"]
        );
        assert_eq!(
            reject_args("drf_1", Some("  stale  ")),
            vec!["relay", "reject", "drf_1", "--reason", "stale", "--json"]
        );
        assert_eq!(
            edit_args("drf_1"),
            vec!["relay", "edit", "drf_1", "--stdin", "--json"]
        );
    }

    #[test]
    fn parse_drafts_handles_optional_fields_unknown_status_and_errors() {
        let raw = r#"[
            {
                "id": "drf_1",
                "source_id": "keel",
                "thread_id": "t1",
                "target_tab": "tab_1",
                "answer": "All good [REDACTED:ANTHROPIC_KEY]",
                "redacted": true,
                "status": "pending"
            },
            {
                "id": "drf_2",
                "source_id": "keel",
                "thread_id": "t2",
                "target_tab": "tab_2",
                "answer": "future",
                "status": "queued_later"
            }
        ]"#;
        let parsed = parse_drafts_json(raw).expect("valid drafts JSON");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].status, DraftStatus::Pending);
        assert!(parsed[0].redacted);
        assert_eq!(parsed[1].status, DraftStatus::Unknown);
        assert!(parse_drafts_json("not json").is_err());
        assert!(parse_draft_json("{}").is_err());
    }

    #[test]
    fn preview_text_collapses_whitespace_and_truncates_utf8_safely() {
        assert_eq!(preview_text("  hello \n\t world  ", 32), "hello world");
        assert_eq!(preview_text("привет   мир", 7), "привет\u{2026}");
        assert_eq!(preview_text("abc", 0), "");
    }

    #[test]
    fn state_transitions_refresh_edit_approve_reject_and_double_click_guard() {
        let mut st = RelayInboxState::default();
        assert_eq!(st.pill_label(), "relay");
        st.begin_refresh();
        assert!(st.loading);

        let d1 = sample_draft("drf_1", DraftStatus::Pending, "first");
        let d2 = sample_draft("drf_2", DraftStatus::Sent, "already sent");
        st.apply_refresh(Ok(vec![d1.clone(), d2]), 5000);
        assert!(!st.loading);
        assert_eq!(st.pending_count(), 1);
        assert_eq!(st.pill_label(), "1 relay");
        assert_eq!(st.last_refresh_ms, Some(5000));

        // Double-click guard.
        assert!(st.begin_action("drf_1"));
        assert!(!st.begin_action("drf_1"));

        // Edit keeps draft pending and updates answer + redacted flag.
        let mut edited = d1.clone();
        edited.answer = "updated [REDACTED:KEY]".to_owned();
        edited.redacted = true;
        st.editing_draft = Some("drf_1".to_owned());
        st.apply_action_ok(edited);
        assert!(st.busy_draft.is_none());
        assert!(st.editing_draft.is_none());
        assert_eq!(st.pending_count(), 1);
        assert!(st.drafts[0].redacted);
        assert_eq!(st.drafts[0].answer, "updated [REDACTED:KEY]");

        // Approve removes draft from pending inbox.
        assert!(st.begin_action("drf_1"));
        let mut sent = st.drafts[0].clone();
        sent.status = DraftStatus::Sent;
        st.apply_action_ok(sent);
        assert_eq!(st.pending_count(), 0);
        assert_eq!(st.pill_label(), "relay");

        // Unsupported error sets flag cleanly.
        st.apply_refresh(
            Err(classify_stderr(
                "error: unrecognized subcommand 'relay'",
                "",
                Some(2),
            )),
            6000,
        );
        assert!(st.unsupported);
        assert!(st.error.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn client_executes_drafts_approve_edit_stdin_and_reject() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("hrn-desk-relay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let script = dir.join("fake-hrn.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
cmd="$2"
if [ "$cmd" = "drafts" ]; then
  echo '[{"id":"drf_1","source_id":"keel","thread_id":"t1","target_tab":"tab_1","answer":"hi","redacted":false,"status":"pending"}]'
elif [ "$cmd" = "edit" ]; then
  body="$(cat)"
  printf '{"id":"drf_1","source_id":"keel","thread_id":"t1","target_tab":"tab_1","answer":"%s","redacted":true,"status":"pending"}\n' "$body"
elif [ "$cmd" = "approve" ]; then
  echo '{"id":"drf_1","source_id":"keel","thread_id":"t1","target_tab":"tab_1","answer":"ok","redacted":true,"status":"sent","posted_message_id":"m9"}'
elif [ "$cmd" = "reject" ]; then
  echo '{"id":"drf_1","source_id":"keel","thread_id":"t1","target_tab":"tab_1","answer":"ok","redacted":false,"status":"rejected"}'
else
  echo "error: unrecognized subcommand 'relay'" >&2
  exit 2
fi
"#,
        )
        .expect("write script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");

        let client = RelayClient::new(&script);
        let listed = client.list_drafts(false).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "drf_1");

        let edited = client.edit("drf_1", "edited body").expect("edit");
        assert_eq!(edited.answer, "edited body");
        assert!(edited.redacted);

        let approved = client.approve("drf_1").expect("approve");
        assert_eq!(approved.status, DraftStatus::Sent);
        assert_eq!(approved.posted_message_id.as_deref(), Some("m9"));

        let rejected = client.reject("drf_1", Some("no")).expect("reject");
        assert_eq!(rejected.status, DraftStatus::Rejected);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
