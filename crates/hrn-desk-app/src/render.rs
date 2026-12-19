//! Layout of the desk: titlebar, rail (Inbox + fleet), focus stage and the floating glass
//! layers (composer, approval tray, palette, toast).

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Decorations, Div, Focusable, FontWeight, MouseButton,
    MouseDownEvent, Render, ScrollHandle, SharedString, Stateful, StyleRefinement, WeakEntity,
    Window, WindowControlArea, canvas, div, list, px, svg,
};
use hrn_desk_core::Connection;
use hrn_desk_core::protocol::{ApprovalRequest, TabDto, TabRole, TabStatus, TabTransport};
use hrn_desk_core::store::Priority;

use crate::controls::{
    Control, GLYPH_ADD, GLYPH_CHEVRON_DOWN, GLYPH_CHEVRON_UP, GLYPH_MORE, GLYPH_SEARCH,
    GLYPH_SETTINGS, GLYPH_STOP, MenuTarget, below, icon, icon_button,
};
use crate::desk::{Desk, ROOT_CONTEXT, ViewMode, now_ms};
use crate::feed::{JumpDir, JumpFilter, context_label};
use crate::settings::Section;
use crate::theme::{
    BrandLayer, STAGE_MAX_WIDTH, TITLEBAR_HEIGHT, W1, W2, W3, W4, W5, ambient, base, brand, chip,
    fail, glass, ink, mono, mono_family, on_accent, rail_fill, rail_width, rim, sans, scrim,
    term_well, tone,
};
use crate::widgets::tip;

const COMPOSER_HEIGHT: f32 = 112.;
const TRAY_HEIGHT: f32 = 112.;

/// Space under the last feed row: the composer as tall as it has grown (text lines and the
/// attachment tray), its 18 px offset and some air.
fn feed_bottom_inset(tray: bool, composer_extra: f32) -> f32 {
    COMPOSER_HEIGHT + composer_extra + 30. + if tray { TRAY_HEIGHT + 12. } else { 0. }
}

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

