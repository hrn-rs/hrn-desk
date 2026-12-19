//! Plain-text input used by the composer and the palette. Text arrives through the platform
//! input handler, so keyboard layouts and IME composition work; editing keys are handled here.

use std::cell::Cell;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClipboardEntry, ClipboardItem, Context, Element, ElementId, ElementInputHandler,
    Entity, EventEmitter, FocusHandle, Focusable, GlobalElementId, InspectorElementId,
    InteractiveElement, IntoElement, KeyDownEvent, LayoutId, MouseButton, ParentElement, Pixels,
    Point, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Style, Styled,
    StyledText, TextRun, UTF16Selection, UnderlineStyle, Window, canvas, div, fill, point, px,
    relative, size,
};

use crate::theme::{W1, W4, ink, tone};

/// Height of one wrapped input line.
pub const LINE_H: f32 = 22.;
/// The composer grows to this many lines, then scrolls.
pub const MAX_LINES: usize = 9;
const CARET_H: f32 = 18.;

/// Visible height for wrapped content `content` px tall, capped at `max_lines`.
pub fn visible_height(content: f32, max_lines: usize) -> f32 {
    content.clamp(LINE_H, LINE_H * max_lines as f32)
}

/// Scroll distance from the top that keeps `top..bottom` of the content inside a viewport
/// `viewport` px tall that currently starts `scroll` px down.
pub fn reveal(scroll: f32, viewport: f32, top: f32, bottom: f32) -> f32 {
    if top < scroll {
        top
    } else if bottom > scroll + viewport {
        bottom - viewport
    } else {
        scroll
    }
}

pub enum InputEvent {
    Submit {
        to_parent: bool,
        /// Alt+Enter: deliver now, interrupting the running turn.
        steer: bool,
    },
    Cancel,
    Up,
    Down,
    /// Tab or Shift+Tab: move to the next or previous form field.
    Tab {
        back: bool,
    },
    Changed,
    /// Ctrl+V with an image and no text on the clipboard.
    PasteImage(gpui::Image),
    /// Ctrl+V with file paths (`ExternalPaths` or a `file://` URI list) on the clipboard.
    PastePaths(Vec<PathBuf>),
}

pub struct TextInput {
    focus: FocusHandle,
    text: String,
    /// Byte offset of the caret.
    caret: usize,
    /// Byte offset of the other end of the selection; equal to `caret` when nothing is selected.
    anchor: usize,
    marked: Option<String>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// The last edit was typing, so further typing joins its undo step.
    typing: bool,
    placeholder: SharedString,
    multiline: bool,
    bounds: Option<Bounds<Pixels>>,
    scroll: ScrollHandle,
    smooth: crate::scroll::SmoothScroll,
    /// Height of the wrapped content as last laid out.
    content_height: Rc<Cell<f32>>,
    /// Guards against stuck `shift` modifiers on Linux Wayland/Niri (e.g. after `Alt+Shift` /
    /// `Ctrl+Shift` layout toggles or `wl_keyboard::Leave` focus loss).
    shift_stuck: bool,
    prev_shift: bool,
    activation_sub: Option<gpui::Subscription>,
}

struct Snapshot {
    text: String,
    caret: usize,
    anchor: usize,
}

const UNDO_LIMIT: usize = 200;

impl EventEmitter<InputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn utf16_to_byte(s: &str, utf16: usize) -> usize {
    let mut count = 0;
    for (i, ch) in s.char_indices() {
        if count >= utf16 {
            return i;
        }
        count += ch.len_utf16();
    }
    s.len()
}

fn byte_to_utf16(s: &str, byte: usize) -> usize {
    s[..byte.min(s.len())].encode_utf16().count()
}

fn prev_char(s: &str, at: usize) -> usize {
    s[..at].char_indices().next_back().map_or(0, |(i, _)| i)
}

fn next_char(s: &str, at: usize) -> usize {
    s[at..].chars().next().map_or(at, |c| at + c.len_utf8())
}

fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Start of the word before `at`: skips whitespace, then one run of word or punctuation chars.
fn prev_word(s: &str, at: usize) -> usize {
    let mut chars = s[..at]
        .char_indices()
        .rev()
        .skip_while(|(_, c)| c.is_whitespace());
    let Some((mut start, first)) = chars.next() else {
        return 0;
    };
    for (i, c) in chars {
        if char_class(c) != char_class(first) {
            break;
        }
        start = i;
    }
    start
}

