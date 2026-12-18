//! GPUI terminal: an entity that owns the model and the pane connection, and an element that
//! paints the grid straight from the glyph atlas.

use std::cell::Cell;
use std::ops::Range;

use alacritty_terminal::selection::SelectionType;
use futures::StreamExt;
use gpui::{
    App, Bounds, ClipboardItem, Context, Element, ElementId, ElementInputHandler, Entity,
    EventEmitter, FocusHandle, Focusable, FontStyle, FontWeight, GlobalElementId, Hitbox,
    HitboxBehavior, Hsla, InspectorElementId, InteractiveElement, IntoElement, KeyDownEvent,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, PaintQuad, ParentElement, Pixels, Point,
    Render, ScrollEvent, ShapedLine, SharedString, StrikethroughStyle, Style, Styled, Task,
    TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, font, hsla,
    point, px, relative, size,
};
use hrn_desk_core::Client;
use hrn_desk_core::pane_ws::{PaneEvent, PaneWriter, attach_pane};
use hrn_desk_core::streams::StreamHandle;

use crate::ime::ImeState;
use crate::keys::{Mods, encode_key, encode_paste};
use crate::model::{CellView, Frame, TermModel};
use crate::palette::{self, Lum};

actions!(terminal, [Copy, Paste]);

pub const KEY_CONTEXT: &str = "Terminal";
#[cfg(target_os = "linux")]
pub const FONT_FAMILY: &str = "JetBrains Mono";
#[cfg(target_os = "macos")]
pub const FONT_FAMILY: &str = "Menlo";
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub const FONT_FAMILY: &str = "Cascadia Mono";

thread_local! {
    static ACTIVE_FONT: Cell<&'static str> = const { Cell::new(FONT_FAMILY) };
    static FONT_SCALE: Cell<f32> = const { Cell::new(1.0) };
}

/// Overrides the monospace font family used for terminal cells (called once at startup after
/// resolving installed system fonts).
pub fn set_font_family(family: &'static str) {
    ACTIVE_FONT.with(|f| f.set(family));
}

/// Scales terminal cell font size (matching the app's UI scale).
pub fn set_font_scale(scale: f32) {
    let clamped = if scale.is_finite() {
        scale.clamp(0.85, 1.50)
    } else {
        1.0
    };
    FONT_SCALE.with(|s| s.set(clamped));
}

pub fn font_scale() -> f32 {
    FONT_SCALE.with(Cell::get)
}

pub fn font_family() -> &'static str {
    ACTIVE_FONT.with(Cell::get)
}
const FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT: f32 = 1.32;
const PAD: f32 = 10.0;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        gpui::KeyBinding::new("ctrl-shift-c", Copy, Some(KEY_CONTEXT)),
        gpui::KeyBinding::new("ctrl-shift-v", Paste, Some(KEY_CONTEXT)),
        #[cfg(target_os = "macos")]
        gpui::KeyBinding::new("cmd-c", Copy, Some(KEY_CONTEXT)),
        #[cfg(target_os = "macos")]
        gpui::KeyBinding::new("cmd-v", Paste, Some(KEY_CONTEXT)),
    ]);
}

fn gray(lum: Lum, alpha: f32) -> Hsla {
    hsla(0., 0., palette::shade(lum), alpha)
}