fn status_word(tab: &TabDto) -> String {
    match (tab.status, tab.exit_code) {
        (TabStatus::Exited | TabStatus::Error, Some(code)) if code != 0 => {
            format!("exited {code}")
        }
        (TabStatus::Starting, _) => "starting".into(),
        (TabStatus::Idle, _) => "idle".into(),
        (TabStatus::Working, _) => "working".into(),
        (TabStatus::WaitingInput, _) => "waiting".into(),
        (TabStatus::Exited, _) => "exited".into(),
        (TabStatus::Error, _) => "error".into(),
        (TabStatus::Unknown, _) => "unknown".into(),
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

fn section_label(text: &str) -> Div {
    div()
        .text_size(crate::theme::spx(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(ink(W5))
        .child(text.to_uppercase())
}

/// Keyboard hint for the composer, shortened as the stage narrows so it never crowds the
/// pills on its left.
fn composer_hint(stage_width: f32, parent: Option<&str>, busy: bool) -> Option<String> {
    let composer = (stage_width - 56.).min(STAGE_MAX_WIDTH);
    if busy {
        return match composer {
            c if c >= 700. => Some("Enter queue \u{00B7} Alt+Enter steer".to_owned()),
            c if c >= 560. => Some("Enter queue".to_owned()),
            _ => None,
        };
    }
    let send = "Enter send";
    let newline = "Shift+Enter newline";
    let dot = " \u{00B7} ";
    match parent {
        Some(p) if composer >= 860. => {
            Some(format!("{send}{dot}{newline}{dot}Ctrl+Enter \u{2192} {p}"))
        }
        Some(p) if composer >= 700. => Some(format!("{send}{dot}Ctrl+Enter \u{2192} {p}")),
        None if composer >= 700. => Some(format!("{send}{dot}{newline}")),
        _ if composer >= 560. => Some(send.to_owned()),
        _ => None,
    }
}

/// `(top, height)` of a scroll thumb for a viewport of `viewport` px showing content that
/// scrolls `max_offset` px further; `offset` is the handle's (negative) y offset.
fn scroll_thumb(viewport: f32, max_offset: f32, offset: f32) -> Option<(f32, f32)> {
    if viewport <= 0. || max_offset < 1. {
        return None;
    }
    let height =
        (viewport * viewport / (viewport + max_offset)).clamp(24_f32.min(viewport), viewport);
    let progress = (-offset).clamp(0., max_offset) / max_offset;
    Some((progress * (viewport - height), height))
}

/// How the tab talks to its agent, in words.
fn transport_words(tab: &TabDto) -> String {
    match &tab.transport {
        TabTransport::Pty => "terminal (PTY)".into(),
        TabTransport::Structured { protocol } => format!("structured ({})", protocol.as_str()),
        other => other.label(),
    }
}

/// Whether a tab deserves attention in the rail: busy, blocked or broken.
fn is_active(tab: &TabDto) -> bool {
    matches!(
        tab.status,
        TabStatus::Working | TabStatus::WaitingInput | TabStatus::Error | TabStatus::Starting
    )
}

/// The mux bus mark: three inputs joining into one output. GPUI tints an svg with a single
/// color, so the bright strokes, the faint bus lines and the accent node are separate layers.
fn brand_mark() -> Div {
    let layer = |path: &'static str| svg().path(path).absolute().inset_0().size(px(16.));
    div()
        .relative()
        .size(px(16.))
        .flex_shrink_0()
        .child(layer(crate::assets::MARK_BUS).text_color(brand(BrandLayer::Bus)))
        .child(layer(crate::assets::MARK_BRIGHT).text_color(brand(BrandLayer::Bright)))
        .child(layer(crate::assets::MARK_ACCENT).text_color(brand(BrandLayer::Accent)))
}

#[cfg(target_os = "linux")]
fn is_niri_session() -> bool {
    static IS_NIRI: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_NIRI.get_or_init(|| {
        std::env::var_os("NIRI_SOCKET").is_some_and(|v| !v.is_empty())
            || std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|v| {
                v.split(':')
                    .any(|part| part.trim().eq_ignore_ascii_case("niri"))
            })
    })
}

/// Whether the header bar should paint client-side min/max/close caption buttons.
/// Under server-side decorations or tiling compositors (such as Niri `prefer-no-csd`) the
/// compositor owns window management and borders, so caption buttons are omitted.
fn show_window_controls_for(decorations: Decorations, niri: bool) -> bool {
    if cfg!(windows) {
        return true;
    }
    if cfg!(target_os = "macos") || niri {
        return false;
    }
    match decorations {
        Decorations::Server => false,
        Decorations::Client { tiling } => !tiling.is_tiled(),
    }
}

fn show_window_controls(window: &Window) -> bool {
    #[cfg(target_os = "linux")]
    let niri = is_niri_session();
    #[cfg(not(target_os = "linux"))]
    let niri = false;
    show_window_controls_for(window.window_decorations(), niri)
}

impl Desk {
    fn titlebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_controls = show_window_controls(window);
        let controls = window.window_controls();
        let caption = |id: &'static str, glyph: &'static str, area: WindowControlArea| {
            let close = area == WindowControlArea::Close;
            div()
                .id(id)
                .occlude()
                .w(px(46.))
                .h(px(TITLEBAR_HEIGHT))
                .flex()
                .items_center()
                .justify_center()
                .text_color(ink(W3))
                .hover(move |s| {
                    if close {
                        s.bg(tone(0.14)).text_color(ink(1.))
                    } else {
                        s.bg(tone(0.06)).text_color(ink(W1))
                    }
                })
                .window_control_area(area)
                .child(crate::icons::glyph(glyph, 10.))
        };
        let crumbs = self
            .selected_tab()
            .filter(|_| self.settings.is_none())
            .map(|tab| {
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
                line
            });
        let read_only = self.read_only();
        let (dot, tooltip) = match &self.store.connection {
            Connection::Connecting => (
                div().border_1().border_color(tone(0.35)),
                "Connecting to the daemon".to_owned(),
            ),
            Connection::Live { .. } if read_only => (
                div().border_1().border_color(tone(0.7)),
                "Connected \u{00B7} read-only".to_owned(),
            ),
            Connection::Live { .. } => (div().bg(tone(0.72)), "Connected".to_owned()),
            Connection::Offline(err) => (
                div().border_1().border_color(fail(0.95)),
                format!("Offline: {}", short(err, 80)),
            ),
            Connection::Reconnecting(err) => (
                div().border_1().border_color(fail(0.6)),
                format!("Reconnecting: {}", short(err, 80)),
            ),
            Connection::Demo => (div().bg(tone(0.3)), "Demo data: nothing is sent".to_owned()),
        };
        let conn = div()
            .id("conn")
            .occlude()
            .size(px(22.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .cursor_pointer()
            .hover(|d| d.bg(tone(0.05)))
            .tooltip(tip(format!("{tooltip} \u{00B7} details in Settings")))
            .on_click(cx.listener(|desk, _: &ClickEvent, window, cx| {
                desk.open_settings(Section::Connection, window, cx);
            }))
            .child(dot.size(px(7.)).rounded_full());
        div()
            .h(px(TITLEBAR_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                div()
                    .w(px(rail_width()))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .pl(px(18.))
                    .window_control_area(WindowControlArea::Drag)
                    .child(brand_mark())
                    .child(
                        div()
                            .text_size(crate::theme::spx(13.))
                            .text_color(ink(W1))
                            .child("hrn"),
                    )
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
                    .pl(px(16.))
                    .pr(px(if show_controls { 16. } else { 18. }))
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        mono(11.5, W4)
                            .min_w(px(0.))
                            .truncate()
                            .child(crumbs.unwrap_or_default()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.))
                            .flex_shrink_0()
                            .child(
                                mono(10.5, W5)
                                    .id("palette-hint")
                                    .occlude()
                                    .px(px(7.))
                                    .rounded(px(5.))
                                    .border_1()
                                    .border_color(tone(0.07))
                                    .cursor_pointer()
                                    .hover(|d| d.text_color(ink(W2)).bg(tone(0.05)))
                                    .on_click(cx.listener(|_, _: &ClickEvent, window, cx| {
                                        window.dispatch_action(
                                            Box::new(crate::desk::TogglePalette),
                                            cx,
                                        );
                                    }))
                                    .child("Ctrl K"),
                            )
                            .children(self.relay_indicator(cx))
                            .children(self.update_indicator(cx))
                            .children(self.remote_indicator(cx))
                            .child(conn),
                    ),
            )
            .when(show_controls && (cfg!(windows) || controls.minimize), |d| {
                d.child(caption("min", "\u{E921}", WindowControlArea::Min).on_click(
                    |_, window, cx| {
                        window.minimize_window();
                        cx.stop_propagation();
                    },
                ))
            })
            .when(show_controls && (cfg!(windows) || controls.maximize), |d| {
                d.child(caption("max", "\u{E922}", WindowControlArea::Max).on_click(
                    |_, window, cx| {
                        if !window.is_maximized() {
                            window.zoom_window();
                            cx.stop_propagation();
                        }
                    },
                ))
            })
            .when(show_controls, |d| {
                d.child(
                    caption("close", "\u{E8BB}", WindowControlArea::Close).on_click(cx.listener(
                        |_, _: &ClickEvent, window, cx| {
                            window.remove_window();
                            cx.quit();
                        },
                    )),
                )
            })
    }
}

/// Status dot: breathing while working, a ring when blocked, tinted on error.
fn status_dot_for(status: TabStatus, priority: Priority) -> Div {
    let slate = crate::theme::is_slate();
    let dot = div().size(px(6.)).rounded_full().flex_shrink_0();
    match (status, priority) {
        (_, Priority::Waiting) | (TabStatus::WaitingInput, _) => {
            if slate {
                dot.size(px(7.)).bg(crate::theme::warn(0.95))
            } else {
                dot.size(px(7.)).border_1().border_color(ink(W1))
            }
        }
        (TabStatus::Error, _) | (_, Priority::Error) => dot.bg(fail(0.9)),
        (TabStatus::Working, _) => dot.bg(if slate {
            crate::theme::accent(0.95)
        } else {
            tone(0.88)
        }),
        (TabStatus::Starting, _) => dot.bg(tone(0.5)),
        (_, Priority::Done) => dot.bg(if slate {
            crate::theme::ok(0.85)
        } else {
            tone(0.55)
        }),
        (TabStatus::Idle, _) => dot.bg(tone(0.24)),
        _ => dot.border_1().border_color(tone(0.18)),
    }
}

/// Equality key deciding when the cached sidebar rail must be rebuilt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RailKey {
    initialized: bool,
    rail_revision: u64,
    selected: Option<String>,
    open_workspaces_gen: u64,
    settings_open: bool,
    theme_dark: bool,
    palette_slate: bool,
    ui_scale_bits: u32,
    fleet_viewport_bits: u32,
    fleet_max_offset_bits: u32,
    fleet_offset_bits: u32,
}

impl RailKey {
    #[allow(clippy::too_many_arguments)]
    fn matches(
        &self,
        rail_revision: u64,
        selected: Option<&str>,
        open_workspaces_gen: u64,
        settings_open: bool,
        theme_dark: bool,
        palette_slate: bool,
        ui_scale_bits: u32,
        fleet_viewport_bits: u32,
        fleet_max_offset_bits: u32,
        fleet_offset_bits: u32,
    ) -> bool {
        self.initialized
            && self.rail_revision == rail_revision
            && self.selected.as_deref() == selected
            && self.open_workspaces_gen == open_workspaces_gen
            && self.settings_open == settings_open
            && self.theme_dark == theme_dark
            && self.palette_slate == palette_slate
            && self.ui_scale_bits == ui_scale_bits
            && self.fleet_viewport_bits == fleet_viewport_bits
            && self.fleet_max_offset_bits == fleet_max_offset_bits
            && self.fleet_offset_bits == fleet_offset_bits
    }
}

#[derive(Clone)]
struct RailTabRow {
    tab_id: String,
    title: String,
    badge: &'static str,
    status: TabStatus,
    priority: Priority,
    lead: bool,
    active: bool,
    selected: bool,
    depth: u8,
}

impl RailTabRow {
    fn from_tab(tab: &TabDto, depth: u8, selected: bool, priority: Priority) -> Self {
        Self {
            tab_id: tab.id.clone(),
            title: tab.title.clone(),
            badge: tab.driver.badge(),
            status: tab.status,
            priority,
            lead: matches!(
                tab.effective_role(),
                TabRole::Director | TabRole::Subdirector
            ),
            active: is_active(tab),
            selected,
            depth,
        }
    }
}

#[derive(Clone)]
struct RailFleetGroup {
    director_group: bool,
    ws_id: Option<String>,
    name: String,
    branch: String,
    open: bool,
    total_tabs: usize,
    active_count: usize,
    blocked: bool,
    failed: bool,
    tabs: Vec<RailTabRow>,
}

#[derive(Clone, Default)]
struct RailSnapshot {
    inbox_total: usize,
    inbox: [(&'static str, Vec<RailTabRow>); 3],
    fleet: Vec<RailFleetGroup>,
    settings_open: bool,
}

/// Cached sidebar view (Inbox + Fleet + Settings entry). Renders exclusively from its
/// immutable snapshot so feed scrolling and streaming tokens replay the cached GPUI
/// prepaint/paint slices without rebuilding or re-laying out dozens of tab rows.
pub(crate) struct RailPanel {
    desk: WeakEntity<Desk>,
    fleet_scroll: ScrollHandle,
    snapshot: Arc<RailSnapshot>,
    #[cfg(test)]
    pub(crate) render_count: u64,
}

impl RailPanel {
    pub(crate) fn new(desk: WeakEntity<Desk>, fleet_scroll: ScrollHandle) -> Self {
        Self {
            desk,
            fleet_scroll,
            snapshot: Arc::default(),
            #[cfg(test)]
            render_count: 0,
        }
    }

    fn set_snapshot(&mut self, snapshot: Arc<RailSnapshot>) {
        self.snapshot = snapshot;
    }

    fn tab_row(&self, row: &RailTabRow, id: SharedString) -> Stateful<Div> {
        let selected = row.selected;
        let slate = crate::theme::is_slate();
        let state = match (row.status, row.priority) {
            (_, Priority::Waiting) | (TabStatus::WaitingInput, _) => Some((
                "needs you",
                if slate {
                    crate::theme::warn_ink()
                } else {
                    ink(W1)
                },
            )),
            (TabStatus::Error, _) => Some(("error", fail(0.95))),
            (TabStatus::Working, _) => Some((
                "working",
                if slate {
                    crate::theme::accent(0.95)
                } else {
                    ink(W3)
                },
            )),
            _ => None,
        };
        let tab_id = row.tab_id.clone();
        let menu_id = row.tab_id.clone();
        let more_id = row.tab_id.clone();
        let desk_right = self.desk.clone();
        let desk_click = self.desk.clone();
        let desk_more = self.desk.clone();
        let group: SharedString = format!("row-{id}").into();
        div()
            .id(id.clone())
            .group(group.clone())
            .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, window, cx| {
                let _ = desk_right.update(cx, |desk, cx| {
                    desk.open_menu(MenuTarget::Tab(menu_id.clone()), e.position, window, cx);
                });
            })
            .w_full()
            .flex()
            .items_center()
            .gap(px(9.))
            .h(px(28.))
            .pl(px(10. + f32::from(row.depth) * 14.))
            .pr(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(if selected {
                if slate {
                    crate::theme::accent(0.32)
                } else {
                    tone(0.07)
                }
            } else {
                tone(0.)
            })
            .when(selected, |d| {
                d.bg(if slate {
                    crate::theme::accent(0.14)
                } else {
                    tone(0.065)
                })
            })
            .when(!selected, |d| d.hover(|d| d.bg(tone(0.045))))
            .cursor_pointer()
            .on_click(move |_: &ClickEvent, _, cx| {
                let _ = desk_click.update(cx, |desk, cx| {
                    desk.settings = None;
                    desk.select_tab(&tab_id, cx);
                });
            })
            .child(
                div()
                    .w(px(8.))
                    .flex()
                    .justify_center()
                    .child(status_dot_for(row.status, row.priority)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(crate::theme::spx(13.))
                    .when(row.lead, |d| d.font_weight(FontWeight::MEDIUM))
                    .text_color(ink(if selected {
                        W1
                    } else if row.active {
                        W2
                    } else {
                        W3
                    }))
                    .child(row.title.clone()),
            )
            .when_some(state, |d, (word, color)| {
                d.child(
                    div()
                        .flex_shrink_0()
                        .text_size(crate::theme::spx(11.))
                        .text_color(color)
                        .child(word),
                )
            })
            .child(
                div()
                    .flex_shrink_0()
                    .relative()
                    .min_w(px(22.))
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .justify_end()
                    .child(
                        div()
                            .font_family(mono_family())
                            .text_size(crate::theme::spx(11.))
                            .text_color(ink(if selected { W4 } else { W5 }))
                            .group_hover(group.clone(), |s| s.opacity(0.))
                            .child(row.badge),
                    )
                    .child(
                        icon_button(format!("{id}-more"), GLYPH_MORE)
                            .absolute()
                            .top_0()
                            .right(px(-4.))
                            .opacity(0.)
                            .group_hover(group, |s| s.opacity(1.))
                            .on_click(move |e: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                let _ = desk_more.update(cx, |desk, cx| {
                                    desk.open_menu(
                                        MenuTarget::Tab(more_id.clone()),
                                        below(e.position()),
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
    }

    fn settings_entry(&self) -> impl IntoElement {
        let open = self.snapshot.settings_open;
        div()
            .id("rail-settings")
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(8.))
            .cursor_pointer()
            .text_color(ink(if open { W1 } else { W3 }))
            .when(open, |d| d.bg(tone(0.065)))
            .when(!open, |d| {
                d.hover(|d| d.bg(tone(0.035)).text_color(ink(W2)))
            })
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(crate::desk::OpenSettings), cx);
            })
            .child(icon(GLYPH_SETTINGS, 13.))
            .child(
                div()
                    .flex_1()
                    .text_size(crate::theme::spx(12.5))
                    .child("Settings"),
            )
            .child(mono(11., W5).child("Ctrl+,"))
    }

    fn fleet_list(&self, fleet: Div) -> impl IntoElement {
        let desk_add = self.desk.clone();
        let desk_more = self.desk.clone();
        div()
            .id("fleet")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.fleet_scroll)
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(10.))
                    .h(px(22.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .child(section_label("Fleet"))
                    .child(div().flex_1())
                    .child(icon_button("fleet-new-ws", GLYPH_ADD).on_click(
                        move |_: &ClickEvent, window, cx| {
                            let _ = desk_add.update(cx, |desk, cx| {
                                desk.run_control(Control::NewWorkspace, window, cx);
                            });
                        },
                    ))
                    .child(icon_button("fleet-more", GLYPH_MORE).on_click(
                        move |e: &ClickEvent, window, cx| {
                            let _ = desk_more.update(cx, |desk, cx| {
                                desk.open_menu(MenuTarget::Fleet, below(e.position()), window, cx);
                            });
                        },
                    )),
            )
            // Without this the column squeezes its children once it overflows.
            .child(fleet.flex_shrink_0())
    }

    /// gpui draws no scrollbars, so an overflowing fleet gets a thin thumb of its own.
    fn fleet_thumb(&self) -> Option<Div> {
        let handle = &self.fleet_scroll;
        let (top, height) = scroll_thumb(
            f32::from(handle.bounds().size.height),
            f32::from(handle.max_offset().y),
            f32::from(handle.offset().y),
        )?;
        Some(
            div()
                .absolute()
                .right(px(-5.))
                .top(px(top))
                .w(px(3.))
                .h(px(height))
                .rounded_full()
                .bg(tone(0.16)),
        )
    }
}

impl Render for RailPanel {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.render_count += 1;
        }
        let snap = &self.snapshot;
        let mut inbox_el = div().flex().flex_col().gap(px(1.)).child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(10.))
                .h(px(22.))
                .child(section_label("Inbox"))
                .when(snap.inbox_total > 0, |d| {
                    d.child(mono(11., W3).child(snap.inbox_total.to_string()))
                }),
        );
        for (bucket, (label, rows)) in snap.inbox.iter().enumerate() {
            if rows.is_empty() {
                continue;
            }
            inbox_el = inbox_el.child(
                div()
                    .px(px(10.))
                    .pt(px(6.))
                    .pb(px(2.))
                    .text_size(crate::theme::spx(11.))
                    .text_color(ink(W4))
                    .child(*label),
            );
            for (i, row) in rows.iter().enumerate() {
                inbox_el = inbox_el.child(self.tab_row(row, format!("inbox-{bucket}-{i}").into()));
            }
        }
        if snap.inbox_total == 0 {
            inbox_el = inbox_el.child(
                div()
                    .px(px(10.))
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .text_size(crate::theme::spx(12.))
                    .text_color(ink(W5))
                    .child("All clear"),
            );
        }

        let mut fleet = div().flex().flex_col().gap(px(1.));
        for (gi, group) in snap.fleet.iter().enumerate() {
            if group.director_group {
                for (ti, row) in group.tabs.iter().enumerate() {
                    fleet = fleet.child(self.tab_row(row, format!("fleet-{gi}-{ti}").into()));
                }
                continue;
            }
            let indicator = if group.active_count == 0 {
                mono(11., W5)
                    .child(group.total_tabs.to_string())
                    .into_any_element()
            } else {
                let dot = div().size(px(6.)).rounded_full();
                let dot = if group.blocked {
                    dot.border_1().border_color(ink(W1))
                } else if group.failed {
                    dot.bg(fail(0.9))
                } else {
                    dot.bg(tone(0.88))
                };
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(dot)
                    .child(mono(11., W2).child(group.active_count.to_string()))
                    .into_any_element()
            };
            let hover_group: SharedString = format!("ws-{gi}").into();
            let actions = group.ws_id.clone().map(|id| {
                let (add_id, more_id) = (id.clone(), id);
                let desk_add = self.desk.clone();
                let desk_more = self.desk.clone();
                div()
                    .absolute()
                    .right(px(-4.))
                    .top_0()
                    .flex()
                    .opacity(0.)
                    .group_hover(hover_group.clone(), |s| s.opacity(1.))
                    .child(icon_button(format!("ws-{gi}-add"), GLYPH_ADD).on_click(
                        move |_: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            let _ = desk_add.update(cx, |desk, cx| {
                                desk.run_control(
                                    Control::NewTab {
                                        workspace_id: Some(add_id.clone()),
                                    },
                                    window,
                                    cx,
                                );
                            });
                        },
                    ))
                    .child(icon_button(format!("ws-{gi}-more"), GLYPH_MORE).on_click(
                        move |e: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            let _ = desk_more.update(cx, |desk, cx| {
                                desk.open_menu(
                                    MenuTarget::Workspace(more_id.clone()),
                                    below(e.position()),
                                    window,
                                    cx,
                                );
                            });
                        },
                    ))
            });
            let right_click_id = group.ws_id.clone();
            let toggle_id = group.ws_id.clone();
            let desk_right = self.desk.clone();
            let desk_toggle = self.desk.clone();
            fleet = fleet.child(
                div()
                    .id(hover_group.clone())
                    .group(hover_group.clone())
                    .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, window, cx| {
                        if let Some(id) = &right_click_id {
                            let _ = desk_right.update(cx, |desk, cx| {
                                desk.open_menu(
                                    MenuTarget::Workspace(id.clone()),
                                    e.position,
                                    window,
                                    cx,
                                );
                            });
                        }
                    })
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(30.))
                    .px(px(10.))
                    .mt(px(8.))
                    .rounded(px(8.))
                    .hover(|d| d.bg(tone(0.035)))
                    .cursor_pointer()
                    .on_click(move |_: &ClickEvent, _, cx| {
                        if let Some(id) = &toggle_id {
                            let _ = desk_toggle.update(cx, |desk, cx| {
                                desk.toggle_workspace(id);
                                cx.notify();
                            });
                        }
                    })
                    .child(
                        crate::icons::glyph(if group.open { "\u{E70D}" } else { "\u{E76C}" }, 7.5)
                            .w(px(10.))
                            .text_color(ink(W5)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w(px(150.))
                            .truncate()
                            .text_size(crate::theme::spx(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink(W2))
                            .child(group.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .font_family(mono_family())
                            .text_size(crate::theme::spx(11.5))
                            .text_color(ink(W5))
                            .child(group.branch.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .relative()
                            .h(px(22.))
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .when(actions.is_some(), |d| {
                                        d.group_hover(hover_group.clone(), |s| s.opacity(0.))
                                    })
                                    .child(indicator),
                            )
                            .children(actions),
                    ),
            );
            if group.open {
                for (ti, row) in group.tabs.iter().enumerate() {
                    fleet = fleet.child(self.tab_row(row, format!("fleet-{gi}-{ti}").into()));
                }
            }
        }

        let desk_wheel = self.desk.clone();
        div()
            .w(px(rail_width()))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(14.))
            .px(px(8.))
            .pt(px(4.))
            .pb(px(10.))
            .bg(rail_fill())
            .border_r_1()
            .border_color(tone(0.055))
            .child(inbox_el)
            .child(div().mx(px(10.)).h(px(1.)).bg(tone(0.05)))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .relative()
                    .child(self.fleet_list(fleet))
                    .children(self.fleet_thumb())
                    .child(crate::scroll::scroll_wheel_layer(move |event, _, cx| {
                        desk_wheel
                            .update(cx, |desk, cx| {
                                let handled = crate::scroll::handle_wheel_event(
                                    &mut desk.fleet_smooth,
                                    event,
                                    std::time::Instant::now(),
                                );
                                if handled {
                                    cx.notify();
                                }
                                handled
                            })
                            .unwrap_or(false)
                    })),
            )
            .child(self.settings_entry())
    }
}