/// End of the word after `at`, mirroring [`prev_word`].
fn next_word(s: &str, at: usize) -> usize {
    let mut chars = s[at..]
        .char_indices()
        .skip_while(|(_, c)| c.is_whitespace());
    let Some((i, first)) = chars.next() else {
        return s.len();
    };
    let mut end = at + i + first.len_utf8();
    for (i, c) in chars {
        if char_class(c) != char_class(first) {
            break;
        }
        end = at + i + c.len_utf8();
    }
    end
}

impl TextInput {
    pub fn new(placeholder: &str, multiline: bool, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            text: String::new(),
            caret: 0,
            anchor: 0,
            marked: None,
            undo: Vec::new(),
            redo: Vec::new(),
            typing: false,
            placeholder: placeholder.to_owned().into(),
            multiline,
            bounds: None,
            scroll: ScrollHandle::new(),
            smooth: crate::scroll::SmoothScroll::panel(),
            content_height: Rc::new(Cell::new(LINE_H)),
            shift_stuck: false,
            prev_shift: false,
            activation_sub: None,
        }
    }

    fn max_lines(&self) -> usize {
        if self.multiline { MAX_LINES } else { 1 }
    }

    /// How much taller than one line the input currently draws.
    pub fn extra_height(&self) -> f32 {
        visible_height(self.content_height.get(), self.max_lines()) - LINE_H
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replaces the whole text, as a fresh start with nothing to undo.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        text.clone_into(&mut self.text);
        self.caret = self.text.len();
        self.anchor = self.caret;
        self.marked = None;
        self.undo.clear();
        self.redo.clear();
        self.typing = false;
        self.smooth.cancel();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>) {
        self.placeholder = placeholder.into();
    }

    fn selection(&self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    fn selected_text(&self) -> &str {
        &self.text[self.selection()]
    }

    fn move_to(&mut self, at: usize, extend: bool) {
        self.caret = at;
        if !extend {
            self.anchor = at;
        }
        self.typing = false;
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            caret: self.caret,
            anchor: self.anchor,
        }
    }

    fn restore(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        self.text = snapshot.text;
        self.caret = snapshot.caret;
        self.anchor = snapshot.anchor;
        self.typing = false;
        self.smooth.cancel();
        cx.emit(InputEvent::Changed);
    }

    /// Puts `s` in place of `range` and the caret after it. Typed text joins the previous
    /// typing into one undo step.
    fn replace(&mut self, range: Range<usize>, s: &str, typed: bool, cx: &mut Context<Self>) {
        if range.is_empty() && s.is_empty() {
            return;
        }
        if !(typed && self.typing && range.is_empty()) {
            if self.undo.len() == UNDO_LIMIT {
                self.undo.remove(0);
            }
            self.undo.push(self.snapshot());
        }
        self.redo.clear();
        self.text.replace_range(range.clone(), s);
        self.caret = range.start + s.len();
        self.anchor = self.caret;
        self.typing = typed;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn insert(&mut self, s: &str, cx: &mut Context<Self>) {
        self.replace(self.selection(), s, false, cx);
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.undo.pop() {
            self.redo.push(self.snapshot());
            self.restore(snapshot, cx);
        }
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.redo.pop() {
            self.undo.push(self.snapshot());
            self.restore(snapshot, cx);
        }
    }

    /// Deletes the selection, or the span from the caret to `to` when nothing is selected.
    fn delete_toward(&mut self, to: usize, cx: &mut Context<Self>) {
        let range = if self.caret != self.anchor {
            self.selection()
        } else {
            self.caret.min(to)..self.caret.max(to)
        };
        self.replace(range, "", false, cx);
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        if let Some(paths) = item.entries().iter().find_map(|e| match e {
            ClipboardEntry::ExternalPaths(paths) if !paths.paths().is_empty() => {
                Some(paths.paths().to_vec())
            }
            ClipboardEntry::String(_)
            | ClipboardEntry::Image(_)
            | ClipboardEntry::ExternalPaths(_) => None,
        }) {
            cx.emit(InputEvent::PastePaths(paths));
            return;
        }
        if let Some(text) = item.text() {
            if let Some(paths) = parse_file_uri_list(&text)
                && paths.iter().all(|p| p.exists())
            {
                cx.emit(InputEvent::PastePaths(paths));
                return;
            }
            let text = if self.multiline {
                text.replace("\r\n", "\n")
            } else {
                text.replace(['\r', '\n'], " ")
            };
            self.insert(&text, cx);
        } else if let Some(image) = item.entries().iter().find_map(|e| match e {
            ClipboardEntry::Image(image) => Some(image.clone()),
            ClipboardEntry::String(_) | ClipboardEntry::ExternalPaths(_) => None,
        }) {
            cx.emit(InputEvent::PasteImage(image));
        }
    }

    fn on_modifiers_changed(
        &mut self,
        event: &gpui::ModifiersChangedEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        let m = event.modifiers;
        if !m.shift {
            self.shift_stuck = false;
            self.prev_shift = false;
        } else if m.alt || m.control {
            // Layout-switch chords (Alt+Shift / Ctrl+Shift) can leave Shift latched in XKB/Wayland.
            self.shift_stuck = true;
            self.prev_shift = true;
        } else {
            // Only a fresh standalone false -> true transition clears a stuck Shift latch;
            // releasing Alt/Ctrl while Shift remains held/latched keeps the guard armed.
            if !self.prev_shift {
                self.shift_stuck = false;
            }
            self.prev_shift = true;
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        let ks = &event.keystroke;
        self.smooth.cancel();
        let m = ks.modifiers;
        if !m.shift {
            self.shift_stuck = false;
            self.prev_shift = false;
        } else if !m.control
            && !m.alt
            && !m.platform
            && !window.capslock().on
            && ks
                .key_char
                .as_deref()
                .is_some_and(|s| s.chars().any(char::is_lowercase))
        {
            // Physically impossible unless Shift is stuck/latched in the compositor or backend.
            self.shift_stuck = true;
            self.prev_shift = true;
        }
        let accel = m.control || (cfg!(target_os = "macos") && m.platform);
        let word = m.control || (cfg!(target_os = "macos") && m.alt);
        let has_selection = self.caret != self.anchor;
        let effective_shift = m.shift && !self.shift_stuck && !m.control && !m.alt;
        let mut handled = true;
        match ks.key.as_str() {
            "enter" if effective_shift && self.multiline => self.insert("\n", cx),
            "enter" => cx.emit(InputEvent::Submit {
                to_parent: m.control,
                steer: m.alt,
            }),
            "escape" => cx.emit(InputEvent::Cancel),
            "tab" => cx.emit(InputEvent::Tab { back: m.shift }),
            "up" if !m.alt && !m.control => cx.emit(InputEvent::Up),
            "down" if !m.alt && !m.control => cx.emit(InputEvent::Down),
            "backspace" => {
                let to = if word {
                    prev_word(&self.text, self.caret)
                } else {
                    prev_char(&self.text, self.caret)
                };
                self.delete_toward(to, cx);
            }
            "delete" => {
                let to = if word {
                    next_word(&self.text, self.caret)
                } else {
                    next_char(&self.text, self.caret)
                };
                self.delete_toward(to, cx);
            }
            "left" => {
                let to = if word {
                    prev_word(&self.text, self.caret)
                } else if has_selection && !m.shift {
                    self.selection().start
                } else {
                    prev_char(&self.text, self.caret)
                };
                self.move_to(to, m.shift);
            }
            "right" => {
                let to = if word {
                    next_word(&self.text, self.caret)
                } else if has_selection && !m.shift {
                    self.selection().end
                } else {
                    next_char(&self.text, self.caret)
                };
                self.move_to(to, m.shift);
            }
            "home" => self.move_to(0, m.shift),
            "end" => self.move_to(self.text.len(), m.shift),
            "a" if accel => {
                self.anchor = 0;
                self.move_to(self.text.len(), true);
            }
            // With nothing selected Ctrl+C / Cmd+C copies the whole text.
            "c" if accel && !self.text.is_empty() => {
                let copied = if has_selection {
                    self.selected_text()
                } else {
                    &self.text
                };
                cx.write_to_clipboard(ClipboardItem::new_string(copied.to_owned()));
            }
            "x" if accel && has_selection => {
                cx.write_to_clipboard(ClipboardItem::new_string(self.selected_text().to_owned()));
                self.insert("", cx);
            }
            "v" if accel => self.paste(cx),
            "z" if accel && m.shift => self.redo(cx),
            "z" if accel => self.undo(cx),
            "y" if accel => self.redo(cx),
            _ => handled = false,
        }
        if handled {
            cx.notify();
            cx.stop_propagation();
        }
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.activation_sub.is_none() {
            self.activation_sub = Some(cx.observe_window_activation(window, |this, window, _| {
                if !window.is_window_active() {
                    // GPUI's Wayland backend does not clear modifier state on wl_keyboard::Leave.
                    this.shift_stuck = true;
                    this.prev_shift = false;
                }
            }));
        }
        if self.multiline
            && crate::scroll::apply_to_scroll_handle(
                &mut self.smooth,
                &self.scroll,
                std::time::Instant::now(),
            )
        {
            window.request_animation_frame();
        }
        let focused = self.focus.is_focused(window);
        let caret_at = self.caret.min(self.text.len());
        let marked = self.marked.clone().unwrap_or_default();
        let empty = self.text.is_empty() && marked.is_empty();
        let text_style = window.text_style();

        // One wrapped text for everything typed, so long lines break inside the input.
        let (shown, caret_ix, runs) = if empty {
            let placeholder = self.placeholder.to_string();
            let run = TextRun {
                color: ink(W4),
                ..text_style.to_run(placeholder.len())
            };
            (placeholder, 0, vec![run])
        } else if marked.is_empty() {
            let selection = self.selection();
            let runs = vec![
                text_style.to_run(selection.start),
                TextRun {
                    background_color: Some(tone(0.22)),
                    ..text_style.to_run(selection.len())
                },
                text_style.to_run(self.text.len() - selection.end),
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect();
            (self.text.clone(), caret_at, runs)
        } else {
            let (before, after) = self.text.split_at(caret_at);
            let mut runs = vec![
                text_style.to_run(before.len()),
                TextRun {
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: None,
                        wavy: false,
                    }),
                    ..text_style.to_run(marked.len())
                },
                text_style.to_run(after.len()),
            ];
            runs.retain(|r| r.len > 0);
            (
                format!("{before}{marked}{after}"),
                before.len() + marked.len(),
                runs,
            )
        };
        let text = StyledText::new(shown).with_runs(runs);
        let layout = text.layout().clone();
        let scroll = self.scroll.clone();
        let content_height = self.content_height.clone();
        let line_h = f32::from(crate::theme::spx(LINE_H));
        let caret_h = f32::from(crate::theme::spx(CARET_H));
        let max_h = crate::theme::spx(LINE_H * self.max_lines() as f32);

        div()
            .id("text-input")
            .key_context(if self.multiline {
                "Composer"
            } else {
                "PaletteInput"
            })
            .track_focus(&self.focus)
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)),
            )
            .cursor(gpui::CursorStyle::IBeam)
            .w_full()
            .relative()
            .child(InputHandlerHost { view: cx.entity() })
            .child(
                div()
                    .id("text-input-scroll")
                    .w_full()
                    .max_h(max_h)
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .line_height(crate::theme::spx(LINE_H))
                            .text_color(ink(W1))
                            .child(text)
                            .child(
                                canvas(
                                    move |bounds, window, _| {
                                        content_height.set(f32::from(bounds.size.height));
                                        let at = layout
                                            .position_for_index(caret_ix)
                                            .unwrap_or(bounds.origin);
                                        // Keep the caret line inside the scrolled viewport.
                                        let top = f32::from(at.y - bounds.origin.y);
                                        let viewport = f32::from(scroll.bounds().size.height);
                                        let current = -f32::from(scroll.offset().y);
                                        if focused && viewport > 0. {
                                            let wanted =
                                                reveal(current, viewport, top, top + line_h);
                                            if (wanted - current).abs() >= 0.5 {
                                                scroll.set_offset(point(px(0.), px(-wanted)));
                                                window.request_animation_frame();
                                            }
                                        }
                                        at + point(px(0.), px((line_h - caret_h) / 2.))
                                    },
                                    move |_, at, window, _| {
                                        if focused {
                                            window.paint_quad(fill(
                                                Bounds::new(at, size(px(1.5), px(caret_h))),
                                                ink(W1),
                                            ));
                                        }
                                    },
                                )
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full(),
                            ),
                    ),
            )
            .when(self.multiline, |d| {
                d.child(crate::scroll::scroll_wheel_layer({
                    let view = cx.entity().downgrade();
                    move |event, _, cx| {
                        view.update(cx, |input, cx| {
                            if f32::from(input.scroll.max_offset().y) <= 0.5 {
                                input.smooth.cancel();
                                return false;
                            }
                            let handled = crate::scroll::handle_wheel_event(
                                &mut input.smooth,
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
            })
    }
}

/// Zero-size element that registers the platform input handler while focused.
struct InputHandlerHost {
    view: Entity<TextInput>,
}

impl Element for InputHandlerHost {
    type RequestLayoutState = ();
    type PrepaintState = ();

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
        let style = Style {
            position: gpui::Position::Absolute,
            size: gpui::Size {
                width: relative(1.).into(),
                height: relative(1.).into(),
            },
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.view.read(cx).focus.clone();
        self.view.update(cx, |input, _| input.bounds = Some(bounds));
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );
    }
}

impl gpui::EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let start = utf16_to_byte(&self.text, range.start);
        let end = utf16_to_byte(&self.text, range.end).max(start);
        *adjusted = Some(byte_to_utf16(&self.text, start)..byte_to_utf16(&self.text, end));
        Some(self.text[start..end].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let selection = self.selection();
        Some(UTF16Selection {
            range: byte_to_utf16(&self.text, selection.start)
                ..byte_to_utf16(&self.text, selection.end),
            reversed: self.caret < self.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let marked = self.marked.as_ref()?;
        let at = byte_to_utf16(&self.text, self.caret);
        Some(at..at + marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_marked = self.marked.take().is_some();
        if !was_marked
            && (self.prev_shift || window.modifiers().shift)
            && !window.capslock().on
            && text.chars().any(char::is_lowercase)
        {
            // Physically impossible unless Shift is stuck/latched in the compositor or backend.
            self.shift_stuck = true;
            self.prev_shift = true;
        }
        let text: String = text
            .chars()
            .filter(|c| !c.is_control() || (*c == '\n' && self.multiline))
            .collect();
        if !text.is_empty() {
            self.replace(self.selection(), &text, true, cx);
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.marked.is_none() && self.caret != self.anchor {
            self.insert("", cx);
        }
        self.marked = (!new_text.is_empty()).then(|| new_text.to_owned());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let b = self.bounds.unwrap_or(element_bounds);
        Some(Bounds::new(
            b.origin + Point::new(px(0.), b.size.height),
            gpui::size(px(2.), px(18.)),
        ))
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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[test]
    fn height_grows_by_line_then_caps() {
        assert_eq!(visible_height(0., MAX_LINES), LINE_H);
        assert_eq!(visible_height(LINE_H * 3., MAX_LINES), LINE_H * 3.);
        assert_eq!(
            visible_height(LINE_H * 40., MAX_LINES),
            LINE_H * MAX_LINES as f32
        );
        assert_eq!(visible_height(LINE_H * 4., 1), LINE_H);
    }

    #[test]
    fn reveal_scrolls_only_as_far_as_the_caret_needs() {
        // Caret below the viewport: bring its line to the bottom edge.
        assert_eq!(reveal(0., 198., 300., 322.), 124.);
        // Above: bring it to the top.
        assert_eq!(reveal(124., 198., 44., 66.), 44.);
        // Already visible: stay.
        assert_eq!(reveal(124., 198., 200., 222.), 124.);
    }

    struct Host(Entity<TextInput>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(240.))
                .text_size(crate::theme::spx(14.))
                .child(self.0.clone())
        }
    }

    fn composer(cx: &mut TestAppContext) -> (Entity<TextInput>, &mut VisualTestContext) {
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| TextInput::new("Message", true, cx))));
        let input = cx.read(|cx| host.read(cx).0.clone());
        cx.update(|window, cx| window.focus(&input.focus_handle(cx), cx));
        (input, cx)
    }

    fn type_text(input: &Entity<TextInput>, text: &str, cx: &mut VisualTestContext) {
        input.update(cx, |input, cx| input.insert(text, cx));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn long_input_wraps_inside_its_width_and_grows(cx: &mut TestAppContext) {
        let (input, cx) = composer(cx);
        type_text(&input, "short", cx);
        assert_eq!(input.read_with(cx, |i, _| i.extra_height()), 0.);

        let words = "wrap these words inside the composer instead of running off ".repeat(2);
        type_text(&input, &words, cx);
        let (content, bounds) = input.read_with(cx, |i, _| (i.content_height.get(), i.bounds));
        assert!(
            content >= LINE_H * 3.,
            "expected wrapped lines, got {content}px"
        );
        let bounds = bounds.unwrap();
        assert!(
            bounds.size.width <= px(240.),
            "input widened to {:?}",
            bounds.size
        );
        let extra = input.read_with(cx, |i, _| i.extra_height());
        assert_eq!(extra, content - LINE_H);
    }

    #[gpui::test]
    fn tall_input_stops_growing_and_scrolls_to_the_caret(cx: &mut TestAppContext) {
        let (input, cx) = composer(cx);
        type_text(&input, &"line\n".repeat(30), cx);
        cx.run_until_parked();
        let (content, extra, offset) = input.read_with(cx, |i, _| {
            (
                i.content_height.get(),
                i.extra_height(),
                i.scroll.offset().y,
            )
        });
        assert!(content > LINE_H * MAX_LINES as f32);
        assert_eq!(extra, LINE_H * (MAX_LINES - 1) as f32);
        // The caret sits on the last line, so the view scrolled to the end.
        assert_eq!(-f32::from(offset), content - LINE_H * MAX_LINES as f32);
    }

    #[test]
    fn utf16_offsets_round_trip_through_cyrillic_and_astral() {
        let s = "ж𝄞x";
        assert_eq!(byte_to_utf16(s, s.len()), 4);
        assert_eq!(utf16_to_byte(s, 1), 2);
        assert_eq!(utf16_to_byte(s, 3), 6);
        assert_eq!(utf16_to_byte(s, 9), s.len());
    }

    #[test]
    fn word_moves_skip_space_then_one_run_in_any_script() {
        let s = "say привет, мир  now";
        let comma = s.find(',').unwrap();
        assert_eq!(prev_word(s, s.len()), s.len() - 3);
        assert_eq!(prev_word(s, s.find("now").unwrap()), s.find("мир").unwrap());
        assert_eq!(prev_word(s, comma + 1), comma);
        assert_eq!(prev_word(s, comma), s.find("привет").unwrap());
        assert_eq!(prev_word(s, 2), 0);
        assert_eq!(prev_word("   ", 3), 0);
        assert_eq!(next_word(s, 0), 3);
        assert_eq!(next_word(s, 3), comma);
        assert_eq!(next_word(s, comma), comma + 1);
        assert_eq!(
            next_word(s, s.find("мир").unwrap() + 2),
            s.find("  now").unwrap()
        );
        assert_eq!(next_word("a  ", 1), 3);
    }

    fn state(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> (String, String) {
        input.read_with(cx, |i, _| (i.text.clone(), i.selected_text().to_owned()))
    }

    #[gpui::test]
    fn ctrl_v_with_an_image_asks_the_desk_and_text_still_pastes(cx: &mut TestAppContext) {
        let (input, cx) = composer(cx);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = seen.clone();
        cx.update(|_, app| {
            app.subscribe(&input, move |_, event: &InputEvent, _| {
                if let InputEvent::PasteImage(image) = event {
                    sink.borrow_mut().push(image.bytes.clone());
                }
            })
            .detach();
        });
        let png = b"\x89PNG\r\n\x1a\n".to_vec();
        cx.write_to_clipboard(ClipboardItem::new_image(&gpui::Image::from_bytes(
            gpui::ImageFormat::Png,
            png.clone(),
        )));
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(*seen.borrow(), [png]);
        assert_eq!(state(&input, cx).0, "", "no text goes in for an image");

        cx.write_to_clipboard(ClipboardItem::new_string("plain".into()));
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(state(&input, cx).0, "plain");
        assert_eq!(seen.borrow().len(), 1);
    }

    #[gpui::test]
    fn ctrl_shortcuts_select_copy_cut_paste_and_undo(cx: &mut TestAppContext) {
        let (input, cx) = composer(cx);
        cx.simulate_input("hello world");
        cx.simulate_keystrokes("ctrl-a");
        assert_eq!(state(&input, cx).1, "hello world");

        cx.simulate_keystrokes("ctrl-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some("hello world")
        );

        cx.simulate_keystrokes("end ctrl-shift-left ctrl-x");
        assert_eq!(state(&input, cx), ("hello ".into(), "".into()));
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some("world")
        );

        cx.simulate_keystrokes("home ctrl-v");
        assert_eq!(state(&input, cx).0, "worldhello ");

        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(state(&input, cx).0, "hello ");
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(state(&input, cx).0, "hello world");
        cx.simulate_keystrokes("ctrl-y");
        assert_eq!(state(&input, cx).0, "hello ");
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(state(&input, cx).0, "worldhello ");
    }

    #[gpui::test]
    fn typing_is_one_undo_step_and_replaces_the_selection(cx: &mut TestAppContext) {
        let (input, cx) = composer(cx);
        cx.simulate_input("привет мир");
        cx.simulate_keystrokes("ctrl-shift-left");
        assert_eq!(state(&input, cx).1, "мир");
        cx.simulate_input("всем");
        assert_eq!(state(&input, cx), ("привет всем".into(), "".into()));
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(state(&input, cx), ("привет мир".into(), "мир".into()));
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(state(&input, cx).0, "");
    }

    #[gpui::test]
    fn ctrl_word_moves_and_deletes(cx: &mut TestAppContext) {
        let (input, cx) = composer(cx);
        cx.simulate_input("alpha beta gamma");
        cx.simulate_keystrokes("ctrl-backspace");
        assert_eq!(state(&input, cx).0, "alpha beta ");
        cx.simulate_keystrokes("ctrl-left ctrl-left right ctrl-shift-right");
        assert_eq!(state(&input, cx).1, "lpha");
        cx.simulate_keystrokes("left");
        assert_eq!(input.read_with(cx, |i, _| i.caret), 1);
        cx.simulate_keystrokes("ctrl-delete");
        assert_eq!(state(&input, cx).0, "a beta ");
        cx.simulate_keystrokes("ctrl-right shift-end backspace");
        assert_eq!(state(&input, cx).0, "a beta");
    }

    #[gpui::test]
    fn enter_submits_when_shift_stuck_from_layout_chord_or_lowercase_typing(
        cx: &mut TestAppContext,
    ) {
        let (input, cx) = composer(cx);
        let submits = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let sink = submits.clone();
        cx.update(|_, app| {
            app.subscribe(&input, move |_, event: &InputEvent, _| {
                if matches!(event, InputEvent::Submit { .. }) {
                    sink.set(sink.get() + 1);
                }
            })
            .detach();
        });

        // Genuine Shift+Enter inserts a newline.
        cx.simulate_input("a");
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(state(&input, cx).0, "a\n");
        assert_eq!(submits.get(), 0);

        // Alt+Shift chord releasing Alt first while Shift stays latched: Enter must submit.
        cx.simulate_modifiers_change(gpui::Modifiers {
            alt: true,
            shift: true,
            ..gpui::Modifiers::none()
        });
        cx.simulate_modifiers_change(gpui::Modifiers {
            shift: true,
            ..gpui::Modifiers::none()
        });
        cx.simulate_event(KeyDownEvent {
            keystroke: gpui::Keystroke::parse("shift-enter").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        assert_eq!(submits.get(), 1, "stuck Shift after Alt+Shift must submit");
        assert_eq!(state(&input, cx).0, "a\n");

        // Releasing Shift clears the guard so a subsequent genuine Shift+Enter works again.
        cx.simulate_modifiers_change(gpui::Modifiers::none());
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(state(&input, cx).0, "a\n\n");
        assert_eq!(submits.get(), 1);

        // Typing lowercase text while Shift is reported down (and CapsLock off) implies stuck Shift.
        cx.simulate_modifiers_change(gpui::Modifiers {
            shift: true,
            ..gpui::Modifiers::none()
        });
        cx.simulate_event(KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    shift: true,
                    ..gpui::Modifiers::none()
                },
                key: "п".to_owned(),
                key_char: Some("п".to_owned()),
            },
            is_held: false,
            prefer_character_input: true,
        });
        cx.simulate_event(KeyDownEvent {
            keystroke: gpui::Keystroke::parse("shift-enter").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        assert_eq!(
            submits.get(),
            2,
            "stuck Shift detected via lowercase input must submit"
        );
        assert_eq!(state(&input, cx).0, "a\n\n");

        // Ctrl+Shift+Enter submits to parent rather than inserting a newline.
        cx.simulate_modifiers_change(gpui::Modifiers::none());
        cx.simulate_event(KeyDownEvent {
            keystroke: gpui::Keystroke::parse("ctrl-shift-enter").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        assert_eq!(
            submits.get(),
            3,
            "Ctrl+Shift+Enter must submit, not newline"
        );
    }
}

/// Parses a `text/uri-list` payload containing only local `file://` URIs (comments and blank
/// lines ignored). Returns `None` when empty or when any entry is not a local `file://` URI.
pub(crate) fn parse_file_uri_list(text: &str) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let path = decode_file_uri(line)?;
        paths.push(path);
    }
    (!paths.is_empty()).then_some(paths)
}

fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let raw_path = if let Some(after_host) = rest.strip_prefix("localhost/") {
        format!("/{after_host}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        // Reject remote hosts such as file://evil/share/doc.pdf.
        return None;
    };
    let decoded = percent_decode(&raw_path)?;
    if decoded.contains(['\r', '\n', '\0']) {
        return None;
    }
    // Windows drive URI: file:///C:/dir/doc.pdf -> C:/dir/doc.pdf
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (cfg!(windows) || bytes.get(3) == Some(&b'/'))
        && cfg!(windows)
    {
        return Some(PathBuf::from(&decoded[1..]));
    }
    Some(PathBuf::from(decoded))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_val(*bytes.get(i + 1)?)?;
            let lo = hex_val(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod uri_tests {
    use super::*;

    #[test]
    fn parses_local_file_uri_lists_and_rejects_non_local_text() {
        let list = "# comment\r\nfile:///home/u/my%20notes.md\r\nfile://localhost/tmp/spec.pdf\n";
        assert_eq!(
            parse_file_uri_list(list),
            Some(vec![
                PathBuf::from("/home/u/my notes.md"),
                PathBuf::from("/tmp/spec.pdf"),
            ])
        );
        assert_eq!(
            parse_file_uri_list("file:///tmp/%D0%BE%D1%82%D1%87%D1%91%D1%82.docx"),
            Some(vec![PathBuf::from("/tmp/отчёт.docx")])
        );
        assert_eq!(parse_file_uri_list("https://example.com/a.pdf"), None);
        assert_eq!(parse_file_uri_list("file://remote/share/a.pdf"), None);
        assert_eq!(parse_file_uri_list("plain text\nfile:///tmp/a.md"), None);
        assert_eq!(parse_file_uri_list("file:///tmp/bad%20%0Aname.md"), None);
        assert_eq!(parse_file_uri_list("# only comment\n   "), None);
    }

    #[gpui::test]
    fn ctrl_v_emits_paste_paths_for_external_paths_and_existing_file_uris(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let dir = std::env::temp_dir().join(format!("desk-paste-uri-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let doc = dir.join("spec.pdf");
        std::fs::write(&doc, b"%PDF-1.7\n").expect("write");

        let pasted: Rc<RefCell<Vec<Vec<PathBuf>>>> = Rc::default();
        let captured = pasted.clone();
        let (input, cx) = cx.add_window_view(|_, cx| TextInput::new("msg", true, cx));
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&input, move |_, event: &InputEvent, _| {
                if let InputEvent::PastePaths(paths) = event {
                    captured.borrow_mut().push(paths.clone());
                }
            })
        });
        cx.update(|window, cx| {
            window.focus(&input.read(cx).focus_handle(cx), cx);
        });

        // ExternalPaths clipboard entry (Windows Explorer / file manager copy).
        cx.write_to_clipboard(ClipboardItem::new_string("ignored".into()));
        let ext_item = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                [doc.clone()].into_iter().collect(),
            ))],
        };
        cx.write_to_clipboard(ext_item);
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(pasted.borrow().as_slice(), &[vec![doc.clone()]]);

        // file:// URI list (Linux Wayland/Nautilus copy).
        let uri = format!("file://{}", doc.display());
        cx.write_to_clipboard(ClipboardItem::new_string(uri));
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(pasted.borrow().len(), 2);
        assert_eq!(pasted.borrow()[1], vec![doc.clone()]);

        // Non-existent file:// URI falls back to plain text insertion.
        let missing = "file:///no/such/file-123456.pdf";
        cx.write_to_clipboard(ClipboardItem::new_string(missing.into()));
        cx.simulate_keystrokes("ctrl-v");
        assert_eq!(pasted.borrow().len(), 2);
        assert_eq!(input.read_with(cx, |i, _| i.text().to_owned()), missing);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
