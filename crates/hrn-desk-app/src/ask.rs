//! Interactive `ask` forms in the transcript. A card answers only its own tab's request,
//! and only while that tab is on screen.

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, Focusable, FontWeight, SharedString,
    Subscription, Window, div, hsla, px,
};
use hrn_desk_core::protocol::{
    AskForm, AskItem, AskKind, AskRequest, AskTextKind, TabDto, TabEvent, TabEventEnvelope,
};
use hrn_desk_core::streams;

use crate::desk::{Backend, Desk, now_ms};
use crate::input::{InputEvent, TextInput};
use crate::theme::{ICONS, MONO, W1, W2, W3, W4, ink, mono, red, white};
use crate::widgets::field_box;

pub struct AskDraft {
    pub tab_id: String,
    /// `None`: the form came in a shape this build cannot read.
    pub form: Option<AskForm>,
    pub picks: Vec<Vec<usize>>,
    /// One per field; `Some` for text fields.
    pub texts: Vec<Option<Entity<TextInput>>>,
    pub error: Option<String>,
    pub sending: bool,
    _subs: Vec<Subscription>,
}

impl Desk {
    pub(crate) fn pending_ask(&self, tab_id: &str, ask_id: &str) -> Option<&AskRequest> {
        self.store
            .timelines
            .get(tab_id)?
            .pending_asks
            .iter()
            .find(|r| r.id == ask_id)
    }

    /// The daemon has the ask route and this tab's backend fills forms.
    pub(crate) fn answers_asks(&self, tab: &TabDto) -> bool {
        match &self.backend {
            Backend::Live(_) => self.store.caps.answers_asks(tab),
            Backend::Mock => tab.capabilities.as_ref().is_some_and(|c| c.ask_form),
        }
    }

    /// Keeps one draft per open form and drops the drafts of answered ones.
    pub(crate) fn sync_asks(&mut self, cx: &mut Context<Self>) {
        let open: Vec<(String, AskRequest)> = self
            .store
            .timelines
            .iter()
            .flat_map(|(tab, t)| t.pending_asks.iter().map(|r| (tab.clone(), r.clone())))
            .collect();
        self.asks.retain(|id, draft| {
            open.iter()
                .any(|(tab, r)| &r.id == id && *tab == draft.tab_id)
        });
        for (tab_id, request) in open {
            if self.asks.contains_key(&request.id) {
                continue;
            }
            let form = request.parsed_form();
            let picks = form
                .as_ref()
                .map(AskForm::default_picks)
                .unwrap_or_default();
            let mut subs = Vec::new();
            let mut texts = Vec::new();
            for field in form.iter().flat_map(AskForm::fields) {
                let AskKind::Text(spec) = &field.kind else {
                    texts.push(None);
                    continue;
                };
                let input = cx.new(|cx| {
                    let placeholder = if spec.placeholder.is_empty() {
                        "Your answer"
                    } else {
                        spec.placeholder.as_str()
                    };
                    let mut input = TextInput::new(placeholder, false, cx);
                    input.set_text(&spec.value, cx);
                    input
                });
                let (tab, ask) = (tab_id.clone(), request.id.clone());
                subs.push(cx.subscribe(
                    &input,
                    move |desk, _, event: &InputEvent, cx| match event {
                        InputEvent::Submit { .. } => {
                            desk.submit_ask(&tab, &ask, cx);
                        }
                        InputEvent::Changed => {
                            if let Some(d) = desk.asks.get_mut(&ask) {
                                d.error = None;
                            }
                        }
                        _ => {}
                    },
                ));
                texts.push(Some(input));
            }
            self.asks.insert(
                request.id.clone(),
                AskDraft {
                    tab_id,
                    form,
                    picks,
                    texts,
                    error: None,
                    sending: false,
                    _subs: subs,
                },
            );
        }
    }