impl Desk {
    fn sync_rail_panel(&mut self, window: &Window, cx: &mut Context<Self>) {
        let rail_revision = self.store.rail_revision;
        let selected = self.selected.as_deref();
        let open_workspaces_gen = self.open_workspaces_gen;
        let settings_open = self.settings.is_some();
        let theme_dark = self.theme_mode(window) == crate::theme::Mode::Dark;
        let palette_slate = self.prefs.palette == crate::theme::SurfacePalette::Slate;
        let ui_scale_bits = crate::theme::ui_scale().to_bits();
        let fleet_viewport_bits = f32::from(self.fleet_scroll.bounds().size.height).to_bits();
        let fleet_max_offset_bits = f32::from(self.fleet_scroll.max_offset().y).to_bits();
        let fleet_offset_bits = f32::from(self.fleet_scroll.offset().y).to_bits();
        if self.rail_sync_key.matches(
            rail_revision,
            selected,
            open_workspaces_gen,
            settings_open,
            theme_dark,
            palette_slate,
            ui_scale_bits,
            fleet_viewport_bits,
            fleet_max_offset_bits,
            fleet_offset_bits,
        ) {
            return;
        }
        self.rail_sync_key = RailKey {
            initialized: true,
            rail_revision,
            selected: self.selected.clone(),
            open_workspaces_gen,
            settings_open,
            theme_dark,
            palette_slate,
            ui_scale_bits,
            fleet_viewport_bits,
            fleet_max_offset_bits,
            fleet_offset_bits,
        };
        let snapshot = Arc::new(self.build_rail_snapshot());
        self.rail_panel.update(cx, |panel, _| {
            panel.set_snapshot(snapshot);
        });
        self.rail_cache_gen = self.rail_cache_gen.wrapping_add(1);
    }

