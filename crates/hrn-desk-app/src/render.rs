//! Layout of the desk: titlebar, rail (Inbox + fleet), focus stage and the floating glass
//! layers (composer, approval tray, palette, toast).

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Focusable, FontWeight, Hsla, Render, SharedString,
    Stateful, Window, WindowControlArea, div, hsla, list, px,
};
use hrn_desk_core::protocol::{
    ApprovalRequest, DiagnosticSeverity, DiffState, SubagentStatus, TabDto, TabRole, TabStatus,
    TodoStatus,
};
use hrn_desk_core::store::{Item, ItemGroup, Priority, ToolCall, group_items};
use hrn_desk_core::{Connection, TurnState};

use crate::desk::{Desk, ROOT_CONTEXT, ViewMode, now_ms};
use crate::diff::{self, LineKind};
use crate::theme::{
    ICONS, MONO, RAIL_WIDTH, SANS, STAGE_MAX_WIDTH, TITLEBAR_HEIGHT, W1, W2, W3, W4, W5, base,
    chip, glass, ink, mono, white,
};

const COMPOSER_HEIGHT: f32 = 96.;
const TRAY_HEIGHT: f32 = 112.;

fn status_level(tab: &TabDto) -> f32 {
    match tab.status {
        TabStatus::Working => 0.92,
        TabStatus::WaitingInput => 1.0,
        TabStatus::Error => 0.62,
        TabStatus::Starting => 0.5,
        TabStatus::Idle => 0.32,
        TabStatus::Exited | TabStatus::Unknown => 0.18,
    }
}

fn status_word(tab: &TabDto) -> &'static str {
    match tab.status {
        TabStatus::Starting => "starting",
        TabStatus::Idle => "idle",
        TabStatus::Working => "working",
        TabStatus::WaitingInput => "waiting",
        TabStatus::Exited => "exited",
        TabStatus::Error => "error",
        TabStatus::Unknown => "?",
    }
}

fn short(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max {
        line.to_owned()
    } else {
        let cut: String = line.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}\u{2026}")
    }
}

/// The most telling argument of a tool call: a command, a path or a pattern.
fn tool_subject(tool: &ToolCall) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_str(&tool.arguments).ok();
    let pick = parsed.as_ref().and_then(|v| {
        [
            "command",
            "cmd",
            "path",
            "file_path",
            "pattern",
            "query",
            "url",
        ]
        .iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_str()).map(str::to_owned))
        .or_else(|| {
            v.as_object()?
                .values()
                .find_map(|x| x.as_str().map(str::to_owned))
        })
    });
    short(&pick.unwrap_or_else(|| tool.arguments.clone()), 90)
}

fn duration(ms: Option<u64>) -> String {
    match ms {
        Some(ms) if ms >= 60_000 => format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000),
        Some(ms) if ms >= 1000 => format!("{:.1}s", ms as f32 / 1000.),
        Some(ms) => format!("{ms}ms"),
        None => String::new(),
    }
}

fn tool_glyph(tool: &ToolCall) -> (&'static str, f32) {
    match (tool.done, tool.is_error) {
        (false, _) => ("\u{25CF}", W1),
        (true, true) => ("\u{00D7}", W2),
        (true, false) => ("\u{2713}", W4),
    }
}

fn section_label(text: &str) -> Div {
    div()
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(ink(W5))
        .child(text.to_uppercase())
}

