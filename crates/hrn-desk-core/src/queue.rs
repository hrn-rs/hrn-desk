//! Prompts typed while a tab is busy. A daemon with `prompt_queue` queues them itself for
//! structured tabs, and the desk only shows and steers that queue. For PTY tabs, and on older
//! daemons where a prompt posted to a working structured tab starts a second turn over the
//! first, the desk holds them and posts each one when its tab goes idle. Steering interrupts
//! the turn first.

use crate::ops::{MuxOp, interrupt_op, is_busy};
use crate::protocol::{
    AgentDriverKind, CAP_PROMPT_QUEUE, DaemonCaps, QueuedPromptDto, TabDto, TabStatus, TabTransport,
};

/// After a PTY steer the CLI takes the text as type-ahead even if the tab never reports idle.
pub const PTY_STEER_GRACE_MS: u64 = 1_500;
/// A sent prompt whose turn never shows up (no event stream for that tab) leaves after this.
pub const SENT_TTL_MS: u64 = 20_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueState {
    Waiting,
    /// Interrupt requested at `since_ms`; posted once the tab is idle.
    Steering {
        since_ms: u64,
    },
    Sending,
    /// Accepted by the daemon at `at_ms`; waiting for its `turn_start`.
    Sent {
        at_ms: u64,
    },
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPrompt {
    /// Doubles as the `client_msg_id` the daemon echoes on `turn_start`.
    pub id: String,
    pub tab_id: String,
    pub text: String,
    pub notify_tab_id: Option<String>,
    pub state: QueueState,
}

impl QueuedPrompt {
    pub fn cancellable(&self) -> bool {
        matches!(
            self.state,
            QueueState::Waiting | QueueState::Steering { .. } | QueueState::Failed(_)
        )
    }
}

#[derive(Debug, Default)]
pub struct PromptQueue {
    items: Vec<QueuedPrompt>,
    next: u64,
}

impl PromptQueue {
    pub fn push(
        &mut self,
        tab_id: &str,
        text: &str,
        notify_tab_id: Option<String>,
        now_ms: u64,
    ) -> String {
        self.next += 1;
        let id = format!("desk-q-{now_ms}-{}", self.next);
        self.items.push(QueuedPrompt {
            id: id.clone(),
            tab_id: tab_id.to_owned(),
            text: text.to_owned(),
            notify_tab_id,
            state: QueueState::Waiting,
        });
        id
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&QueuedPrompt> {
        self.items.iter().find(|p| p.id == id)
    }

    pub fn for_tab<'a>(&'a self, tab_id: &'a str) -> impl Iterator<Item = &'a QueuedPrompt> {
        self.items.iter().filter(move |p| p.tab_id == tab_id)
    }

    pub fn tabs(&self) -> Vec<String> {
        let mut tabs: Vec<String> = self.items.iter().map(|p| p.tab_id.clone()).collect();
        tabs.dedup();
        tabs
    }

    pub fn cancel(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|p| p.id != id || !p.cancellable());
        self.items.len() < before
    }

    /// Waiting or failed -> steering, ahead of the tab's other waiting prompts; false when it
    /// is already on its way.
    pub fn steer(&mut self, id: &str, now_ms: u64) -> bool {
        let Some(pos) = self.items.iter().position(|p| {
            p.id == id && matches!(p.state, QueueState::Waiting | QueueState::Failed(_))
        }) else {
            return false;
        };
        let mut item = self.items.remove(pos);
        item.state = QueueState::Steering { since_ms: now_ms };
        let front = self
            .items
            .iter()
            .position(|p| {
                p.tab_id == item.tab_id
                    && matches!(p.state, QueueState::Waiting | QueueState::Failed(_))
            })
            .unwrap_or(self.items.len())
            .min(pos);
        self.items.insert(front, item);
        true
    }

    pub fn retry(&mut self, id: &str) {
        if let Some(p) = self.items.iter_mut().find(|p| p.id == id)
            && matches!(p.state, QueueState::Failed(_))
        {
            p.state = QueueState::Waiting;
        }
    }

    /// The prompt to post now for `tab`: the oldest one, once the tab is idle, or a PTY steer
    /// past its grace. One at a time per tab, so order holds.
    pub fn next_ready(&self, tab: &TabDto, now_ms: u64) -> Option<&QueuedPrompt> {
        let head = self
            .items
            .iter()
            .find(|p| p.tab_id == tab.id && !matches!(p.state, QueueState::Failed(_)))?;
        let ready = match head.state {
            QueueState::Waiting => !is_busy(tab),
            QueueState::Steering { since_ms } => {
                !is_busy(tab)
                    || (tab.has_pty() && now_ms.saturating_sub(since_ms) >= PTY_STEER_GRACE_MS)
            }
            _ => false,
        };
        (ready && tab.status != TabStatus::Exited).then_some(head)
    }

    pub fn mark_sending(&mut self, id: &str) {
        if let Some(p) = self.items.iter_mut().find(|p| p.id == id) {
            p.state = QueueState::Sending;
        }
    }

    pub fn on_send_result(&mut self, id: &str, error: Option<String>, now_ms: u64) {
        if let Some(p) = self.items.iter_mut().find(|p| p.id == id) {
            p.state = match error {
                Some(err) => QueueState::Failed(err),
                None => QueueState::Sent { at_ms: now_ms },
            };
        }
    }

    /// A turn started on `tab_id`: drops the sent prompt it delivers. Structured tabs echo the
    /// id; PTY transcripts carry only the text.
    pub fn on_turn_start(&mut self, tab_id: &str, client_msg_id: Option<&str>, user_text: &str) {
        let text = user_text.trim();
        let pos = self.items.iter().position(|p| {
            p.tab_id == tab_id
                && matches!(p.state, QueueState::Sending | QueueState::Sent { .. })
                && (client_msg_id == Some(p.id.as_str()) || p.text.trim() == text)
        });
        if let Some(pos) = pos {
            self.items.remove(pos);
        }
    }

    /// Fails what can no longer go out and forgets sent prompts nobody confirmed.
    pub fn sweep(&mut self, tab: Option<&TabDto>, tab_id: &str, now_ms: u64) {
        let gone = tab.is_none_or(|t| matches!(t.status, TabStatus::Exited | TabStatus::Error));
        self.items.retain_mut(|p| {
            if p.tab_id != tab_id {
                return true;
            }
            match p.state {
                QueueState::Sent { at_ms } => now_ms.saturating_sub(at_ms) < SENT_TTL_MS,
                QueueState::Waiting | QueueState::Steering { .. } if gone => {
                    p.state = QueueState::Failed("the tab is no longer running".into());
                    true
                }
                _ => true,
            }
        });
    }
}

/// The daemon owns this tab's queue: post every prompt and show `tab.queued_prompts`.
pub fn daemon_queues(tab: &TabDto, caps: &DaemonCaps) -> bool {
    caps.has(CAP_PROMPT_QUEUE) && !matches!(tab.transport, TabTransport::Pty)
}

/// The daemon's queue for `tab` in the desk's own shape, oldest first.
pub fn daemon_queued(tab: &TabDto) -> Vec<QueuedPrompt> {
    tab.queued_prompts
        .iter()
        .map(|q: &QueuedPromptDto| QueuedPrompt {
            id: q.id.clone(),
            tab_id: tab.id.clone(),
            text: q.prompt.clone(),
            notify_tab_id: None,
            state: if q.steer {
                QueueState::Steering {
                    since_ms: q.queued_at_ms,
                }
            } else {
                QueueState::Waiting
            },
        })
        .collect()
}

/// How "Steer now" interrupts `tab` on this daemon, or None when it cannot (then the button
/// is hidden and the prompt simply waits). PTY Claude takes Esc, which stops the turn and
/// keeps the session; Ctrl+C there clears input or exits.
pub fn steer_op(tab: &TabDto, caps: &DaemonCaps) -> Option<MuxOp> {
    if daemon_queues(tab, caps) {
        return tab.queued_prompts.first().map(|q| MuxOp::SteerQueued {
            id: tab.id.clone(),
            queued_id: q.id.clone(),
        });
    }
    if tab.has_pty() && tab.driver == AgentDriverKind::Claude {
        return Some(MuxOp::PaneInput {
            pane_id: tab.pane_id.clone(),
            bytes: vec![0x1b],
        });
    }
    interrupt_op(tab, caps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::CAP_TAB_EVENTS_SSE;

    fn tab(status: TabStatus, pty: bool, driver: AgentDriverKind) -> TabDto {
        serde_json::from_value(serde_json::json!({
            "id": "tab_1", "title": "t", "driver": driver, "status": status,
            "pane_id": if pty { "pane_1" } else { "" },
            "transport": if pty {
                serde_json::json!({"kind": "pty"})
            } else {
                serde_json::json!({"kind": "structured", "protocol": "codex_app_server"})
            },
        }))
        .unwrap()
    }

    #[test]
    fn a_prompt_waits_for_idle_and_leaves_on_its_turn_start() {
        let mut q = PromptQueue::default();
        let busy = tab(TabStatus::Working, false, AgentDriverKind::Codex);
        let a = q.push("tab_1", "first", None, 10);
        let b = q.push("tab_1", "second", None, 11);
        assert!(q.next_ready(&busy, 20).is_none());

        let idle = tab(TabStatus::Idle, false, AgentDriverKind::Codex);
        assert_eq!(q.next_ready(&idle, 20).unwrap().id, a);
        q.mark_sending(&a);
        assert!(q.next_ready(&idle, 20).is_none(), "one in flight per tab");
        q.on_send_result(&a, None, 30);
        assert!(!q.cancel(&a), "too late to cancel");
        assert!(q.next_ready(&idle, 31).is_none());

        q.on_turn_start("tab_1", Some(a.as_str()), "rewritten by the daemon");
        assert!(q.get(&a).is_none());
        assert_eq!(q.next_ready(&idle, 40).unwrap().id, b);
    }

    #[test]
    fn pty_turns_match_by_text_and_unconfirmed_sends_expire() {
        let mut q = PromptQueue::default();
        let a = q.push("tab_1", "  hi there ", None, 0);
        q.mark_sending(&a);
        q.on_send_result(&a, None, 100);
        q.on_turn_start("tab_2", None, "hi there");
        assert!(q.get(&a).is_some(), "other tab");
        q.on_turn_start("tab_1", None, "hi there");
        assert!(q.is_empty());

        let b = q.push("tab_1", "x", None, 0);
        q.on_send_result(&b, None, 100);
        let idle = tab(TabStatus::Idle, true, AgentDriverKind::Claude);
        q.sweep(Some(&idle), "tab_1", 100 + SENT_TTL_MS - 1);
        assert!(q.get(&b).is_some());
        q.sweep(Some(&idle), "tab_1", 100 + SENT_TTL_MS);
        assert!(q.is_empty());
    }

    #[test]
    fn failures_cancel_retry_and_steer() {
        let mut q = PromptQueue::default();
        let a = q.push("tab_1", "x", None, 0);
        q.mark_sending(&a);
        q.on_send_result(&a, Some("500".into()), 5);
        assert_eq!(q.get(&a).unwrap().state, QueueState::Failed("500".into()));
        let idle = tab(TabStatus::Idle, false, AgentDriverKind::Hrn);
        assert!(
            q.next_ready(&idle, 6).is_none(),
            "a failure waits for the user"
        );
        q.retry(&a);
        assert_eq!(q.next_ready(&idle, 6).unwrap().id, a);
        assert!(q.steer(&a, 7));
        assert!(!q.steer(&a, 8), "already steering");
        assert!(q.cancel(&a));
        assert!(q.is_empty());

        let first = q.push("tab_1", "first", None, 0);
        let urgent = q.push("tab_1", "urgent", None, 1);
        assert!(q.steer(&urgent, 2));
        assert_eq!(
            q.next_ready(&idle, 3).unwrap().id,
            urgent,
            "a steer jumps the line"
        );
        assert!(q.cancel(&urgent) && q.cancel(&first));

        let b = q.push("tab_1", "y", None, 0);
        q.sweep(None, "tab_1", 1);
        assert!(matches!(q.get(&b).unwrap().state, QueueState::Failed(_)));
    }

    #[test]
    fn a_pty_steer_goes_out_after_its_grace_even_while_busy() {
        let mut q = PromptQueue::default();
        let a = q.push("tab_1", "x", None, 0);
        assert!(q.steer(&a, 1_000));
        let pty = tab(TabStatus::Working, true, AgentDriverKind::Claude);
        assert!(q.next_ready(&pty, 1_000 + PTY_STEER_GRACE_MS - 1).is_none());
        assert!(q.next_ready(&pty, 1_000 + PTY_STEER_GRACE_MS).is_some());
        let structured = tab(TabStatus::Working, false, AgentDriverKind::Claude);
        assert!(
            q.next_ready(&structured, 99_999).is_none(),
            "a structured tab must report idle first"
        );
    }

    #[test]
    fn steer_follows_what_the_daemon_and_driver_offer() {
        let old = DaemonCaps::default();
        let new = DaemonCaps::from_list(&[CAP_TAB_EVENTS_SSE.to_owned()]);
        let claude_pty = tab(TabStatus::Working, true, AgentDriverKind::Claude);
        assert_eq!(
            steer_op(&claude_pty, &old),
            Some(MuxOp::PaneInput {
                pane_id: "pane_1".into(),
                bytes: vec![0x1b]
            })
        );
        let structured = tab(TabStatus::Working, false, AgentDriverKind::Codex);
        assert_eq!(steer_op(&structured, &old), None, "hidden on old daemons");
        assert_eq!(
            steer_op(&structured, &new),
            Some(MuxOp::Cancel { id: "tab_1".into() })
        );
        let agy_pty = tab(TabStatus::Working, true, AgentDriverKind::Agy);
        assert!(matches!(
            steer_op(&agy_pty, &old),
            Some(MuxOp::PaneInput { .. })
        ));
    }

    #[test]
    fn a_prompt_queue_daemon_owns_structured_queues_and_pty_stays_with_the_desk() {
        let caps =
            DaemonCaps::from_list(&[CAP_TAB_EVENTS_SSE.to_owned(), CAP_PROMPT_QUEUE.to_owned()]);
        let old = DaemonCaps::from_list(&[CAP_TAB_EVENTS_SSE.to_owned()]);
        let mut structured = tab(TabStatus::Working, false, AgentDriverKind::Codex);
        let pty = tab(TabStatus::Working, true, AgentDriverKind::Claude);
        assert!(daemon_queues(&structured, &caps));
        assert!(
            !daemon_queues(&structured, &old),
            "older daemons: the desk queues"
        );
        assert!(
            !daemon_queues(&pty, &caps),
            "PTY tabs take type-ahead, so the desk queues"
        );

        assert_eq!(
            steer_op(&structured, &caps),
            None,
            "nothing queued, nothing to steer"
        );
        structured.queued_prompts = vec![
            QueuedPromptDto {
                id: "qp_1".into(),
                prompt: "first".into(),
                client_msg_id: Some("desk-1".into()),
                queued_at_ms: 5,
                steer: false,
                attachments: Vec::new(),
            },
            QueuedPromptDto {
                id: "qp_2".into(),
                prompt: "second".into(),
                client_msg_id: None,
                queued_at_ms: 6,
                steer: true,
                attachments: Vec::new(),
            },
        ];
        assert_eq!(
            steer_op(&structured, &caps),
            Some(MuxOp::SteerQueued {
                id: "tab_1".into(),
                queued_id: "qp_1".into()
            })
        );
        let shown = daemon_queued(&structured);
        assert_eq!(shown.len(), 2);
        assert_eq!(
            (shown[0].id.as_str(), shown[0].text.as_str()),
            ("qp_1", "first")
        );
        assert_eq!(shown[0].state, QueueState::Waiting);
        assert_eq!(shown[1].state, QueueState::Steering { since_ms: 6 });
        assert!(shown.iter().all(QueuedPrompt::cancellable));

        let cancel = MuxOp::CancelQueued {
            id: "tab_1".into(),
            queued_id: "qp_1".into(),
        }
        .request()
        .unwrap();
        assert_eq!(
            (cancel.method, cancel.path.as_str()),
            ("DELETE", "/v1/mux/tabs/tab_1/queue/qp_1")
        );
        let steer = MuxOp::SteerQueued {
            id: "tab_1".into(),
            queued_id: "qp_1".into(),
        };
        assert_eq!(
            steer.request().unwrap().path,
            "/v1/mux/tabs/tab_1/queue/qp_1/steer"
        );
        assert_eq!(steer.needs(), Some(CAP_PROMPT_QUEUE));
        assert!(
            MuxOp::CancelQueued {
                id: "tab_1".into(),
                queued_id: "../x".into()
            }
            .request()
            .is_err()
        );
    }
}