    fn build_rail_snapshot(&self) -> RailSnapshot {
        let inbox = self.store.inbox();
        let labels = ["Waiting for you", "Errors", "Done"];
        let inbox_total: usize = inbox.iter().map(|(_, tabs)| tabs.len()).sum();
        let make_row = |tab: &TabDto, depth: u8| {
            let selected = self.selected.as_deref() == Some(tab.id.as_str());
            let priority = self.store.priority(tab);
            RailTabRow::from_tab(tab, depth, selected, priority)
        };
        let inbox_rows: [(&'static str, Vec<RailTabRow>); 3] = std::array::from_fn(|i| {
            let rows = inbox[i]
                .1
                .iter()
                .take(6)
                .map(|tab| make_row(tab, 0))
                .collect();
            (labels[i], rows)
        });

        let mut fleet = Vec::new();
        for (gi, group) in self.store.fleet().into_iter().enumerate() {
            let director_group =
                group.workspace.is_none() && gi == 0 && group.tabs.iter().all(|t| t.depth == 0);
            let tabs: Vec<&TabDto> = group
                .tabs
                .iter()
                .filter_map(|t| self.store.tab(&t.tab_id))
                .collect();
            if director_group {
                let rows = tabs.iter().map(|tab| make_row(tab, 0)).collect();
                fleet.push(RailFleetGroup {
                    director_group: true,
                    ws_id: None,
                    name: String::new(),
                    branch: String::new(),
                    open: true,
                    total_tabs: tabs.len(),
                    active_count: 0,
                    blocked: false,
                    failed: false,
                    tabs: rows,
                });
                continue;
            }
            let (name, branch, ws_id) = match &group.workspace {
                Some(ws) => (
                    ws.name.clone(),
                    ws.git_branch.clone().unwrap_or_default(),
                    Some(ws.id.clone()),
                ),
                None => ("Unassigned".into(), String::new(), None),
            };
            let open = ws_id
                .as_ref()
                .is_none_or(|id| self.open_workspaces.contains(id));
            let mut active_count = 0;
            let mut blocked = false;
            let mut failed = false;
            for tab in &tabs {
                if is_active(tab) {
                    active_count += 1;
                    if tab.status == TabStatus::WaitingInput
                        || self.store.priority(tab) == Priority::Waiting
                    {
                        blocked = true;
                    }
                    if tab.status == TabStatus::Error {
                        failed = true;
                    }
                }
            }
            let rows = if open {
                tabs.iter()
                    .zip(&group.tabs)
                    .map(|(tab, ft)| make_row(tab, ft.depth.min(2)))
                    .collect()
            } else {
                Vec::new()
            };
            fleet.push(RailFleetGroup {
                director_group: false,
                ws_id,
                name,
                branch,
                open,
                total_tabs: tabs.len(),
                active_count,
                blocked,
                failed,
                tabs: rows,
            });
        }

        RailSnapshot {
            inbox_total,
            inbox: inbox_rows,
            fleet,
            settings_open: self.settings.is_some(),
        }
    }