impl Desk {
    fn titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let caption = |id: &'static str, glyph: &'static str, area: WindowControlArea| {
            div()
                .id(id)
                .occlude()
                .w(px(46.))
                .h(px(TITLEBAR_HEIGHT))
                .flex()
                .items_center()
                .justify_center()
                .font_family(ICONS)
                .text_size(px(10.))
                .text_color(ink(W3))
                .hover(|s| s.bg(white(0.06)).text_color(ink(W1)))
                .window_control_area(area)
                .child(glyph)
        };
        let crumbs = self.selected_tab().map(|tab| {
            let ws = tab
                .workspace_id
                .as_deref()
                .and_then(|id| self.store.workspace(id))
                .map(|w| w.name.clone());
            let mut parts = Vec::new();
            if let Some(parent) = self.store.parent_of(&tab.id) {
                parts.push(parent.title.clone());
            }
            if let Some(ws) = ws {
                parts.push(ws);
            }
            parts.push(tab.title.clone());
            let mut line = parts.join("  \u{2192}  ");
            if let Some(model) = &tab.model {
                line.push_str(&format!("  \u{00B7}  {model}"));
            }
            if let Some(tl) = self.store.timelines.get(&tab.id)
                && tl.generation > 0
            {
                line.push_str(&format!("  \u{00B7}  gen {}", tl.generation));
            }
            line
        });
        let (conn, conn_level) = match &self.store.connection {
            Connection::Connecting => ("connecting".to_owned(), W4),
            Connection::Live {
                addr,
                protocol_version,
                version,
            } => (
                format!(
                    "\u{25CF} live {addr} \u{00B7} v{version} \u{00B7} p{protocol_version}{}",
                    if self.read_only() {
                        " \u{00B7} read-only"
                    } else {
                        ""
                    }
                ),
                W3,
            ),
            Connection::Offline(err) => {
                (format!("\u{25CB} offline \u{00B7} {}", short(err, 60)), W2)
            }
            Connection::Demo => ("\u{25CC} demo data".to_owned(), W3),
        };
        div()
            .h(px(TITLEBAR_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                div()
                    .w(px(RAIL_WIDTH))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .pl(px(18.))
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        div()
                            .size(px(14.))
                            .rounded_full()
                            .border_1()
                            .border_color(ink(W1))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(div().size(px(5.)).rounded_full().bg(ink(W1))),
                    )
                    .child(div().text_size(px(13.)).text_color(ink(W1)).child("hrn"))
                    .child(mono(11., W5).child("desk")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.))
                    .px(px(16.))
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        mono(11.5, W4)
                            .min_w(px(0.))
                            .truncate()
                            .child(crumbs.unwrap_or_default()),
                    )
                    .child(mono(11., conn_level).flex_shrink_0().child(conn)),
            )
            .child(
                caption("min", "\u{E921}", WindowControlArea::Min).on_click(|_, window, cx| {
                    window.minimize_window();
                    cx.stop_propagation();
                }),
            )
            .child(
                caption("max", "\u{E922}", WindowControlArea::Max).on_click(|_, window, cx| {
                    if !window.is_maximized() {
                        window.zoom_window();
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                caption("close", "\u{E8BB}", WindowControlArea::Close)
                    .hover(|s| s.bg(hsla(0., 0., 0.85, 0.16)).text_color(ink(1.)))
                    .on_click(cx.listener(|_, _: &ClickEvent, window, cx| {
                        window.remove_window();
                        cx.quit();
                    })),
            )
    }

    fn tab_row(
        &self,
        tab: &TabDto,
        depth: u8,
        id: SharedString,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.selected.as_deref() == Some(tab.id.as_str());
        let priority = self.store.priority(tab);
        let glyph = match tab.effective_role() {
            TabRole::Director => "\u{25C8}",
            TabRole::Subdirector => "\u{25C7}",
            _ => "\u{00B7}",
        };
        let marker = match priority {
            Priority::Waiting => Some(("\u{25C6}", W1)),
            Priority::Error => Some(("\u{00D7}", W2)),
            Priority::Done => Some(("\u{2713}", W3)),
            Priority::Quiet => None,
        };
        let tab_id = tab.id.clone();
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(26.))
            .pl(px(8. + f32::from(depth) * 14.))
            .pr(px(8.))
            .rounded(px(7.))
            .when(selected, |d| d.bg(white(0.075)))
            .hover(|d| d.bg(white(0.045)))
            .cursor_pointer()
            .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| desk.select_tab(&tab_id, cx)))
            .child(
                mono(11., if selected { W1 } else { W4 })
                    .w(px(10.))
                    .child(glyph),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(13.))
                    .text_color(ink(if selected { W1 } else { W2 }))
                    .child(tab.title.clone()),
            )
            .when_some(marker, |d, (g, level)| d.child(mono(11., level).child(g)))
            .child(mono(10., W5).flex_shrink_0().child(format!(
                "{} {}",
                tab.driver.badge(),
                status_word(tab)
            )))
    }

    fn rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let inbox = self.store.inbox();
        let labels = [
            (
                "\u{25C6}",
                "\u{0416}\u{0434}\u{0443}\u{0442} \u{0442}\u{0435}\u{0431}\u{044F}",
                W1,
            ),
            (
                "\u{00D7}",
                "\u{041E}\u{0448}\u{0438}\u{0431}\u{043A}\u{0438}",
                W2,
            ),
            (
                "\u{2713}",
                "\u{0413}\u{043E}\u{0442}\u{043E}\u{0432}\u{043E}",
                W3,
            ),
        ];
        let mut inbox_el = div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(section_label("Inbox").mb(px(4.)));
        let mut any = false;
        for (bucket, ((_, tabs), (glyph, label, level))) in inbox.iter().zip(labels).enumerate() {
            if tabs.is_empty() {
                continue;
            }
            any = true;
            inbox_el = inbox_el.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .pt(px(6.))
                    .pb(px(2.))
                    .child(mono(11., level).child(glyph))
                    .child(div().text_size(px(12.)).text_color(ink(level)).child(label))
                    .child(chip(W4).child(tabs.len().to_string())),
            );
            for (i, tab) in tabs.iter().take(6).enumerate() {
                inbox_el =
                    inbox_el.child(self.tab_row(tab, 1, format!("inbox-{bucket}-{i}").into(), cx));
            }
        }
        if !any {
            inbox_el = inbox_el.child(mono(11., W5).px(px(8.)).child("nothing needs you"));
        }

        let mut fleet = div().flex().flex_col().gap(px(1.));
        for (gi, group) in self.store.fleet().into_iter().enumerate() {
            let director_group =
                group.workspace.is_none() && gi == 0 && group.tabs.iter().all(|t| t.depth == 0);
            let (name, branch, ws_id) = match &group.workspace {
                Some(ws) => (
                    ws.name.clone(),
                    ws.git_branch.clone().unwrap_or_default(),
                    Some(ws.id.clone()),
                ),
                None if gi == 0 && group.tabs.iter().all(|t| t.depth == 0) => {
                    ("Director".into(), String::new(), None)
                }
                None => ("unassigned".into(), String::new(), None),
            };
            let open = ws_id
                .as_ref()
                .is_none_or(|id| self.open_workspaces.contains(id));
            let tabs: Vec<&TabDto> = group
                .tabs
                .iter()
                .filter_map(|t| self.store.tab(&t.tab_id))
                .collect();
            let barcode =
                div()
                    .flex()
                    .items_end()
                    .gap(px(1.5))
                    .h(px(12.))
                    .children(tabs.iter().map(|t| {
                        let level = status_level(t);
                        div()
                            .w(px(2.))
                            .h(px(if t.status == TabStatus::Error {
                                7.
                            } else {
                                12.
                            }))
                            .bg(ink(level))
                    }));
            if director_group {
                for (ti, tab) in tabs.iter().enumerate() {
                    fleet =
                        fleet.child(self.tab_row(tab, 0, format!("fleet-{gi}-{ti}").into(), cx));
                }
                continue;
            }
            let toggle_id = ws_id.clone();
            fleet = fleet.child(
                div()
                    .id(SharedString::from(format!("ws-{gi}")))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(28.))
                    .px(px(8.))
                    .mt(px(6.))
                    .rounded(px(7.))
                    .hover(|d| d.bg(white(0.04)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                        if let Some(id) = &toggle_id
                            && !desk.open_workspaces.remove(id)
                        {
                            desk.open_workspaces.insert(id.clone());
                        }
                        cx.notify();
                    }))
                    .child(mono(10., W5).w(px(10.)).child(if open {
                        "\u{25BE}"
                    } else {
                        "\u{25B8}"
                    }))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink(W2))
                            .truncate()
                            .child(name),
                    )
                    .when(!branch.is_empty(), |d| {
                        d.child(mono(10., W5).truncate().child(branch))
                    })
                    .child(div().flex_1())
                    .child(barcode),
            );
            if open {
                for (ti, (tab, ft)) in tabs.iter().zip(&group.tabs).enumerate() {
                    fleet = fleet.child(self.tab_row(
                        tab,
                        ft.depth.min(2),
                        format!("fleet-{gi}-{ti}").into(),
                        cx,
                    ));
                }
            }
        }

        div()
            .w(px(RAIL_WIDTH))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(14.))
            .px(px(10.))
            .pt(px(6.))
            .pb(px(16.))
            .border_r_1()
            .border_color(white(0.045))
            .child(inbox_el)
            .child(
                div()
                    .id("fleet")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(section_label("Fleet").mb(px(2.)).px(px(8.)))
                    .child(fleet),
            )
    }

    fn stage_header(&self, tab: &TabDto, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.view_mode(tab);
        let segment = |id: &'static str,
                       label: &'static str,
                       active: bool,
                       target: ViewMode,
                       tab_id: String| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(3.))
                .rounded(px(6.))
                .text_size(px(11.5))
                .text_color(ink(if active { W1 } else { W4 }))
                .when(active, |d| d.bg(white(0.09)))
                .hover(|d| d.text_color(ink(W1)))
                .cursor_pointer()
                .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                    desk.set_view_mode(&tab_id, target, cx);
                    if target == ViewMode::Terminal {
                        if let Some(term) = desk.terminals.get(&tab_id) {
                            window.focus(&term.focus_handle(cx));
                        }
                    } else {
                        window.focus(&desk.focus);
                    }
                }))
                .child(label)
        };
        let feed_label = if tab.is_structured() {
            "Structured"
        } else {
            "Transcript"
        };
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(24.))
            .h(px(48.))
            .flex_shrink_0()
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink(W1))
                    .truncate()
                    .child(tab.title.clone()),
            )
            .child(chip(W3).child(tab.driver.badge()))
            .child(chip(W4).child(tab.transport.label()))
            .when_some(tab.model.clone(), |d, m| d.child(chip(W4).child(m)))
            .child(chip(status_level(tab).max(W4)).child(status_word(tab)))
            .child(div().flex_1())
            .when(tab.has_pty(), |d| {
                d.child(
                    div()
                        .flex()
                        .p(px(2.))
                        .gap(px(2.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(white(0.07))
                        .child(segment(
                            "seg-feed",
                            feed_label,
                            mode == ViewMode::Feed,
                            ViewMode::Feed,
                            tab.id.clone(),
                        ))
                        .child(segment(
                            "seg-term",
                            "Terminal",
                            mode == ViewMode::Terminal,
                            ViewMode::Terminal,
                            tab.id.clone(),
                        )),
                )
            })
    }

    pub(crate) fn render_row(
        &mut self,
        ix: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(key) = self.rows.get(ix).copied() else {
            return div().into_any_element();
        };
        let Some(turn) = self.turns.get(key.turn) else {
            return div().into_any_element();
        };
        let column = div().w_full().px(px(24.));
        let inner = div().w_full().max_w(px(STAGE_MAX_WIDTH)).mx_auto();
        if key.step == usize::MAX {
            let meta = match turn.state {
                TurnState::Running => "running".to_owned(),
                TurnState::Done => {
                    let mut parts = vec!["done".to_owned()];
                    if let Some(model) = &turn.model {
                        parts.push(model.clone());
                    }
                    if let Some(u) = turn.usage {
                        parts.push(format!("{}k tok", u.total_tokens.div_ceil(1000)));
                    }
                    parts.join(" \u{00B7} ")
                }
                TurnState::Error => "error".to_owned(),
            };
            let error = turn.error.clone();
            return column
                .pt(px(if ix == 0 { 12. } else { 26. }))
                .child(
                    inner
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .gap(px(12.))
                                .items_start()
                                .child(mono(13., W4).child("\u{203A}"))
                                .when(!turn.user_text.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(14.5))
                                            .line_height(px(22.))
                                            .text_color(ink(W1))
                                            .child(turn.user_text.clone()),
                                    )
                                })
                                .when(turn.user_text.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex_1()
                                            .text_size(px(12.))
                                            .text_color(ink(W5))
                                            .child("background"),
                                    )
                                })
                                .child(mono(10.5, W5).flex_shrink_0().child(meta)),
                        )
                        .when_some(error, |d, e| {
                            d.child(mono(12., W2).pl(px(22.)).child(format!("\u{00D7} {e}")))
                        }),
                )
                .into_any_element();
        }
        let Some(step) = turn.steps.get(key.step) else {
            return div().into_any_element();
        };
        let items = step.items.clone();
        let groups = group_items(&items);
        let mut body = inner.flex().flex_col().gap(px(8.)).pl(px(22.));
        for (gi, group) in groups.into_iter().enumerate() {
            let el = match group {
                ItemGroup::ToolBatch(tools) => self.tool_batch(&tools),
                ItemGroup::Single(item) => {
                    let item_ix = items
                        .iter()
                        .position(|i| std::ptr::eq(i, item))
                        .unwrap_or(gi);
                    self.item(item, (key.turn, key.step, item_ix), cx)
                }
            };
            body = body.child(el);
        }
        column.pt(px(10.)).child(body).into_any_element()
    }

    fn tool_batch(&self, tools: &[&ToolCall]) -> AnyElement {
        let running = tools.iter().filter(|t| !t.done).count();
        let failed = tools.iter().filter(|t| t.is_error).count();
        let total: u64 = tools.iter().filter_map(|t| t.duration_ms).sum();
        let summary = tools
            .iter()
            .map(|t| {
                let subject = tool_subject(t);
                let tail = subject
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&subject)
                    .to_owned();
                format!("{} {}", t.name, tail)
            })
            .collect::<Vec<_>>()
            .join("  \u{00B7}  ");
        let state = if running > 0 {
            format!("{running} running")
        } else if failed > 0 {
            format!("{failed} failed")
        } else {
            duration(Some(total))
        };
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(26.))
            .px(px(10.))
            .rounded(px(8.))
            .bg(white(0.028))
            .child(
                mono(11.5, if running > 0 { W1 } else { W4 })
                    .child(format!("\u{2225} {}", tools.len())),
            )
            .child(
                mono(11.5, W3)
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .child(summary),
            )
            .child(mono(10.5, W5).flex_shrink_0().child(state))
            .into_any_element()
    }

    fn item(&self, item: &Item, key: (usize, usize, usize), cx: &mut Context<Self>) -> AnyElement {
        match item {
            Item::Thinking { text, live } => {
                let open = self.expanded.contains(&key);
                let words = text.split_whitespace().count();
                let head = if *live {
                    let tail: String = text
                        .chars()
                        .rev()
                        .take(140)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    format!("\u{25CC} thinking  {}", tail.replace('\n', " "))
                } else {
                    format!("\u{25CC} thought \u{00B7} {words} words")
                };
                div()
                    .id(SharedString::from(format!(
                        "think-{}-{}-{}",
                        key.0, key.1, key.2
                    )))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                        if !desk.expanded.remove(&key) {
                            desk.expanded.insert(key);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(12.))
                            .italic()
                            .text_color(ink(W4))
                            .truncate()
                            .child(head),
                    )
                    .when(open && !live, |d| {
                        d.child(
                            div()
                                .pl(px(14.))
                                .text_size(px(12.5))
                                .line_height(px(19.))
                                .italic()
                                .text_color(ink(W4))
                                .child(text.clone()),
                        )
                    })
                    .into_any_element()
            }
            Item::Message { text, .. } => message(text),
            Item::Tool(tool) => self.tool(tool),
            Item::Diff {
                path,
                diff: body,
                state,
                ..
            } => diff_card(path, body, *state),
            Item::Approval {
                request,
                resolution,
            } => {
                let (glyph, level, tail) = match resolution {
                    None => ("\u{25C6}", W1, "awaiting approval".to_owned()),
                    Some(r) => ("\u{25C7}", W4, r.clone()),
                };
                div()
                    .flex()
                    .gap(px(10.))
                    .items_center()
                    .child(mono(12., level).child(glyph))
                    .child(mono(12., level).child(request.tool_name.clone()))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(ink(W3))
                            .truncate()
                            .flex_1()
                            .child(request.summary.clone()),
                    )
                    .child(mono(10.5, W5).child(tail))
                    .into_any_element()
            }
            Item::Ask { id, resolution } => mono(12., if resolution.is_some() { W4 } else { W1 })
                .child(format!(
                    "? question {id} \u{00B7} {}",
                    resolution.as_deref().unwrap_or("waiting for an answer")
                ))
                .into_any_element(),
            Item::Todos(phases) => {
                let mut el = div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .p(px(10.))
                    .rounded(px(10.))
                    .bg(white(0.025));
                for phase in phases {
                    if !phase.name.is_empty() {
                        el = el.child(section_label(&phase.name));
                    }
                    for task in &phase.tasks {
                        let (g, level) = match task.status {
                            TodoStatus::Completed => ("\u{2611}", W4),
                            TodoStatus::InProgress => ("\u{25D0}", W1),
                            TodoStatus::Abandoned => ("\u{2298}", W5),
                            _ => ("\u{2610}", W3),
                        };
                        el = el.child(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(mono(12., level).child(g))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(ink(level))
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
                    .gap(px(10.))
                    .child(mono(12., W4).child("\u{21B3}"))
                    .child(mono(12., level).child(format!("{role} \u{00B7} {word}")))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(ink(W3))
                            .truncate()
                            .child(summary.clone().unwrap_or_default()),
                    )
                    .into_any_element()
            }
            Item::Diagnostic { severity, message } => {
                let level = match severity {
                    DiagnosticSeverity::Error => W2,
                    DiagnosticSeverity::Warning => W3,
                    _ => W4,
                };
                mono(11.5, level)
                    .child(format!("! {message}"))
                    .into_any_element()
            }
            Item::Note(text) => div()
                .flex()
                .flex_col()
                .children(
                    text.lines()
                        .map(|line| mono(11., W5).child(line.to_owned())),
                )
                .into_any_element(),
        }
    }

    fn tool(&self, tool: &ToolCall) -> AnyElement {
        let (glyph, level) = tool_glyph(tool);
        let show_tail = (!tool.done || tool.is_error) && !tool.output.is_empty();
        let tail: Vec<String> = tool
            .output
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(str::to_owned)
            .collect();
        let exit = tool
            .exit_code
            .filter(|c| *c != 0)
            .map(|c| format!("exit {c}"));
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(24.))
                    .child(mono(12., level).w(px(12.)).child(glyph))
                    .child(mono(12., W2).flex_shrink_0().child(tool.name.clone()))
                    .child(
                        mono(12., W4)
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .child(tool_subject(tool)),
                    )
                    .when_some(exit, |d, e| d.child(mono(10.5, W3).child(e)))
                    .child(
                        mono(10.5, W5)
                            .flex_shrink_0()
                            .child(duration(tool.duration_ms)),
                    ),
            )
            .when(show_tail, |d| {
                d.child(
                    div()
                        .ml(px(22.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(8.))
                        .bg(hsla(0., 0., 0., 0.28))
                        .border_1()
                        .border_color(white(0.04))
                        .flex()
                        .flex_col()
                        .children(tail.into_iter().map(|line| {
                            mono(11.5, if tool.done { W3 } else { W2 })
                                .whitespace_nowrap()
                                .truncate()
                                .child(line)
                        })),
                )
            })
            .into_any_element()
    }

    fn composer_layer(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let target = self
            .selected_tab()
            .map(|t| t.title.clone())
            .unwrap_or_default();
        let parent = self
            .selected
            .as_deref()
            .and_then(|id| self.store.parent_of(id))
            .map(|p| p.title.clone());
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(20.))
            .flex()
            .justify_center()
            .px(px(24.))
            .child(
                glass(self.blur)
                    .w_full()
                    .max_w(px(STAGE_MAX_WIDTH))
                    .px(px(18.))
                    .py(px(12.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .child(mono(10.5, W5).child(format!("\u{2192} {target}")))
                            .child(mono(10.5, W5).child(match parent {
                                Some(p) => format!("Enter send \u{00B7} Ctrl+Enter \u{2192} {p}"),
                                None => "Enter send".to_owned(),
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .min_h(px(22.))
                            .child(self.composer.clone()),
                    ),
            )
    }

    fn tray_layer(
        &mut self,
        request: &ApprovalRequest,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let seen = *self
            .approval_seen
            .entry(request.id.clone())
            .or_insert_with(std::time::Instant::now);
        let now = now_ms();
        let fraction = request.expires_at_ms.map(|exp| {
            let seen_ms = now.saturating_sub(seen.elapsed().as_millis() as u64);
            let total = exp.saturating_sub(seen_ms).max(1) as f32;
            (exp.saturating_sub(now) as f32 / total).clamp(0., 1.)
        });
        let pulse = ((seen.elapsed().as_secs_f32() * 2.2).sin() * 0.5 + 0.5) * 0.35 + 0.35;
        let (rim_width, rim_alpha) = match fraction {
            Some(f) => (f, 0.25 + 0.65 * f),
            None => (1., pulse),
        };
        let always = Self::always_scope(request);
        let button = |id: &'static str, label: &'static str, key: &'static str, primary: bool| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(12.))
                .h(px(30.))
                .rounded(px(8.))
                .cursor_pointer()
                .when(primary, |d| {
                    d.bg(ink(W1)).text_color(hsla(0., 0., 0.04, 1.))
                })
                .when(!primary, |d| {
                    d.border_1()
                        .border_color(white(0.12))
                        .text_color(ink(W2))
                        .hover(|d| d.bg(white(0.06)))
                })
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .child(label),
                )
                .child(
                    div()
                        .font_family(MONO)
                        .text_size(px(10.5))
                        .opacity(0.6)
                        .child(format!("[{key}]")),
                )
        };
        let targets = request.targets.join("  \u{00B7}  ");
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(20. + COMPOSER_HEIGHT + 12.))
            .flex()
            .justify_center()
            .px(px(24.))
            .child(
                glass(self.blur)
                    .w_full()
                    .max_w(px(STAGE_MAX_WIDTH))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(2.))
                            .w(gpui::relative(rim_width))
                            .bg(white(rim_alpha)),
                    )
                    .child(
                        div()
                            .px(px(18.))
                            .py(px(14.))
                            .flex()
                            .items_center()
                            .gap(px(16.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(10.))
                                            .items_center()
                                            .child(mono(12., W1).child("\u{25C6}"))
                                            .child(mono(12.5, W1).child(request.tool_name.clone()))
                                            .when_some(request.tier, |d, t| {
                                                d.child(
                                                    chip(W4).child(format!("{t:?}").to_lowercase()),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(ink(W2))
                                            .truncate()
                                            .child(request.summary.clone()),
                                    )
                                    .when(!targets.is_empty(), |d| {
                                        d.child(mono(11., W4).truncate().child(targets))
                                    }),
                            )
                            .child(button("tray-approve", "Approve", "Y", true).on_click(
                                cx.listener(|_, _: &ClickEvent, window, cx| {
                                    window.dispatch_action(Box::new(crate::desk::Approve), cx);
                                }),
                            ))
                            .when(always.is_some(), |d| {
                                d.child(button("tray-always", "Always", "A", false).on_click(
                                    cx.listener(|_, _: &ClickEvent, window, cx| {
                                        window.dispatch_action(
                                            Box::new(crate::desk::ApproveAlways),
                                            cx,
                                        );
                                    }),
                                ))
                            })
                            .child(
                                button("tray-deny", "Deny", "N", false).on_click(cx.listener(
                                    |_, _: &ClickEvent, window, cx| {
                                        window.dispatch_action(Box::new(crate::desk::Deny), cx);
                                    },
                                )),
                            ),
                    ),
            )
    }

    fn palette_layer(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let palette = self.palette.as_ref()?;
        let query = palette.input.read(cx).text().to_owned();
        let items = self.palette_items(&query);
        let selected = palette.selected.min(items.len().saturating_sub(1));
        let window_start = selected.saturating_sub(9);
        let rows = items
            .into_iter()
            .enumerate()
            .skip(window_start)
            .take(12)
            .map(|(i, item)| {
                let action = item.action.clone();
                div()
                    .id(SharedString::from(format!("pal-{i}")))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .h(px(32.))
                    .px(px(12.))
                    .rounded(px(8.))
                    .when(i == selected, |d| d.bg(white(0.085)))
                    .hover(|d| d.bg(white(0.05)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                        desk.run_palette_action(action.clone(), window, cx);
                    }))
                    .child(mono(10., W5).w(px(70.)).child(item.kind))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(ink(if i == selected { W1 } else { W2 }))
                            .truncate()
                            .child(item.label),
                    )
                    .child(div().flex_1())
                    .child(mono(10.5, W5).truncate().child(item.detail))
            })
            .collect::<Vec<_>>();
        Some(
            div()
                .absolute()
                .top(px(TITLEBAR_HEIGHT + 48.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    glass(self.blur)
                        .w(px(640.))
                        .p(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .px(px(10.))
                                .h(px(38.))
                                .border_b_1()
                                .border_color(white(0.07))
                                .child(mono(13., W4).child("\u{2318}"))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(14.))
                                        .child(palette.input.clone()),
                                ),
                        )
                        .children(rows),
                ),
        )
    }
}

