//! Compact monochrome Relay Drafts Inbox pill & floating popover for `hrn relay`.
//!
//! All CLI calls (`hrn relay drafts|approve|edit|reject --json`) execute off the UI thread via
//! `off_thread` so render frames never stall.

use std::path::PathBuf;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, Focusable, FontWeight, MouseButton, SharedString,
    Subscription, Window, div, px,
};
use hrn_desk_core::relay::{RelayClient, RelayDraft, RelayError, RelayInboxState, preview_text};
use hrn_desk_core::remote::ago;

use crate::desk::{Backend, Desk, now_ms};
use crate::input::{InputEvent, TextInput};
use crate::theme::{TITLEBAR_HEIGHT, W1, W2, W3, W4, W5, fail, glass, ink, mono, on_accent, tone};
use crate::widgets::tip;

const FIRST_LOOK: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_secs(15);
const POPOVER_WIDTH: f32 = 420.;
const POPOVER_MAX_HEIGHT: f32 = 460.;
const PREVIEW_MAX_CHARS: usize = 240;

/// UI state owning the pure [`RelayInboxState`] plus GPUI editor input when editing a draft.
#[derive(Default)]
pub struct RelayView {
    pub state: RelayInboxState,
    client: Option<RelayClient>,
    editor: Option<Entity<TextInput>>,
    _editor_sub: Option<Subscription>,
    started: bool,
}

async fn off_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await.ok()
}

/// Resolve the `hrn` executable from an optional cached path or `PATH`.
fn resolve_hrn_path(
    cached: Option<PathBuf>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(p) = cached.filter(|p| p.is_file()) {
        return Some(p);
    }
    let paths = path_env?;
    std::env::split_paths(paths)
        .flat_map(|dir| ["hrn.exe", "hrn"].map(|name| dir.join(name)))
        .find(|p| p.is_file())
}

/// Format the concise routing header line for one relay draft.
fn format_route_line(draft: &RelayDraft, tab_title: Option<&str>) -> String {
    let tab_label = match tab_title.map(str::trim).filter(|s| !s.is_empty()) {
        Some(title) => format!("{title} ({})", draft.target_tab),
        None => draft.target_tab.clone(),
    };
    format!(
        "{} \u{00B7} {} \u{2192} {}",
        draft.source_id, draft.thread_id, tab_label
    )
}

fn format_meta_line(draft: &RelayDraft, now: u64) -> String {
    let mut parts = Vec::new();
    if let Some(skill) = draft.skill_used.as_deref().filter(|s| !s.is_empty()) {
        parts.push(skill.to_owned());
    }
    if !draft.provider.is_empty() {
        parts.push(draft.provider.clone());
    }
    if draft.created_at_ms > 0 {
        parts.push(ago(now, draft.created_at_ms));
    }
    parts.join(" \u{00B7} ")
}