    fn stage_header(&self, tab: &TabDto, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.view_mode(tab);
        let msg_nav = (mode == ViewMode::Feed)
            .then(|| self.message_nav_state())
            .flatten();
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
                .text_size(crate::theme::spx(11.5))
                .text_color(ink(if active { W1 } else { W4 }))
                .when(active, |d| d.bg(tone(0.09)))
                .hover(|d| d.text_color(ink(W1)))
                .cursor_pointer()
                .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                    desk.set_view_mode(&tab_id, target, cx);
                    if target == ViewMode::Terminal {
                        if let Some(term) = desk.terminals.get(&tab_id) {
                            window.focus(&term.focus_handle(cx), cx);
                        }
                    } else {
                        window.focus(&desk.focus, cx);
                    }
                }))
                .child(label)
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
                    .text_size(crate::theme::spx(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink(W1))
                    .truncate()
                    .child(tab.title.clone()),
            )
            .child(
                chip(W3)
                    .id("header-driver")
                    .tooltip(tip(format!(
                        "{} \u{00B7} {}",
                        tab.driver.label(),
                        transport_words(tab)
                    )))
                    .child(tab.driver.badge()),
            )
            .when_some(tab.model.clone(), |d, m| d.child(chip(W4).child(m)))
            .child(chip(status_level(tab).max(W4)).child(status_word(tab)))
            .child(div().flex_1())
            .when_some(msg_nav, |d, (cur, total, can_prev, can_next)| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(26.))
                        .p(px(2.))
                        .gap(px(2.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(tone(0.07))
                        .child(
                            div()
                                .id("nav-msg-prev")
                                .size(px(20.))
                                .rounded(px(5.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(ink(if can_prev { W3 } else { W5 }))
                                .when(can_prev, |b| {
                                    b.cursor_pointer()
                                        .hover(|s| s.bg(tone(0.07)).text_color(ink(W1)))
                                        .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                            desk.jump_message(
                                                JumpFilter::AllMessages,
                                                JumpDir::Prev,
                                                cx,
                                            );
                                        }))
                                })
                                .tooltip(tip("Previous message \u{00B7} Alt+\u{2191}"))
                                .child(crate::icons::glyph(GLYPH_CHEVRON_UP, 10.)),
                        )
                        .child(
                            div()
                                .id("nav-msg-count")
                                .px(px(5.))
                                .tooltip(tip(
                                    "Messages \u{00B7} Alt+\u{2191}/\u{2193} all \u{00B7} Alt+Shift+\u{2191}/\u{2193} agent replies",
                                ))
                                .child(mono(10.5, W4).child(format!("{cur}/{total}"))),
                        )
                        .child(
                            div()
                                .id("nav-msg-next")
                                .size(px(20.))
                                .rounded(px(5.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(ink(if can_next { W3 } else { W5 }))
                                .when(can_next, |b| {
                                    b.cursor_pointer()
                                        .hover(|s| s.bg(tone(0.07)).text_color(ink(W1)))
                                        .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                            desk.jump_message(
                                                JumpFilter::AllMessages,
                                                JumpDir::Next,
                                                cx,
                                            );
                                        }))
                                })
                                .tooltip(tip("Next message \u{00B7} Alt+\u{2193}"))
                                .child(crate::icons::glyph(GLYPH_CHEVRON_DOWN, 10.)),
                        ),
                )
            })
            .when(
                tab.status == TabStatus::Working && self.can_interrupt(tab),
                |d| {
                    let id = tab.id.clone();
                    d.child(
                        div()
                            .id("header-stop")
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(26.))
                            .px(px(10.))
                            .rounded(px(7.))
                            .text_size(crate::theme::spx(11.5))
                            .text_color(ink(W3))
                            .cursor_pointer()
                            .hover(|d| d.bg(tone(0.06)).text_color(ink(W1)))
                            .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                                desk.stop_tab(&id, cx);
                            }))
                            .child(crate::icons::glyph(GLYPH_STOP, 9.))
                            .child("Stop"),
                    )
                },
            )
            .when(tab.has_pty(), |d| {
                d.child(
                    div()
                        .flex()
                        .p(px(2.))
                        .gap(px(2.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(tone(0.07))
                        .child(segment(
                            "seg-feed",
                            "Transcript",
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
            .child({
                let id = tab.id.clone();
                icon_button("header-more", GLYPH_MORE)
                    .size(px(26.))
                    .on_click(cx.listener(move |desk, e: &ClickEvent, window, cx| {
                        desk.open_menu(
                            MenuTarget::Tab(id.clone()),
                            below(e.position()),
                            window,
                            cx,
                        );
                    }))
            })
    }

    /// Height the composer has grown past [`COMPOSER_HEIGHT`].
    fn composer_extra(&self, stage_width: f32, cx: &mut Context<Self>) -> f32 {
        let width = (stage_width - 56.).min(STAGE_MAX_WIDTH);
        self.composer.read(cx).extra_height() + self.attach_tray_height(width)
    }

    fn composer_layer(&self, stage_width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.selected_tab();
        let parent = self
            .selected
            .as_deref()
            .and_then(|id| self.store.parent_of(id))
            .map(|p| p.title.clone());
        let running = tab.is_some_and(|t| t.status == TabStatus::Working);
        let busy = tab.is_some_and(hrn_desk_core::ops::is_busy);
        let has_text =
            !self.composer.read(cx).text().trim().is_empty() || !self.attach.items.is_empty();
        let model = self.cached_model.clone();
        let context = self.context_usage();
        let pill = |text: String, level: f32| {
            div()
                .flex()
                .items_center()
                .h(px(22.))
                .px(px(8.))
                .rounded(px(11.))
                .border_1()
                .border_color(tone(0.07))
                .font_family(mono_family())
                .text_size(crate::theme::spx(10.5))
                .text_color(ink(level))
                .child(text)
        };
        let action = if running && !has_text {
            div()
                .id("composer-stop")
                .size(px(30.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(tone(0.22))
                .cursor_pointer()
                .hover(|d| d.bg(tone(0.08)))
                .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| desk.stop_selected(cx)))
                .child(div().size(px(9.)).rounded(px(2.)).bg(ink(W1)))
        } else {
            div()
                .id("composer-send")
                .size(px(30.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(if has_text { ink(W1) } else { tone(0.08) })
                .cursor_pointer()
                .when(has_text, |d| d.hover(|d| d.bg(ink(1.))))
                .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                    desk.submit_composer(false, false, cx);
                }))
                .child(
                    crate::icons::glyph("\u{E74A}", 12.).text_color(if has_text {
                        on_accent()
                    } else {
                        ink(W4)
                    }),
                )
        };
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(18.))
            .px(px(28.))
            .child(
                glass(self.blur)
                    .w_full()
                    .max_w(px(STAGE_MAX_WIDTH))
                    .mx_auto()
                    .pt(px(12.))
                    .pb(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .children(self.attach_tray(cx))
                    .child(
                        div()
                            .px(px(18.))
                            .text_size(crate::theme::spx(14.))
                            .child(self.composer.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .pl(px(12.))
                            .pr(px(8.))
                            .when_some(tab, |d, t| d.child(pill(t.driver.badge().to_owned(), W3)))
                            .when_some(model, |d, m| d.child(pill(m, W4)))
                            .when_some(context, |d, (used, window)| {
                                d.child(match window {
                                    Some(window) if window > 0 => {
                                        let fraction = (used as f32 / window as f32).clamp(0., 1.);
                                        pill(context_label(used, Some(window)), W4)
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .w(px(36.))
                                                    .h(px(3.))
                                                    .rounded_full()
                                                    .bg(tone(0.1))
                                                    .child(
                                                        div()
                                                            .h_full()
                                                            .rounded_full()
                                                            .w(gpui::relative(fraction))
                                                            .bg(ink(if fraction > 0.8 {
                                                                W1
                                                            } else {
                                                                W3
                                                            })),
                                                    ),
                                            )
                                    }
                                    _ => pill(context_label(used, None), W4),
                                })
                            })
                            .child(div().flex_1())
                            .when_some(
                                composer_hint(stage_width, parent.as_deref(), busy),
                                |d, hint| {
                                    d.child(
                                        mono(10.5, W5)
                                            .mr(px(6.))
                                            .min_w(px(0.))
                                            .truncate()
                                            .child(hint),
                                    )
                                },
                            )
                            .child(
                                div()
                                    .id("composer-attach")
                                    .size(px(30.))
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .border_1()
                                    .border_color(tone(0.1))
                                    .cursor_pointer()
                                    .hover(|d| d.bg(tone(0.08)).border_color(tone(0.18)))
                                    .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                        desk.pick_attachments(cx);
                                    }))
                                    .child(
                                        crate::icons::glyph("\u{E723}", 12.).text_color(ink(W3)),
                                    ),
                            )
                            .child(action),
                    ),
            )
    }

    fn tray_layer(
        &mut self,
        request: &ApprovalRequest,
        stage_width: f32,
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
                .when(primary, |d| d.bg(ink(W1)).text_color(on_accent()))
                .when(!primary, |d| {
                    d.border_1()
                        .border_color(tone(0.12))
                        .text_color(ink(W2))
                        .hover(|d| d.bg(tone(0.06)))
                })
                .child(
                    div()
                        .text_size(crate::theme::spx(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .child(label),
                )
                .child(
                    div()
                        .font_family(mono_family())
                        .text_size(crate::theme::spx(10.5))
                        .opacity(0.6)
                        .child(format!("[{key}]")),
                )
        };
        let targets = request.targets.join("  \u{00B7}  ");
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(20.
                + COMPOSER_HEIGHT
                + self.composer_extra(stage_width, cx)
                + 12.))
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
                    .child(rim(rim_alpha).w(gpui::relative(rim_width)))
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
                                            .text_size(crate::theme::spx(13.))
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
                    .when(i == selected, |d| d.bg(tone(0.085)))
                    .hover(|d| d.bg(tone(0.05)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                        desk.run_palette_action(action.clone(), window, cx);
                    }))
                    .child(mono(10., W5).w(px(70.)).child(item.kind))
                    .child(
                        div()
                            .text_size(crate::theme::spx(13.))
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
                .id("palette-scrim")
                .absolute()
                .inset_0()
                .bg(scrim())
                .occlude()
                .pt(px(TITLEBAR_HEIGHT + 48.))
                .flex()
                .justify_center()
                .items_start()
                .on_click(cx.listener(|_, _: &ClickEvent, window, cx| {
                    window.dispatch_action(Box::new(crate::desk::Dismiss), cx);
                }))
                .child(
                    glass(self.blur)
                        .id("palette")
                        .on_click(|_, _, cx| cx.stop_propagation())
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
                                .border_color(tone(0.07))
                                .child(icon(GLYPH_SEARCH, 14.).text_color(ink(W4)))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(crate::theme::spx(14.))
                                        .child(palette.input.clone()),
                                ),
                        )
                        .children(rows),
                ),
        )
    }
}