fn message(text: &str) -> AnyElement {
    let mut el = div().flex().flex_col().gap(px(8.));
    let mut in_code = false;
    let mut code: Vec<String> = Vec::new();
    let mut para: Vec<String> = Vec::new();
    let flush_para = |para: &mut Vec<String>, el: Div| -> Div {
        if para.is_empty() {
            return el;
        }
        let text = para.join("\n");
        para.clear();
        el.child(
            div()
                .text_size(px(14.))
                .line_height(px(22.))
                .text_color(ink(W2))
                .child(text),
        )
    };
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if in_code {
                el = el.child(
                    div()
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(8.))
                        .bg(hsla(0., 0., 0., 0.28))
                        .flex()
                        .flex_col()
                        .children(
                            code.drain(..)
                                .map(|l| mono(12., W2).whitespace_nowrap().child(l)),
                        ),
                );
            } else {
                el = flush_para(&mut para, el);
            }
            in_code = !in_code;
            continue;
        }
        if in_code {
            code.push(line.to_owned());
        } else if line.trim().is_empty() {
            el = flush_para(&mut para, el);
        } else {
            para.push(line.to_owned());
        }
    }
    if in_code && !code.is_empty() {
        el = el.child(
            div()
                .flex()
                .flex_col()
                .children(code.drain(..).map(|l| mono(12., W2).child(l))),
        );
    }
    el = flush_para(&mut para, el);
    el.into_any_element()
}

