//! Plain-text input used by the composer and the palette. Text arrives through the platform
//! input handler, so keyboard layouts and IME composition work; editing keys are handled here.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClipboardItem, Context, Element, ElementId, ElementInputHandler, Entity,
    EventEmitter, FocusHandle, Focusable, GlobalElementId, InspectorElementId, InteractiveElement,
    IntoElement, KeyDownEvent, LayoutId, MouseButton, ParentElement, Pixels, Point, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Style, Styled, StyledText, TextRun,
    UTF16Selection, UnderlineStyle, Window, canvas, div, fill, point, px, relative, size,
};

use crate::theme::{W1, W4, ink};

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
    },
    Cancel,
    Up,
    Down,
    /// Tab or Shift+Tab: move to the next or previous form field.
    Tab {
        back: bool,
    },
    Changed,
}

pub struct TextInput {
    focus: FocusHandle,
    text: String,
    /// Byte offset of the caret.
    caret: usize,
    marked: Option<String>,
    placeholder: SharedString,
    multiline: bool,
    bounds: Option<Bounds<Pixels>>,
    scroll: ScrollHandle,
    /// Height of the wrapped content as last laid out.
    content_height: Rc<Cell<f32>>,
}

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

impl TextInput {
    pub fn new(placeholder: &str, multiline: bool, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            text: String::new(),
            caret: 0,
            marked: None,
            placeholder: placeholder.to_owned().into(),
            multiline,
            bounds: None,
            scroll: ScrollHandle::new(),
            content_height: Rc::new(Cell::new(LINE_H)),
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

    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        text.clone_into(&mut self.text);
        self.caret = self.text.len();
        self.marked = None;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>) {
        self.placeholder = placeholder.into();
    }

    fn insert(&mut self, s: &str, cx: &mut Context<Self>) {
        self.text.insert_str(self.caret, s);
        self.caret += s.len();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn prev_boundary(&self) -> usize {
        self.text[..self.caret]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.caret..]
            .chars()
            .next()
            .map_or(self.caret, |c| self.caret + c.len_utf8())
    }

    fn word_start(&self) -> usize {
        let head = self.text[..self.caret].trim_end();
        head.rfind(char::is_whitespace).map_or(0, |i| i + 1)
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        let ks = &event.keystroke;
        let m = ks.modifiers;
        let mut handled = true;
        match ks.key.as_str() {
            "enter" if m.shift && self.multiline => self.insert("\n", cx),
            "enter" => cx.emit(InputEvent::Submit {
                to_parent: m.control,
            }),
            "escape" => cx.emit(InputEvent::Cancel),
            "tab" => cx.emit(InputEvent::Tab { back: m.shift }),
            "up" => cx.emit(InputEvent::Up),
            "down" => cx.emit(InputEvent::Down),
            "backspace" => {
                let start = if m.control {
                    self.word_start()
                } else {
                    self.prev_boundary()
                };
                if start < self.caret {
                    self.text.replace_range(start..self.caret, "");
                    self.caret = start;
                    cx.emit(InputEvent::Changed);
                }
            }
            "delete" => {
                let end = self.next_boundary();
                if end > self.caret {
                    self.text.replace_range(self.caret..end, "");
                    cx.emit(InputEvent::Changed);
                }
            }
            "left" => self.caret = self.prev_boundary(),
            "right" => self.caret = self.next_boundary(),
            "home" => self.caret = 0,
            "end" => self.caret = self.text.len(),
            "v" if m.control => {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    let text = if self.multiline {
                        text.replace("\r\n", "\n")
                    } else {
                        text.replace(['\r', '\n'], " ")
                    };
                    self.insert(&text, cx);
                }
            }
            "c" if m.control && !self.text.is_empty() => {
                cx.write_to_clipboard(ClipboardItem::new_string(self.text.clone()));
            }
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
        } else {
            let (before, after) = self.text.split_at(caret_at);
            let mut runs = vec![text_style.to_run(before.len())];
            if !marked.is_empty() {
                runs.push(TextRun {
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: None,
                        wavy: false,
                    }),
                    ..text_style.to_run(marked.len())
                });
            }
            runs.push(text_style.to_run(after.len()));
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
        let max_h = LINE_H * self.max_lines() as f32;

        div()
            .id("text-input")
            .key_context(if self.multiline {
                "Composer"
            } else {
                "PaletteInput"
            })
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, _| window.focus(&this.focus)),
            )
            .cursor(gpui::CursorStyle::IBeam)
            .w_full()
            .relative()
            .child(InputHandlerHost { view: cx.entity() })
            .child(
                div()
                    .id("text-input-scroll")
                    .w_full()
                    .max_h(px(max_h))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .line_height(px(LINE_H))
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
                                                reveal(current, viewport, top, top + LINE_H);
                                            if (wanted - current).abs() >= 0.5 {
                                                scroll.set_offset(point(px(0.), px(-wanted)));
                                                window.request_animation_frame();
                                            }
                                        }
                                        at + point(px(0.), px((LINE_H - CARET_H) / 2.))
                                    },
                                    move |_, at, window, _| {
                                        if focused {
                                            window.paint_quad(fill(
                                                Bounds::new(at, size(px(1.5), px(CARET_H))),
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
    }
}

/// Zero-size element that registers the platform input handler while focused.
struct InputHandlerHost {
    view: Entity<TextInput>,
}

impl IntoElement for InputHandlerHost {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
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
        let at = byte_to_utf16(&self.text, self.caret);
        Some(UTF16Selection {
            range: at..at,
            reversed: false,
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
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        let text: String = text
            .chars()
            .filter(|c| !c.is_control() || (*c == '\n' && self.multiline))
            .collect();
        if !text.is_empty() {
            self.insert(&text, cx);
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
    use gpui::{AppContext as _, TestAppContext, VisualTestContext};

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
            div().w(px(240.)).text_size(px(14.)).child(self.0.clone())
        }
    }

    fn composer(cx: &mut TestAppContext) -> (Entity<TextInput>, &mut VisualTestContext) {
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| TextInput::new("Message", true, cx))));
        let input = cx.read(|cx| host.read(cx).0.clone());
        cx.update(|window, cx| window.focus(&input.focus_handle(cx)));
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
}
