//! Plain-text input used by the composer and the palette. Text arrives through the platform
//! input handler, so keyboard layouts and IME composition work; editing keys are handled here.

use std::ops::Range;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Bounds, ClipboardItem, Context, Element, ElementId, ElementInputHandler, Entity,
    EventEmitter, FocusHandle, Focusable, GlobalElementId, InspectorElementId, InteractiveElement,
    IntoElement, KeyDownEvent, LayoutId, MouseButton, ParentElement, Pixels, Point, Render,
    SharedString, Style, Styled, UTF16Selection, Window, div, px, relative,
};

use crate::theme::{W1, W4, ink};

pub enum InputEvent {
    Submit { to_parent: bool },
    Cancel,
    Up,
    Down,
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
        }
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
        let caret_on = focused;
        let (before, after) = self.text.split_at(self.caret.min(self.text.len()));
        let empty = self.text.is_empty() && self.marked.is_none();
        let marked = self.marked.clone().unwrap_or_default();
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
                    .w_full()
                    .text_color(ink(W1))
                    .when(empty, |d| {
                        d.child(
                            div()
                                .flex()
                                .child(caret(caret_on))
                                .child(div().text_color(ink(W4)).child(self.placeholder.clone())),
                        )
                    })
                    .when(!empty, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .child(before.to_owned())
                                .when(!marked.is_empty(), |d| {
                                    d.child(div().underline().child(marked.clone()))
                                })
                                .child(caret(caret_on))
                                .child(after.to_owned()),
                        )
                    }),
            )
    }
}

fn caret(on: bool) -> impl IntoElement {
    div()
        .w(px(1.5))
        .h(px(18.))
        .mx(px(0.5))
        .when(on, |d| d.bg(ink(W1)))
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

    #[test]
    fn utf16_offsets_round_trip_through_cyrillic_and_astral() {
        let s = "ж𝄞x";
        assert_eq!(byte_to_utf16(s, s.len()), 4);
        assert_eq!(utf16_to_byte(s, 1), 2);
        assert_eq!(utf16_to_byte(s, 3), 6);
        assert_eq!(utf16_to_byte(s, 9), s.len());
    }
}