    pub(crate) fn submit_ask(&mut self, tab_id: &str, ask_id: &str, cx: &mut Context<Self>) {
        let Some(draft) = self.asks.get(ask_id) else {
            return;
        };
        let Some(form) = &draft.form else {
            return;
        };
        let texts: Vec<String> = draft
            .texts
            .iter()
            .map(|t| {
                t.as_ref()
                    .map(|i| i.read(cx).text().to_owned())
                    .unwrap_or_default()
            })
            .collect();
        match form.answers(&draft.picks, &texts) {
            Ok(values) => {
                self.answer_ask(tab_id, ask_id, Some(values), cx);
            }
            Err(err) => {
                if let Some(d) = self.asks.get_mut(ask_id) {
                    d.error = Some(err);
                }
                cx.notify();
            }
        }
    }

    /// Sends the answer (or a dismissal) for `ask_id` of `tab_id`. Refused unless that tab is
    /// the selected one and the request is still open there.
    pub fn answer_ask(
        &mut self,
        tab_id: &str,
        ask_id: &str,
        answers: Option<serde_json::Value>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.selected.as_deref() != Some(tab_id) || self.pending_ask(tab_id, ask_id).is_none() {
            return false;
        }
        let Some(tab) = self.store.tab(tab_id).cloned() else {
            return false;
        };
        if !self.answers_asks(&tab) {
            self.show_toast(
                "this daemon can't take answers: use the terminal".into(),
                cx,
            );
            return false;
        }
        match &self.backend {
            Backend::Live(client) if client.is_read_only() => {
                self.show_toast("read-only session: answer not sent".into(), cx);
                return false;
            }
            Backend::Live(client) => {
                let client = client.clone();
                let (tab, ask) = (tab_id.to_owned(), ask_id.to_owned());
                let label = if answers.is_some() {
                    "answer"
                } else {
                    "dismiss"
                };
                if let Some(d) = self.asks.get_mut(ask_id) {
                    d.sending = true;
                }
                streams::spawn_action(label, self.emit.clone(), move || {
                    client
                        .answer_ask(&tab, &ask, answers)
                        .map_err(|e| e.to_string())
                });
            }
            Backend::Mock => {
                let seq = self.store.timelines.get(tab_id).map_or(0, |t| t.last_seq) + 1;
                let env = TabEventEnvelope {
                    tab_id: tab_id.to_owned(),
                    seq,
                    generation: 1,
                    timestamp_ms: now_ms(),
                    turn_id: None,
                    step_id: None,
                    sub_id: None,
                    event: TabEvent::AskResolved {
                        id: ask_id.to_owned(),
                        answered: answers.is_some(),
                        resolved_by: Some("desk".into()),
                    },
                };
                self.store.apply_tab_events(tab_id, &[env]);
                self.sync_asks(cx);
                self.sync_list();
            }
        }
        cx.notify();
        true
    }

    fn pick(&mut self, ask_id: &str, field: usize, option: usize, many: bool) {
        let Some(draft) = self.asks.get_mut(ask_id) else {
            return;
        };
        if let Some(picked) = draft.picks.get_mut(field) {
            if many {
                match picked.iter().position(|p| *p == option) {
                    Some(at) => {
                        picked.remove(at);
                    }
                    None => picked.push(option),
                }
                picked.sort_unstable();
            } else {
                *picked = vec![option];
            }
        }
        draft.error = None;
    }