impl Render for Desk {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.smoke.frames += 1;
        let frame_sink = self
            .opts
            .smoke
            .is_some()
            .then(|| (std::time::Instant::now(), self.smoke_frame(window)));
        self.sel.borrow_mut().hits.clear();
        self.apply_theme(window);
        let tab = self.selected_tab().cloned();
        let mode = tab.as_ref().map(|t| self.view_mode(t));
        let tray = self.tray_approval();
        // Ambient motion (breathing dots, the approval rim) runs on a coarse timer; scrolling,
        // hover and drags still render at the display rate because input drives those frames.
        let busy = mode == Some(ViewMode::Feed)
            && (tab.as_ref().is_some_and(|t| t.status == TabStatus::Working)
                || tab
                    .as_ref()
                    .and_then(|t| self.store.timelines.get(&t.id))
                    .is_some_and(|t| t.running()));
        let interval = if tray.is_some() {
            Some(std::time::Duration::from_millis(50))
        } else if busy {
            Some(std::time::Duration::from_millis(100))
        } else {
            None
        };
        self.schedule_tick(interval, cx);

        let stage_width = f32::from(window.viewport_size().width) - rail_width();
        let feed_inset = feed_bottom_inset(tray.is_some(), self.composer_extra(stage_width, cx));
        self.tick_smooth_scroll(feed_inset, window);
        self.sync_rail_panel(window, cx);
        let in_settings = self.settings.is_some();
        let stage_body: AnyElement = match (&tab, mode) {
            _ if in_settings => self.settings_page(window, cx),
            (None, _) => div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(18.))
                .child(mono(12., W4).child(match &self.store.connection {
                    Connection::Offline(err) => format!("daemon offline: {}", short(err, 120)),
                    Connection::Reconnecting(err) => {
                        format!("reconnecting to the daemon: {}", short(err, 120))
                    }
                    _ => "no tabs yet".to_owned(),
                }))
                .when_some(
                    match (&self.daemon_start, &self.store.connection) {
                        (crate::desk::DaemonStart::Failed(_), _) => None,
                        (_, Connection::Offline(err) | Connection::Reconnecting(err)) => {
                            Some(err.clone())
                        }
                        _ => None,
                    },
                    |d, err_full| {
                        d.child(
                            crate::settings::button(
                                "stage-copy-conn-err",
                                "Copy error",
                                false,
                                true,
                            )
                            .on_click(cx.listener(
                                move |desk, _: &ClickEvent, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        err_full.clone(),
                                    ));
                                    desk.show_toast("Copied error".into(), cx);
                                },
                            )),
                        )
                    },
                )
                .children(self.daemon_start_panel("stage", cx).map(|p| p.w(px(620.))))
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
                            .border_color(tone(0.06))
                            .bg(term_well())
                            .overflow_hidden()
                            .font_family(mono_family())
                            .child(term),
                    )
                    .child(mono(11., W5).pt(px(6.)).child(format!(
                        "pane {} \u{00B7} {label} \u{00B7} Ctrl+` back \u{00B7} {}",
                        t.pane_id,
                        if cfg!(target_os = "macos") {
                            "Cmd+C/V"
                        } else {
                            "Ctrl+Shift+C/V"
                        }
                    )))
                    .into_any_element()
            }
            // The list runs under the glass composer; its bottom padding keeps the pinned end
            // of the feed clear of it.
            (Some(_), _) => div()
                .flex_1()
                .min_h(px(0.))
                .relative()
                .on_mouse_down(MouseButton::Left, cx.listener(Self::sel_mouse_down))
                .child(
                    list(self.list.clone(), cx.processor(Self::render_row))
                        .size_full()
                        .pb(px(feed_inset)),
                )
                .child(self.selection_layer(feed_inset, cx))
                .child(crate::scroll::scroll_wheel_layer({
                    let view = cx.entity().downgrade();
                    move |event, _, cx| {
                        view.update(cx, |desk, cx| {
                            let is_vertical = match event.delta {
                                gpui::ScrollDelta::Lines(d) => d.y != 0.0,
                                gpui::ScrollDelta::Pixels(d) => d.y != px(0.),
                            };
                            if is_vertical {
                                desk.jump_target = None;
                                desk.jump_focus = None;
                            }
                            let handled = crate::scroll::handle_wheel_event(
                                &mut desk.feed_smooth,
                                event,
                                std::time::Instant::now(),
                            );
                            if handled {
                                cx.notify();
                            }
                            handled
                        })
                        .unwrap_or(false)
                    }
                }))
                .when(self.latest_button(window), |d| {
                    let unseen = self.feed_unseen;
                    d.child(
                        div()
                            .block_mouse_except_scroll()
                            .absolute()
                            .right(px(28.))
                            .bottom(px(feed_inset + 8.))
                            .child(
                                glass(self.blur)
                                    .id("jump-latest")
                                    .debug_selector(|| "jump-latest".into())
                                    .h(px(30.))
                                    .min_w(px(30.))
                                    .when(unseen, |b| b.px(px(11.)))
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(6.))
                                    .cursor_pointer()
                                    .text_color(ink(W3))
                                    .hover(|s| s.border_color(tone(0.22)).text_color(ink(W1)))
                                    .tooltip(tip("Scroll to bottom \u{00B7} Ctrl+End"))
                                    .on_click(cx.listener(|desk, _: &ClickEvent, _, cx| {
                                        desk.jump_to_latest(cx);
                                    }))
                                    .child(crate::icons::glyph(GLYPH_CHEVRON_DOWN, 11.))
                                    .when(unseen, |b| b.child(mono(10.5, W2).child("New"))),
                            ),
                    )
                })
                .into_any_element(),
        };

        // With a tab on screen the empty stage is hidden, so the Start button rides above it.
        let banner = tab
            .as_ref()
            .filter(|_| !in_settings)
            .and_then(|_| self.daemon_start_panel("banner", cx))
            .map(|panel| {
                let why = match &self.store.connection {
                    Connection::Offline(err) => format!("Daemon offline: {}", short(err, 100)),
                    Connection::Reconnecting(err) => {
                        format!("Daemon not running: {}", short(err, 100))
                    }
                    _ => "Daemon not connected".to_owned(),
                };
                div()
                    .flex_shrink_0()
                    .mx(px(20.))
                    .mt(px(10.))
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(fail(0.35))
                    .bg(tone(0.03))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(mono(11.5, W3).child(why))
                    .child(panel)
            });
        let root = div()
            .id("desk-root")
            .key_context(ROOT_CONTEXT)
            .track_focus(&self.focus);
        let root = self.register_actions(root, cx);
        root.size_full()
            .relative()
            .on_drop(crate::attach::on_drop_listener(cx))
            .font_family(sans())
            .bg(base(self.backdrop_blurs(), self.prefs.tint))
            .text_color(ink(W1))
            .flex()
            .flex_col()
            .child(ambient(self.prefs.gradient))
            .child(self.titlebar(window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .overflow_hidden()
                    .child(
                        div()
                            .id(("rail-host", self.rail_cache_gen))
                            .w(px(rail_width()))
                            .h_full()
                            .flex_shrink_0()
                            .when(crate::theme::is_slate(), |d| {
                                d.border_r_1().border_color(tone(0.1))
                            })
                            .child(
                                self.rail_panel
                                    .clone()
                                    .cached(StyleRefinement::default().size_full()),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .relative()
                            .flex()
                            .flex_col()
                            .children(banner)
                            .when_some(tab.clone().filter(|_| !in_settings), |d, t| {
                                d.child(self.stage_header(&t, cx))
                            })
                            .child(stage_body)
                            .when_some(tray.filter(|_| !in_settings), |d, (_, request)| {
                                d.child(self.tray_layer(&request, stage_width, cx))
                            })
                            .when(!in_settings, |d| {
                                d.child(self.composer_layer(stage_width, cx))
                            }),
                    ),
            )
            .children(self.palette_layer(cx))
            .children(self.relay_layer(cx))
            .children(self.menu_layer(window, cx))
            .children(self.modal_layer(window, cx))
            .when_some(self.toast.clone(), |d, (text, _)| {
                d.child(
                    div()
                        .absolute()
                        .top(px(TITLEBAR_HEIGHT + 52.))
                        .right(px(20.))
                        .child(
                            glass(self.blur)
                                .px(px(14.))
                                .py(px(8.))
                                .child(mono(11.5, W2).child(text)),
                        ),
                )
            })
            // Painted last, so it marks the end of this frame's CPU work.
            .when_some(frame_sink, |d, (start, sink)| {
                d.child(
                    canvas(
                        |_, _, _| {},
                        move |_, (), _, _| {
                            sink.borrow_mut()
                                .push(start.elapsed().as_secs_f32() * 1000.);
                        },
                    )
                    .absolute()
                    .size_0(),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_hint_shortens_with_the_stage() {
        let full = composer_hint(1180., Some("Sub-director"), false).unwrap();
        assert!(full.contains("Shift+Enter") && full.contains("Sub-director"));
        let mid = composer_hint(784., Some("Sub-director"), false).unwrap();
        assert!(!mid.contains("Shift+Enter") && mid.contains("Sub-director"));
        assert_eq!(
            composer_hint(640., None, false).as_deref(),
            Some("Enter send")
        );
        assert_eq!(composer_hint(560., Some("x"), false), None);
        assert_eq!(
            composer_hint(784., None, true).as_deref(),
            Some("Enter queue \u{00B7} Alt+Enter steer")
        );
    }

    #[test]
    fn scroll_thumb_tracks_the_offset() {
        assert_eq!(scroll_thumb(400., 0., 0.), None);
        let (top, h) = scroll_thumb(400., 400., 0.).unwrap();
        assert_eq!((top, h), (0., 200.));
        assert_eq!(scroll_thumb(400., 400., -400.), Some((200., 200.)));
        assert_eq!(scroll_thumb(400., 400., -200.), Some((100., 200.)));
        let (_, tiny) = scroll_thumb(400., 100_000., 0.).unwrap();
        assert_eq!(tiny, 24.);
    }

    #[test]
    fn feed_inset_clears_the_composer_and_tray() {
        assert!(feed_bottom_inset(false, 0.) >= COMPOSER_HEIGHT + 18.);
        assert!(feed_bottom_inset(true, 0.) >= feed_bottom_inset(false, 0.) + TRAY_HEIGHT);
        assert_eq!(
            feed_bottom_inset(false, 44.),
            feed_bottom_inset(false, 0.) + 44.
        );
    }

    #[test]
    fn short_truncates_on_char_boundaries() {
        assert_eq!(short("привет мир", 6), "приве\u{2026}");
        assert_eq!(short("a\nb", 5), "a");
    }

    #[test]
    fn window_controls_hide_under_ssd_tiling_and_niri() {
        use gpui::Tiling;

        #[cfg(target_os = "linux")]
        {
            assert!(!show_window_controls_for(Decorations::Server, false));
            assert!(!show_window_controls_for(Decorations::Server, true));
            assert!(!show_window_controls_for(
                Decorations::Client {
                    tiling: Tiling::tiled()
                },
                false,
            ));
            assert!(!show_window_controls_for(
                Decorations::Client {
                    tiling: Tiling::default()
                },
                true,
            ));
            assert!(show_window_controls_for(
                Decorations::Client {
                    tiling: Tiling::default()
                },
                false,
            ));
        }

        #[cfg(windows)]
        {
            assert!(show_window_controls_for(Decorations::Server, false));
            assert!(show_window_controls_for(
                Decorations::Client {
                    tiling: Tiling::tiled()
                },
                false,
            ));
        }
    }
}