impl Desk {
    /// Initialize relay inbox polling. In `--mock` mode uses synthetic drafts (`HRN_DESK_MOCK_RELAY`).
    pub(crate) fn init_relay(&mut self, cx: &mut Context<Self>) {
        if self.relay.started {
            return;
        }
        self.relay.started = true;
        if self.opts.mock {
            let scenario = std::env::var("HRN_DESK_MOCK_RELAY").unwrap_or_default();
            self.relay.state = RelayInboxState::mock(scenario.trim(), now_ms());
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIRST_LOOK).await;
            loop {
                let alive = this
                    .update(cx, |desk, cx| {
                        desk.refresh_relay_quiet(cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        })
        .detach();
    }

    fn relay_client(&mut self) -> Option<RelayClient> {
        if matches!(self.backend, Backend::Mock) {
            return None;
        }
        let cached = self.hrn_binary.as_ref().and_then(|b| b.path.clone());
        let path_env = std::env::var_os("PATH");
        let resolved = resolve_hrn_path(cached, path_env.as_deref())?;
        let needs_new = self
            .relay
            .client
            .as_ref()
            .is_none_or(|c| c.binary() != resolved.as_path());
        if needs_new {
            self.relay.client = Some(RelayClient::new(resolved));
        }
        self.relay.client.clone()
    }

    fn refresh_relay_quiet(&mut self, cx: &mut Context<Self>) {
        if self.relay.state.loading || self.relay.state.busy_draft.is_some() {
            return;
        }
        let Some(client) = self.relay_client() else {
            return;
        };
        self.relay.state.begin_refresh();
        cx.spawn(async move |this, cx| {
            let res = off_thread(move || client.list_drafts(false))
                .await
                .unwrap_or_else(|| Err(RelayError::Command("relay refresh stopped".to_owned())));
            let _ = this.update(cx, |desk, cx| {
                desk.relay.state.apply_refresh(res, now_ms());
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_relay(&mut self, cx: &mut Context<Self>) {
        if matches!(self.backend, Backend::Mock) {
            let scenario = std::env::var("HRN_DESK_MOCK_RELAY").unwrap_or_default();
            self.relay.state = RelayInboxState {
                open: self.relay.state.open,
                ..RelayInboxState::mock(scenario.trim(), now_ms())
            };
            cx.notify();
            return;
        }
        let Some(client) = self.relay_client() else {
            self.relay.state.apply_refresh(
                Err(RelayError::MissingBinary(
                    "`hrn` binary not found on PATH".to_owned(),
                )),
                now_ms(),
            );
            cx.notify();
            return;
        };
        self.relay.state.begin_refresh();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = off_thread(move || client.list_drafts(false))
                .await
                .unwrap_or_else(|| Err(RelayError::Command("relay refresh stopped".to_owned())));
            let _ = this.update(cx, |desk, cx| {
                desk.relay.state.apply_refresh(res, now_ms());
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_relay_inbox(&mut self, cx: &mut Context<Self>) {
        self.relay.state.toggle_open();
        if !self.relay.state.open {
            self.relay.editor = None;
            self.relay._editor_sub = None;
        } else {
            self.menu = None;
            self.palette = None;
            if !matches!(self.backend, Backend::Mock) {
                self.refresh_relay(cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn close_relay_inbox(&mut self) -> bool {
        if !self.relay.state.open {
            return false;
        }
        self.relay.state.open = false;
        self.relay.state.cancel_edit();
        self.relay.editor = None;
        self.relay._editor_sub = None;
        true
    }

    fn approve_relay_draft(&mut self, id: String, cx: &mut Context<Self>) {
        if self.read_only() || !self.relay.state.begin_action(&id) {
            return;
        }
        if matches!(self.backend, Backend::Mock) {
            if let Some(mut d) = self.relay.state.drafts.iter().find(|d| d.id == id).cloned() {
                d.status = hrn_desk_core::relay::DraftStatus::Sent;
                self.relay.state.apply_action_ok(d);
                self.show_toast("demo: relay draft approved".to_owned(), cx);
            }
            cx.notify();
            return;
        }
        let Some(client) = self.relay_client() else {
            self.relay
                .state
                .apply_action_err(RelayError::MissingBinary("`hrn` not found".to_owned()));
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = off_thread(move || client.approve(&id))
                .await
                .unwrap_or_else(|| Err(RelayError::Command("relay approve stopped".to_owned())));
            let _ = this.update(cx, |desk, cx| {
                match res {
                    Ok(draft) => {
                        let msg = format!("approved {} \u{2192} {}", draft.id, draft.thread_id);
                        desk.relay.state.apply_action_ok(draft);
                        desk.show_toast(msg, cx);
                    }
                    Err(err) => desk.relay.state.apply_action_err(err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reject_relay_draft(&mut self, id: String, cx: &mut Context<Self>) {
        if self.read_only() || !self.relay.state.begin_action(&id) {
            return;
        }
        if matches!(self.backend, Backend::Mock) {
            if let Some(mut d) = self.relay.state.drafts.iter().find(|d| d.id == id).cloned() {
                d.status = hrn_desk_core::relay::DraftStatus::Rejected;
                self.relay.state.apply_action_ok(d);
                self.show_toast("demo: relay draft rejected".to_owned(), cx);
            }
            cx.notify();
            return;
        }
        let Some(client) = self.relay_client() else {
            self.relay
                .state
                .apply_action_err(RelayError::MissingBinary("`hrn` not found".to_owned()));
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = off_thread(move || client.reject(&id, None))
                .await
                .unwrap_or_else(|| Err(RelayError::Command("relay reject stopped".to_owned())));
            let _ = this.update(cx, |desk, cx| {
                match res {
                    Ok(draft) => {
                        let msg = format!("rejected {}", draft.id);
                        desk.relay.state.apply_action_ok(draft);
                        desk.show_toast(msg, cx);
                    }
                    Err(err) => desk.relay.state.apply_action_err(err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_edit_relay_draft(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() {
            return;
        }
        let Some(existing) = self
            .relay
            .state
            .drafts
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.answer.clone())
        else {
            return;
        };
        self.relay.state.start_edit(&id);
        let editor = cx.new(|cx| {
            let mut input = TextInput::new("Edit reply text\u{2026}", true, cx);
            input.set_text(&existing, cx);
            input
        });
        let sub = cx.subscribe(&editor, |desk, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Cancel) {
                desk.cancel_edit_relay_draft(cx);
            }
        });
        let focus = editor.read(cx).focus_handle(cx);
        self.relay.editor = Some(editor);
        self.relay._editor_sub = Some(sub);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn cancel_edit_relay_draft(&mut self, cx: &mut Context<Self>) {
        self.relay.state.cancel_edit();
        self.relay.editor = None;
        self.relay._editor_sub = None;
        cx.notify();
    }

    fn save_edit_relay_draft(&mut self, id: String, cx: &mut Context<Self>) {
        if self.read_only() {
            return;
        }
        let Some(text) = self
            .relay
            .editor
            .as_ref()
            .map(|ed| ed.read(cx).text().to_owned())
        else {
            return;
        };
        if text.trim().is_empty() {
            self.relay.state.error = Some("draft answer must not be empty".to_owned());
            cx.notify();
            return;
        }
        if !self.relay.state.begin_action(&id) {
            return;
        }
        if matches!(self.backend, Backend::Mock) {
            if let Some(mut d) = self.relay.state.drafts.iter().find(|d| d.id == id).cloned() {
                d.answer = text.trim().to_owned();
                self.relay.state.apply_action_ok(d);
                self.relay.editor = None;
                self.relay._editor_sub = None;
                self.show_toast("demo: relay draft updated".to_owned(), cx);
            }
            cx.notify();
            return;
        }
        let Some(client) = self.relay_client() else {
            self.relay
                .state
                .apply_action_err(RelayError::MissingBinary("`hrn` not found".to_owned()));
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = off_thread(move || client.edit(&id, &text))
                .await
                .unwrap_or_else(|| Err(RelayError::Command("relay edit stopped".to_owned())));
            let _ = this.update(cx, |desk, cx| {
                match res {
                    Ok(draft) => {
                        desk.relay.state.apply_action_ok(draft);
                        desk.relay.editor = None;
                        desk.relay._editor_sub = None;
                        desk.show_toast("draft saved".to_owned(), cx);
                    }
                    Err(err) => desk.relay.state.apply_action_err(err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Quiet monochrome titlebar pill showing pending relay draft count.
    pub(crate) fn relay_indicator(&self, cx: &mut Context<Self>) -> Option<Div> {
        let st = &self.relay.state;
        if st.unsupported && !st.open {
            return None;
        }
        let pending = st.pending_count();
        let has_error = st.error.is_some() && !st.unsupported;
        let label = st.pill_label();
        let level = if pending > 0 || st.open {
            W2
        } else if has_error {
            W3
        } else {
            W5
        };
        let border = if pending > 0 || st.open {
            tone(0.16)
        } else {
            tone(0.06)
        };
        let tooltip_text = if pending > 0 {
            format!("{pending} pending relay draft(s) \u{00B7} click to review")
        } else if st.unsupported {
            "Relay inbox (requires updated hrn binary)".to_owned()
        } else if let Some(err) = st.error.as_deref() {
            format!("Relay inbox error: {}", preview_text(err, 80))
        } else {
            "Relay drafts inbox".to_owned()
        };
        let dot = if pending > 0 {
            div().size(px(6.)).rounded_full().bg(tone(0.88))
        } else if has_error {
            div()
                .size(px(6.))
                .rounded_full()
                .border_1()
                .border_color(fail(0.85))
        } else {
            div().size(px(5.)).rounded_full().bg(tone(0.24))
        };

        Some(
            div()
                .flex()
                .items_center()
                .rounded(px(5.))
                .border_1()
                .border_color(border)
                .when(st.open, |d| d.bg(tone(0.06)))
                .child(
                    mono(10.5, level)
                        .id("relay-indicator")
                        .occlude()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(7.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .hover(|d| d.text_color(ink(W1)).bg(tone(0.05)))
                        .tooltip(tip(tooltip_text))
                        .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                            desk.toggle_relay_inbox(cx);
                        }))
                        .child(dot)
                        .child(label),
                ),
        )
    }

    /// Floating expandable Relay Drafts Inbox popover anchored beneath the titlebar pill.
    pub(crate) fn relay_layer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.relay.state.open {
            return None;
        }
        let st = &self.relay.state;
        let now = now_ms();
        let pending = st.pending_count();
        let read_only = self.read_only();

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(14.))
            .py(px(10.))
            .border_b_1()
            .border_color(tone(0.08))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(crate::theme::spx(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ink(W4))
                            .child("RELAY DRAFTS"),
                    )
                    .child(mono(10.5, W5).child(format!("{pending}"))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        mono(10.5, if st.loading { W5 } else { W3 })
                            .id("relay-refresh")
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|d| d.bg(tone(0.06)).text_color(ink(W1)))
                            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                desk.refresh_relay(cx);
                            }))
                            .child(if st.loading {
                                "Refreshing\u{2026}"
                            } else {
                                "Refresh"
                            }),
                    )
                    .child(
                        mono(11., W4)
                            .id("relay-close")
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|d| d.bg(tone(0.06)).text_color(ink(W1)))
                            .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                desk.close_relay_inbox();
                                cx.notify();
                            }))
                            .child("\u{00D7}"),
                    ),
            );

        let error_banner = st.error.as_deref().map(|err| {
            let msg = if st.unsupported {
                "Installed `hrn` does not include `hrn relay` yet.".to_owned()
            } else {
                preview_text(err, 180)
            };
            div()
                .mx(px(12.))
                .mt(px(10.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(fail(0.32))
                .bg(tone(0.02))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(mono(10.5, W3).child(msg))
        });

        let body = if st.drafts.is_empty() {
            div()
                .px(px(16.))
                .py(px(26.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.))
                .child(mono(11.5, W3).child(if st.loading {
                    "Loading drafts\u{2026}"
                } else {
                    "No pending drafts"
                }))
                .child(mono(11., W5).child("Assisted-mode relay replies appear here."))
                .into_any_element()
        } else {
            let mut list = div()
                .id("relay-drafts-list")
                .flex()
                .flex_col()
                .max_h(px(POPOVER_MAX_HEIGHT - 56.))
                .overflow_y_scroll();
            for draft in &st.drafts {
                let tab_title = self.store.tab(&draft.target_tab).map(|t| t.title.as_str());
                let is_busy = st.busy_draft.as_deref() == Some(draft.id.as_str());
                let is_editing = st.editing_draft.as_deref() == Some(draft.id.as_str());
                list = list.child(
                    self.relay_draft_row(draft, tab_title, now, is_busy, is_editing, read_only, cx),
                );
            }
            list.into_any_element()
        };

        Some(
            div()
                .id("relay-popover")
                .occlude()
                .absolute()
                .top(px(TITLEBAR_HEIGHT + 8.))
                .right(px(16.))
                .w(px(POPOVER_WIDTH))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    glass(self.blur)
                        .w_full()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(tone(0.10))
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(header)
                        .children(error_banner)
                        .child(body),
                )
                .into_any_element(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn relay_draft_row(
        &self,
        draft: &RelayDraft,
        tab_title: Option<&str>,
        now: u64,
        is_busy: bool,
        is_editing: bool,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = draft.id.clone();
        let route_line = format_route_line(draft, tab_title);
        let meta_line = format_meta_line(draft, now);
        let disabled = is_busy || read_only;

        let actions = if is_editing {
            let save_id = id.clone();
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    mono(10.5, W1)
                        .id(SharedString::from(format!("relay-save-{id}")))
                        .px(px(9.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .bg(tone(0.9))
                        .text_color(on_accent())
                        .when(!disabled, |d| {
                            d.cursor_pointer()
                                .hover(|h| h.bg(tone(0.98)))
                                .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                                    desk.save_edit_relay_draft(save_id.clone(), cx);
                                }))
                        })
                        .child(if is_busy { "Saving\u{2026}" } else { "Save" }),
                )
                .child(
                    mono(10.5, W3)
                        .id(SharedString::from(format!("relay-cancel-edit-{id}")))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(tone(0.10))
                        .cursor_pointer()
                        .hover(|d| d.bg(tone(0.05)).text_color(ink(W1)))
                        .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                            desk.cancel_edit_relay_draft(cx);
                        }))
                        .child("Cancel"),
                )
        } else {
            let approve_id = id.clone();
            let edit_id = id.clone();
            let reject_id = id.clone();
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    mono(10.5, W1)
                        .id(SharedString::from(format!("relay-approve-{id}")))
                        .px(px(9.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .bg(if disabled { tone(0.18) } else { tone(0.90) })
                        .text_color(if disabled { ink(W4) } else { on_accent() })
                        .when(!disabled, |d| {
                            d.cursor_pointer()
                                .hover(|h| h.bg(tone(0.98)))
                                .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                                    desk.approve_relay_draft(approve_id.clone(), cx);
                                }))
                        })
                        .child(if is_busy {
                            "Working\u{2026}"
                        } else {
                            "Approve"
                        }),
                )
                .child(
                    mono(10.5, if disabled { W5 } else { W3 })
                        .id(SharedString::from(format!("relay-edit-{id}")))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(tone(0.10))
                        .when(!disabled, |d| {
                            d.cursor_pointer()
                                .hover(|h| h.bg(tone(0.05)).text_color(ink(W1)))
                                .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                                    desk.start_edit_relay_draft(edit_id.clone(), window, cx);
                                }))
                        })
                        .child("Edit"),
                )
                .child(
                    mono(10.5, if disabled { W5 } else { W3 })
                        .id(SharedString::from(format!("relay-reject-{id}")))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(tone(0.08))
                        .when(!disabled, |d| {
                            d.cursor_pointer()
                                .hover(|h| h.bg(tone(0.05)).text_color(ink(W1)))
                                .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                                    desk.reject_relay_draft(reject_id.clone(), cx);
                                }))
                        })
                        .child("Reject"),
                )
        };

        let content = if is_editing {
            if let Some(editor) = self.relay.editor.clone() {
                div()
                    .w_full()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(tone(0.14))
                    .bg(tone(0.03))
                    .child(editor)
            } else {
                div()
            }
        } else {
            div()
                .text_size(crate::theme::spx(12.))
                .text_color(ink(W2))
                .child(preview_text(&draft.answer, PREVIEW_MAX_CHARS))
        };

        div()
            .w_full()
            .px(px(14.))
            .py(px(12.))
            .border_b_1()
            .border_color(tone(0.06))
            .flex()
            .flex_col()
            .gap(px(7.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(mono(10.5, W3).truncate().child(route_line))
                    .when(draft.redacted, |d| {
                        d.child(
                            mono(11., W4)
                                .flex_shrink_0()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(tone(0.12))
                                .child("DLP"),
                        )
                    }),
            )
            .when(!meta_line.is_empty(), |d| {
                d.child(mono(11., W5).truncate().child(meta_line))
            })
            .child(content)
            .child(actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrn_desk_core::relay::DraftStatus;

    #[test]
    fn format_route_line_includes_source_thread_and_tab_title() {
        let draft = RelayDraft {
            id: "drf_1".to_owned(),
            source_id: "keel-work".to_owned(),
            event_id: "ev_1".to_owned(),
            thread_id: "issue-42".to_owned(),
            reply_to_message_id: None,
            target_tab: "tab_7".to_owned(),
            workspace_id: Some("ws_1".to_owned()),
            provider: "gemini-helium-medium".to_owned(),
            skill_used: Some("db-review".to_owned()),
            prompt_digest: String::new(),
            answer: "ok".to_owned(),
            redacted: true,
            status: DraftStatus::Pending,
            posted_message_id: None,
            reject_reason: None,
            created_at_ms: 10_000,
            decided_at_ms: None,
            error: None,
        };
        assert_eq!(
            format_route_line(&draft, Some("payments")),
            "keel-work \u{00B7} issue-42 \u{2192} payments (tab_7)"
        );
        assert_eq!(
            format_route_line(&draft, None),
            "keel-work \u{00B7} issue-42 \u{2192} tab_7"
        );
        let meta = format_meta_line(&draft, 130_000);
        assert!(meta.contains("db-review"));
        assert!(meta.contains("gemini-helium-medium"));
    }

    #[test]
    fn resolve_hrn_path_prefers_existing_cached_binary() {
        let existing = std::env::current_exe().expect("current exe");
        let found = resolve_hrn_path(Some(existing.clone()), None);
        assert_eq!(found, Some(existing));
        assert!(resolve_hrn_path(Some(PathBuf::from("/no/such/hrn-bin")), None).is_none());
    }
}