    /// The transcript entry of an `ask`: a live form while it is open, one line after.
    pub(crate) fn ask_item(
        &self,
        id: &str,
        question: &str,
        resolution: Option<&str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab_id = self.selected.clone().unwrap_or_default();
        let open = self.pending_ask(&tab_id, id).is_some();
        let draft = self.asks.get(id).filter(|d| d.tab_id == tab_id);
        let (Some(draft), true) = (draft, open) else {
            let tail = resolution.unwrap_or("closed");
            return div()
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(30.))
                .px(px(12.))
                .rounded(px(10.))
                .border_1()
                .border_color(white(0.07))
                .child(
                    div()
                        .font_family(ICONS)
                        .text_size(px(11.))
                        .text_color(ink(W4))
                        .child(GLYPH_ASK),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(ink(W3))
                        .child(
                            if question.is_empty() {
                                "Question"
                            } else {
                                question
                            }
                            .to_owned(),
                        ),
                )
                .child(mono(10.5, W4).flex_shrink_0().child(tail.to_owned()))
                .into_any_element();
        };
        let answerable = self
            .store
            .tab(&tab_id)
            .is_some_and(|t| self.answers_asks(t));
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .px(px(16.))
            .pt(px(12.))
            .pb(px(14.));
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(mono(12., W1).child("\u{25C6}"))
                .child(mono(12.5, W1).child("ask"))
                .child(div().flex_1())
                .child(mono(10.5, W3).child(if draft.sending {
                    "sending"
                } else {
                    "waiting for you"
                })),
        );
        match &draft.form {
            None => {
                body = body.child(
                    div().text_size(px(13.)).text_color(ink(W2)).child(
                        if question.is_empty() {
                            "The agent asked a question."
                        } else {
                            question
                        }
                        .to_owned(),
                    ),
                );
            }
            Some(form) => {
                let mut field_ix = 0;
                for (item_ix, item) in form.items.iter().enumerate() {
                    match item {
                        AskItem::Text { kind, text } => {
                            body = body.child(text_block(*kind, text));
                        }
                        AskItem::Table { rows, header } => {
                            body = body.child(table(rows, *header));
                        }
                        AskItem::Image { alt } => {
                            body = body.child(mono(11., W4).child(format!("[image: {alt}]")));
                        }
                        AskItem::Field(field) => {
                            let fi = field_ix;
                            field_ix += 1;
                            let picked = draft.picks.get(fi).cloned().unwrap_or_default();
                            let el = match &field.kind {
                                AskKind::Hidden(_) => continue,
                                AskKind::Text(_) => {
                                    let Some(Some(input)) = draft.texts.get(fi) else {
                                        continue;
                                    };
                                    let focused = input.focus_handle(cx).is_focused(window);
                                    div().child(field_box(focused).child(input.clone()))
                                }
                                AskKind::One | AskKind::Many | AskKind::Flag => {
                                    let many = !matches!(field.kind, AskKind::One);
                                    let mut options = div().flex().flex_col().gap(px(2.));
                                    for (oi, choice) in field.options.iter().enumerate() {
                                        let on = picked.contains(&oi);
                                        let ask = id.to_owned();
                                        options = options.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "ask-{id}-{item_ix}-{oi}"
                                                )))
                                                .flex()
                                                .items_center()
                                                .gap(px(10.))
                                                .h(px(28.))
                                                .px(px(8.))
                                                .rounded(px(7.))
                                                .when(answerable, |d| {
                                                    d.cursor_pointer()
                                                        .hover(|d| d.bg(white(0.04)))
                                                        .on_click(cx.listener(
                                                            move |desk, _: &ClickEvent, _, cx| {
                                                                desk.pick(&ask, fi, oi, many);
                                                                cx.notify();
                                                            },
                                                        ))
                                                })
                                                .child(mark(on, many))
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .text_color(ink(if on { W1 } else { W2 }))
                                                        .child(
                                                            if matches!(field.kind, AskKind::Flag)
                                                                && choice.label.is_empty()
                                                            {
                                                                field.question.clone()
                                                            } else {
                                                                choice.label.clone()
                                                            },
                                                        ),
                                                ),
                                        );
                                    }
                                    options
                                }
                            };
                            let label = (!matches!(field.kind, AskKind::Flag)
                                && !field.question.is_empty())
                            .then(|| {
                                div()
                                    .flex()
                                    .gap(px(6.))
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ink(W1))
                                    .child(field.question.clone())
                                    .when(field.required, |d| {
                                        d.child(div().text_color(ink(W4)).child("*"))
                                    })
                            });
                            body = body.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .children(label)
                                    .child(el),
                            );
                        }
                    }
                }
            }
        }
        if let Some(err) = &draft.error {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(red(0.95))
                    .child(err.clone()),
            );
        }
        body = if answerable && draft.form.is_some() {
            let (send_tab, send_ask) = (tab_id.clone(), id.to_owned());
            let (skip_tab, skip_ask) = (tab_id.clone(), id.to_owned());
            body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .pt(px(2.))
                    .child(div().flex_1())
                    .child(
                        button("ask-dismiss", "Dismiss", false).on_click(cx.listener(
                            move |desk, _: &ClickEvent, _, cx| {
                                desk.answer_ask(&skip_tab, &skip_ask, None, cx);
                            },
                        )),
                    )
                    .child(button("ask-send", "Send", true).on_click(cx.listener(
                        move |desk, _: &ClickEvent, _, cx| {
                            desk.submit_ask(&send_tab, &send_ask, cx);
                        },
                    ))),
            )
        } else {
            body.child(div().text_size(px(12.)).text_color(ink(W3)).child(
                "This daemon can't take answers from hrn-desk: answer in the tab's terminal.",
            ))
        };
        div()
            .flex()
            .flex_col()
            .rounded(px(12.))
            .border_1()
            .border_color(white(0.12))
            .bg(white(0.035))
            .overflow_hidden()
            .child(div().h(px(2.)).w_full().bg(white(0.55)))
            .child(body)
            .into_any_element()
    }
}