pub enum TermSource {
    /// Attach to a daemon pane. Without write access the grid stays at the pane's own size.
    Live {
        client: Client,
        pane_id: String,
        cols: u16,
        rows: u16,
    },
    /// Fixed bytes, for demos and tests.
    Static {
        bytes: Vec<u8>,
        cols: u16,
        rows: u16,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermStatus {
    Connecting,
    Live,
    Closed(Option<String>),
}

#[derive(Clone, Copy, Debug)]
struct Metrics {
    cell_w: Pixels,
    line_h: Pixels,
    font_size: Pixels,
}

pub enum TermEvent {
    StatusChanged,
}

pub struct TerminalView {
    model: TermModel,
    writer: PaneWriter,
    stream: Option<StreamHandle>,
    focus: FocusHandle,
    ime: ImeState,
    status: TermStatus,
    fit_to_bounds: bool,
    metrics: Option<Metrics>,
    grid_origin: Point<Pixels>,
    scroll_accum: f32,
    _pump: Option<Task<()>>,
}

impl EventEmitter<TermEvent> for TerminalView {}

impl Drop for TerminalView {
    fn drop(&mut self) {
        if let Some(stream) = &self.stream {
            stream.cancel();
        }
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    pub fn new(source: TermSource, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        match source {
            TermSource::Static { bytes, cols, rows } => {
                let mut model = TermModel::new(cols, rows);
                model.feed(&bytes);
                Self {
                    model,
                    writer: PaneWriter::disabled(),
                    stream: None,
                    focus,
                    ime: ImeState::default(),
                    status: TermStatus::Live,
                    fit_to_bounds: false,
                    metrics: None,
                    grid_origin: Point::default(),
                    scroll_accum: 0.,
                    _pump: None,
                }
            }
            TermSource::Live {
                client,
                pane_id,
                cols,
                rows,
            } => {
                let (tx, mut rx) = futures::channel::mpsc::unbounded::<PaneEvent>();
                let attachment = attach_pane(&client, &pane_id, move |event| {
                    let _ = tx.unbounded_send(event);
                });
                let pump = cx.spawn(async move |this, cx| {
                    while let Some(first) = rx.next().await {
                        let mut batch = vec![first];
                        while let Ok(event) = rx.try_recv() {
                            batch.push(event);
                        }
                        if this
                            .update(cx, |view, cx| view.apply_events(batch, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                let fit = attachment.writer.is_enabled();
                Self {
                    model: TermModel::new(cols.max(20), rows.max(5)),
                    writer: attachment.writer,
                    stream: Some(attachment.handle),
                    focus,
                    ime: ImeState::default(),
                    status: TermStatus::Connecting,
                    fit_to_bounds: fit,
                    metrics: None,
                    grid_origin: Point::default(),
                    scroll_accum: 0.,
                    _pump: Some(pump),
                }
            }
        }
    }

    pub const fn status(&self) -> &TermStatus {
        &self.status
    }

    pub const fn is_writable(&self) -> bool {
        self.writer.is_enabled()
    }

    pub fn model(&self) -> &TermModel {
        &self.model
    }

    fn apply_events(&mut self, events: Vec<PaneEvent>, cx: &mut Context<Self>) {
        for event in events {
            match event {
                PaneEvent::Output(bytes) => {
                    if self.status == TermStatus::Connecting {
                        self.status = TermStatus::Live;
                        cx.emit(TermEvent::StatusChanged);
                    }
                    self.model.feed(&bytes);
                }
                PaneEvent::Closed(error) => {
                    self.status = TermStatus::Closed(error);
                    cx.emit(TermEvent::StatusChanged);
                }
                PaneEvent::Reattaching => {
                    let cols = u16::try_from(self.model.cols()).unwrap_or(u16::MAX);
                    let rows = u16::try_from(self.model.rows()).unwrap_or(u16::MAX);
                    self.model = TermModel::new(cols, rows);
                    if self.writer.is_enabled() {
                        self.writer.resize(cols, rows);
                    }
                    self.status = TermStatus::Connecting;
                    cx.emit(TermEvent::StatusChanged);
                }
            }
        }
        let replies = self.model.take_replies();
        if !replies.is_empty() {
            self.writer.input(replies);
        }
        cx.notify();
    }

    fn write(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if bytes.is_empty() {
            return;
        }
        self.model.scroll_to_bottom();
        self.model.clear_selection();
        self.writer.input(bytes);
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.ime.is_composing() {
            return;
        }
        let ks = &event.keystroke;
        let mods = Mods {
            ctrl: ks.modifiers.control,
            alt: ks.modifiers.alt,
            shift: ks.modifiers.shift,
        };
        if mods.shift && !mods.ctrl && matches!(ks.key.as_str(), "pageup" | "pagedown") {
            let page = self.model.rows() as i32 - 1;
            self.model
                .scroll_lines(if ks.key == "pageup" { page } else { -page });
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if let Some(bytes) = encode_key(&ks.key, mods, self.model.app_cursor()) {
            self.write(bytes, cx);
            cx.stop_propagation();
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.model.selection_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let bytes = encode_paste(&text, self.model.bracketed_paste());
            self.write(bytes, cx);
        }
    }

    fn cell_at(&self, position: Point<Pixels>) -> Option<(usize, usize)> {
        let m = self.metrics?;
        let local = position - self.grid_origin;
        let col = (f32::from(local.x) / f32::from(m.cell_w)).max(0.) as usize;
        let row = (f32::from(local.y) / f32::from(m.line_h)).max(0.) as usize;
        Some((col, row))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        let Some((col, row)) = self.cell_at(event.position) else {
            return;
        };
        if event.modifiers.shift {
            self.model.update_selection(col, row);
        } else {
            let kind = match event.click_count {
                2 => SelectionType::Semantic,
                3.. => SelectionType::Lines,
                _ => SelectionType::Simple,
            };
            self.model.start_selection(col, row, kind);
        }
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if let Some((col, row)) = self.cell_at(event.position) {
            self.model.update_selection(col, row);
            cx.notify();
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let line_h = self.metrics.map_or(px(17.), |m| m.line_h);
        self.scroll_accum += f32::from(event.delta.pixel_delta(line_h).y) / f32::from(line_h);
        let lines = self.scroll_accum.trunc() as i32;
        if lines != 0 {
            self.scroll_accum -= lines as f32;
            self.model.scroll_lines(lines);
            cx.notify();
        }
    }

    fn cursor_bounds(&self) -> Option<Bounds<Pixels>> {
        let m = self.metrics?;
        let (col, row) = self.model.frame().cursor.unwrap_or((0, 0));
        Some(Bounds::new(
            self.grid_origin + point(m.cell_w * col as f32, m.line_h * row as f32),
            size(m.cell_w, m.line_h),
        ))
    }
}

impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("terminal")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .cursor(gpui::CursorStyle::IBeam)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(TerminalGrid { view: cx.entity() })
    }
}

impl gpui::EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let utf16: Vec<u16> = self.ime.marked().encode_utf16().collect();
        let start = range.start.min(utf16.len());
        let end = range.end.clamp(start, utf16.len());
        *adjusted_range = Some(start..end);
        Some(String::from_utf16_lossy(&utf16[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.ime.caret(),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.ime.marked_range()
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.ime.unmark();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bytes = self.ime.commit(text);
        self.write(bytes, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime.mark(new_text);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.cursor_bounds()
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

struct TerminalGrid {
    view: Entity<TerminalView>,
}

pub struct GridPaint {
    quads: Vec<PaintQuad>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    overlay: Vec<PaintQuad>,
    overlay_lines: Vec<(Point<Pixels>, ShapedLine)>,
    line_h: Pixels,
    _hitbox: Hitbox,
}

fn metrics(window: &Window) -> Metrics {
    let base_px = (FONT_SIZE * font_scale()).max(1.0);
    let font_size = px(base_px);
    let text = window.text_system();
    let id = text.resolve_font(&font(font_family()));
    let cell_w = text
        .advance(id, font_size, 'm')
        .map_or(px(base_px * 0.6), |s| s.width);
    Metrics {
        cell_w,
        line_h: px((base_px * LINE_HEIGHT).round()),
        font_size,
    }
}

fn run_for(cell: &CellView, len: usize) -> TextRun {
    let mut f = font(font_family());
    if cell.bold {
        f.weight = FontWeight::BOLD;
    }
    if cell.italic {
        f.style = FontStyle::Italic;
    }
    TextRun {
        len,
        font: f,
        color: gray(cell.fg, 1.),
        background_color: None,
        underline: cell.underline.then_some(UnderlineStyle {
            thickness: px(1.),
            color: None,
            wavy: false,
        }),
        strikethrough: cell.strike.then_some(StrikethroughStyle {
            thickness: px(1.),
            color: None,
        }),
    }
}

fn same_style(a: &CellView, b: &CellView) -> bool {
    a.fg == b.fg
        && a.bold == b.bold
        && a.italic == b.italic
        && a.underline == b.underline
        && a.strike == b.strike
}

/// Shapes one row as segments; a wide glyph always starts a new segment so `force_width`
/// can keep every other glyph on the cell grid.
fn shape_row(
    row: &[CellView],
    origin: Point<Pixels>,
    m: Metrics,
    window: &Window,
    out: &mut Vec<(Point<Pixels>, ShapedLine)>,
) {
    let last = row
        .iter()
        .rposition(|c| c.ch != ' ' || c.underline || c.strike);
    let Some(last) = last else { return };
    let mut col = 0usize;
    let mut i = 0usize;
    while i <= last {
        let start_col = col;
        let mut text = String::new();
        let mut runs: Vec<TextRun> = Vec::new();
        let mut prev: Option<&CellView> = None;
        while i <= last {
            let cell = &row[i];
            if cell.wide && !text.is_empty() {
                break;
            }
            let before = text.len();
            text.push(cell.ch);
            let len = text.len() - before;
            match (prev, runs.last_mut()) {
                (Some(p), Some(run)) if same_style(p, cell) => run.len += len,
                _ => runs.push(run_for(cell, len)),
            }
            prev = Some(cell);
            i += 1;
            col += if cell.wide { 2 } else { 1 };
            if cell.wide {
                break;
            }
        }
        if text.trim().is_empty() && runs.iter().all(|r| r.underline.is_none()) {
            continue;
        }
        let force = (!prev.is_some_and(|p| p.wide)).then_some(m.cell_w);
        let shaped =
            window
                .text_system()
                .shape_line(SharedString::from(text), m.font_size, &runs, force);
        out.push((origin + point(m.cell_w * start_col as f32, px(0.)), shaped));
    }
}

impl Element for TerminalGrid {
    type RequestLayoutState = ();
    type PrepaintState = GridPaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> GridPaint {
        let m = metrics(window);
        let origin = bounds.origin + point(px(PAD), px(PAD));
        let focused = self.view.read(cx).focus.is_focused(window);
        let frame: Frame = self.view.update(cx, |view, _| {
            view.metrics = Some(m);
            view.grid_origin = origin;
            if view.fit_to_bounds {
                let cols = ((f32::from(bounds.size.width) - 2. * PAD) / f32::from(m.cell_w))
                    .floor()
                    .max(20.) as u16;
                let rows = ((f32::from(bounds.size.height) - 2. * PAD) / f32::from(m.line_h))
                    .floor()
                    .max(5.) as u16;
                if view.model.resize(cols, rows) {
                    view.writer.resize(cols, rows);
                }
            }
            view.model.frame()
        });
        let ime_text = self.view.read(cx).ime.marked().to_owned();

        let mut quads = Vec::new();
        let mut lines = Vec::new();
        for (r, row) in frame.rows.iter().enumerate() {
            let y = origin.y + m.line_h * r as f32;
            let mut col = 0usize;
            let mut run: Option<(usize, usize, Hsla)> = None;
            let flush = |run: &mut Option<(usize, usize, Hsla)>, quads: &mut Vec<PaintQuad>| {
                if let Some((start, end, color)) = run.take() {
                    quads.push(fill(
                        Bounds::new(
                            point(origin.x + m.cell_w * start as f32, y),
                            size(m.cell_w * (end - start) as f32, m.line_h),
                        ),
                        color,
                    ));
                }
            };
            for cell in row {
                let width = if cell.wide { 2 } else { 1 };
                let color = if cell.selected {
                    Some(gray(palette::SELECTION, 0.9))
                } else {
                    cell.bg.map(|bg| gray(bg, 0.92))
                };
                match (color, run.as_mut()) {
                    (Some(c), Some((_, end, rc))) if *rc == c && *end == col => *end += width,
                    (Some(c), _) => {
                        flush(&mut run, &mut quads);
                        run = Some((col, col + width, c));
                    }
                    (None, _) => flush(&mut run, &mut quads),
                }
                col += width;
            }
            flush(&mut run, &mut quads);

            let mut row = row.clone();
            if focused
                && ime_text.is_empty()
                && let Some((cc, cr)) = frame.cursor
                && cr == r
            {
                let mut c = 0;
                for cell in &mut row {
                    if c == cc {
                        cell.fg = palette::BACKGROUND;
                        break;
                    }
                    c += if cell.wide { 2 } else { 1 };
                }
            }
            shape_row(&row, point(origin.x, y), m, window, &mut lines);
        }

        let mut overlay = Vec::new();
        let mut overlay_lines = Vec::new();
        if let Some((cc, cr)) = frame.cursor {
            let at = origin + point(m.cell_w * cc as f32, m.line_h * cr as f32);
            if !ime_text.is_empty() {
                let cells = ime_text.chars().count() as f32 * 2.;
                quads.push(fill(
                    Bounds::new(at, size(m.cell_w * cells, m.line_h)),
                    gray(palette::BACKGROUND, 1.),
                ));
                let run = TextRun {
                    len: ime_text.len(),
                    font: font(font_family()),
                    color: gray(palette::CURSOR, 1.),
                    background_color: None,
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: None,
                        wavy: false,
                    }),
                    strikethrough: None,
                };
                let shaped = window.text_system().shape_line(
                    SharedString::from(ime_text),
                    m.font_size,
                    &[run],
                    None,
                );
                overlay_lines.push((at, shaped));
            } else if focused {
                quads.push(fill(
                    Bounds::new(at, size(m.cell_w, m.line_h)),
                    gray(palette::CURSOR, 0.92),
                ));
            } else {
                overlay.push(gpui::outline(
                    Bounds::new(at, size(m.cell_w, m.line_h)),
                    gray(palette::CURSOR, 0.55),
                    gpui::BorderStyle::Solid,
                ));
            }
        }

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        GridPaint {
            quads,
            lines,
            overlay,
            overlay_lines,
            line_h: m.line_h,
            _hitbox: hitbox,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        state: &mut GridPaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.view.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            for quad in state.quads.drain(..) {
                window.paint_quad(quad);
            }
            for (origin, line) in &state.lines {
                let _ = line.paint(*origin, state.line_h, TextAlign::Left, None, window, cx);
            }
            for quad in state.overlay.drain(..) {
                window.paint_quad(quad);
            }
            for (origin, line) in &state.overlay_lines {
                let _ = line.paint(*origin, state.line_h, TextAlign::Left, None, window, cx);
            }
        });
    }
}

pub fn status_label(view: &TerminalView) -> &'static str {
    match (view.status(), view.is_writable()) {
        (TermStatus::Connecting, _) => "connecting",
        (TermStatus::Live, true) => "live",
        (TermStatus::Live, false) => "read-only",
        (TermStatus::Closed(_), _) => "closed",
    }
}