fn diff_card(path: &str, body: &str, state: DiffState) -> AnyElement {
    let (lines, stat) = diff::parse(body);
    let state_word = match state {
        DiffState::Proposed => "proposed",
        DiffState::Applied => "applied",
        DiffState::Rejected => "rejected",
        DiffState::Unknown => "?",
    };
    let line_bg = |kind: LineKind| -> Hsla {
        match kind {
            LineKind::Added => white(0.06),
            LineKind::Removed => hsla(0., 0., 0., 0.22),
            _ => hsla(0., 0., 0., 0.),
        }
    };
    let shown = lines.len().min(80);
    let hidden = lines.len() - shown;
    div()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(white(0.06))
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(12.))
                .h(px(30.))
                .bg(white(0.03))
                .child(mono(12., W3).child("\u{00B1}"))
                .child(
                    mono(12., W1)
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .child(path.to_owned()),
                )
                .child(mono(11., W2).child(format!("+{}", stat.added)))
                .child(mono(11., W4).child(format!("\u{2212}{}", stat.removed)))
                .child(chip(if state == DiffState::Proposed { W2 } else { W4 }).child(state_word)),
        )
        .child(
            div()
                .py(px(6.))
                .flex()
                .flex_col()
                .children(lines.into_iter().take(shown).map(|line| {
                    let gutter = match line.kind {
                        LineKind::Added => line.new_no.map(|n| format!("{n:>4} +")),
                        LineKind::Removed => line.old_no.map(|n| format!("{n:>4} \u{2212}")),
                        LineKind::Context => line.new_no.map(|n| format!("{n:>4}  ")),
                        LineKind::Hunk => None,
                    }
                    .unwrap_or_else(|| "      ".into());
                    div()
                        .flex()
                        .bg(line_bg(line.kind))
                        .px(px(10.))
                        .child(mono(11.5, W5).w(px(52.)).flex_shrink_0().child(gutter))
                        .child(div().flex().whitespace_nowrap().overflow_hidden().children(
                            line.spans.into_iter().map(move |(tok, text)| {
                                mono(12., diff::level(line.kind, tok))
                                    .when(tok == diff::Tok::Keyword, |d| {
                                        d.font_weight(FontWeight::SEMIBOLD)
                                    })
                                    .when(tok == diff::Tok::Comment, |d| d.italic())
                                    .whitespace_nowrap()
                                    .child(text)
                            }),
                        ))
                })),
        )
        .when(hidden > 0, |d| {
            d.child(
                mono(11., W5)
                    .px(px(12.))
                    .pb(px(8.))
                    .child(format!("{hidden} more lines")),
            )
        })
        .into_any_element()
}