const GLYPH_ASK: &str = "\u{E9CE}";

fn mark(on: bool, many: bool) -> Div {
    let frame = div()
        .size(px(14.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .border_color(white(if on { 0.9 } else { 0.3 }));
    if many {
        frame.rounded(px(4.)).when(on, |d| {
            d.bg(ink(W1)).child(
                div()
                    .font_family(ICONS)
                    .text_size(px(9.))
                    .text_color(hsla(0., 0., 0.05, 1.))
                    .child("\u{E73E}"),
            )
        })
    } else {
        frame.rounded_full().when(on, |d| {
            d.child(div().size(px(6.)).rounded_full().bg(ink(W1)))
        })
    }
}

fn text_block(kind: AskTextKind, text: &str) -> Div {
    let el = div().text_size(px(13.)).text_color(ink(W2));
    match kind {
        AskTextKind::Heading | AskTextKind::Legend => el
            .font_weight(FontWeight::MEDIUM)
            .text_color(ink(W1))
            .child(text.to_owned()),
        AskTextKind::Pre => div()
            .font_family(MONO)
            .text_size(px(12.))
            .text_color(ink(W2))
            .p(px(8.))
            .rounded(px(6.))
            .bg(white(0.03))
            .children(text.lines().map(|l| div().child(l.to_owned()))),
        AskTextKind::Para | AskTextKind::List => el.child(text.to_owned()),
    }
}

fn table(rows: &[Vec<String>], header: bool) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .children(rows.iter().enumerate().map(|(i, row)| {
            div()
                .flex()
                .gap(px(12.))
                .children(row.iter().map(move |cell| {
                    mono(11.5, if header && i == 0 { W1 } else { W3 })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .child(cell.clone())
                }))
        }))
}

fn button(id: &'static str, label: &'static str, primary: bool) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .h(px(30.))
        .px(px(14.))
        .flex()
        .items_center()
        .rounded(px(8.))
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .when(primary, |d| {
            d.bg(ink(W1))
                .text_color(hsla(0., 0., 0.04, 1.))
                .hover(|d| d.bg(ink(1.)))
        })
        .when(!primary, |d| {
            d.border_1()
                .border_color(white(0.12))
                .text_color(ink(W2))
                .hover(|d| d.bg(white(0.06)))
        })
        .child(label)
}