impl Render for Desk {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.smoke.frames += 1;
        let tab = self.selected_tab().cloned();
        let mode = tab.as_ref().map(|t| self.view_mode(t));
        let tray = self.tray_approval();
        let animating = tray.is_some()
            || tab
                .as_ref()
                .and_then(|t| self.store.timelines.get(&t.id))
                .is_some_and(|t| t.running());
        if animating {
            window.request_animation_frame();
        }

        let stage_body: AnyElement = match (&tab, mode) {
            (None, _) => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(mono(12., W4).child(match &self.store.connection {
                    Connection::Offline(err) => format!("daemon offline: {}", short(err, 120)),
                    _ => "no tabs yet".to_owned(),
                }))
                .into_any_element(),
            (Some(t), Some(ViewMode::Terminal)) if self.terminals.contains_key(&t.id) => {
                let term = self.terminals[&t.id].clone();
                let label = hrn_desk_term::view::status_label(term.read(cx));
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .px(px(20.))
                    .pb(px(20. + COMPOSER_HEIGHT + 16.))
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.))
                            .rounded(px(12.))
                            .border_1()
                            .border_color(white(0.06))
                            .bg(hsla(0., 0., 0.03, 0.55))
                            .overflow_hidden()
                            .font_family(MONO)
                            .child(term),
                    )
                    .child(mono(10.5, W5).pt(px(6.)).child(format!(
                        "pane {} \u{00B7} {label} \u{00B7} Ctrl+` back \u{00B7} Ctrl+Shift+C/V",
                        t.pane_id
                    )))
                    .into_any_element()
            }
            (Some(_), _) => div()
                .flex_1()
                .min_h(px(0.))
                .pb(px(COMPOSER_HEIGHT
                    + 30.
                    + if tray.is_some() { TRAY_HEIGHT } else { 0. }))
                .child(list(self.list.clone(), cx.processor(Self::render_row)).size_full())
                .into_any_element(),
        };

        let root = div()
            .id("desk-root")
            .key_context(ROOT_CONTEXT)
            .track_focus(&self.focus);
        let root = self.register_actions(root, cx);
        root.size_full()
            .relative()
            .font_family(SANS)
            .bg(base())
            .text_color(ink(W1))
            .flex()
            .flex_col()
            .child(self.titlebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .overflow_hidden()
                    .child(self.rail(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .relative()
                            .flex()
                            .flex_col()
                            .when_some(tab.clone(), |d, t| d.child(self.stage_header(&t, cx)))
                            .child(stage_body)
                            .when_some(tray, |d, (_, request)| {
                                d.child(self.tray_layer(&request, cx))
                            })
                            .child(self.composer_layer(cx)),
                    ),
            )
            .children(self.palette_layer(cx))
            .when_some(self.toast.clone(), |d, (text, _)| {
                d.child(
                    div()
                        .absolute()
                        .top(px(TITLEBAR_HEIGHT + 10.))
                        .right(px(20.))
                        .child(
                            glass(self.blur)
                                .px(px(14.))
                                .py(px(8.))
                                .child(mono(11.5, W2).child(text)),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_truncates_on_char_boundaries() {
        assert_eq!(short("привет мир", 6), "приве\u{2026}");
        assert_eq!(short("a\nb", 5), "a");
    }

    #[test]
    fn tool_subject_prefers_command_then_path() {
        let tool = ToolCall {
            call_id: "c".into(),
            name: "shell".into(),
            arguments: r#"{"cwd":"/x","command":"cargo test"}"#.into(),
            output: String::new(),
            done: false,
            is_error: false,
            duration_ms: None,
            exit_code: None,
        };
        assert_eq!(tool_subject(&tool), "cargo test");
        assert_eq!(duration(Some(61_500)), "1m01s");
    }
}
