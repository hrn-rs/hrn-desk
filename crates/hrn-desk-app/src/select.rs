//! Text selection in the Transcript: carets keyed by document position, the plain text a
//! selection covers, and hit-testing against the text laid out in the last frame.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClipboardItem, Context, Div, ElementId, HighlightStyle, Hsla, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, Stateful,
    StyledText, TextLayout, TextRun, Window, canvas, div, point, px,
};

use crate::desk::Desk;
use crate::theme::{W1, W2, W4, ink, tone};

/// Where a piece of selectable text sits in the Transcript; the derived order is reading order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SegKey {
    pub turn: usize,
    /// 0 is the prompt, `n + 1` is step `n`.
    pub step: usize,
    pub item: usize,
    pub block: usize,
    pub sub: usize,
}

impl SegKey {
    pub const fn prompt(turn: usize) -> Self {
        Self {
            turn,
            step: 0,
            item: 0,
            block: 0,
            sub: 0,
        }
    }

    pub const fn item(turn: usize, step: usize, item: usize) -> Self {
        Self {
            turn,
            step: step + 1,
            item,
            block: 0,
            sub: 0,
        }
    }

    pub const fn at(self, block: usize, sub: usize) -> Self {
        Self { block, sub, ..self }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Caret {
    pub seg: SegKey,
    pub offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Caret,
    pub head: Caret,
}

impl Selection {
    pub fn new(anchor: Caret, head: Caret) -> Self {
        Self { anchor, head }
    }

    pub fn ordered(&self) -> (Caret, Caret) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// The selected bytes of segment `seg`, whose text is `text`.
    pub fn range_in(&self, seg: SegKey, text: &str) -> Option<Range<usize>> {
        if self.is_empty() {
            return None;
        }
        let (start, end) = self.ordered();
        if seg < start.seg || seg > end.seg {
            return None;
        }
        let from = if seg == start.seg {
            floor_boundary(text, start.offset)
        } else {
            0
        };
        let to = if seg == end.seg {
            floor_boundary(text, end.offset)
        } else {
            text.len()
        };
        (from < to).then_some(from..to)
    }
}

pub fn floor_boundary(text: &str, ix: usize) -> usize {
    let mut ix = ix.min(text.len());
    while !text.is_char_boundary(ix) {
        ix -= 1;
    }
    ix
}

/// One selectable text as the copy sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub key: SegKey,
    pub text: String,
    /// Goes between this segment and the one copied before it.
    pub sep: &'static str,
    /// Written before the text when the copy runs into the segment from an earlier one: a
    /// list bullet the layout draws on its own.
    pub prefix: String,
    /// Replaces the text when all of it is selected: the whole of a code block whose layout
    /// shows only its head.
    pub whole: Option<String>,
}

impl Segment {
    pub fn new(key: SegKey, text: impl Into<String>, sep: &'static str) -> Self {
        Self {
            key,
            text: text.into(),
            sep,
            ..Self::default()
        }
    }
}

/// The plain text a selection covers; `segments` in reading order.
pub fn extract(segments: &[Segment], sel: &Selection) -> String {
    let mut out = String::new();
    let mut first = true;
    let (start, end) = sel.ordered();
    for seg in segments {
        let Some(range) = sel.range_in(seg.key, &seg.text) else {
            // an empty table cell still keeps its column
            if !first && seg.text.is_empty() && seg.key > start.seg && seg.key < end.seg {
                out.push_str(seg.sep);
            }
            continue;
        };
        if !first {
            out.push_str(seg.sep);
            if range.start == 0 {
                out.push_str(&seg.prefix);
            }
        }
        match &seg.whole {
            Some(whole) if range == (0..seg.text.len()) => out.push_str(whole),
            _ => out.push_str(&seg.text[range]),
        }
        first = false;
    }
    out
}

fn char_class(c: char) -> u8 {
    if c.is_alphanumeric() || c == '_' {
        2
    } else if c.is_whitespace() {
        0
    } else {
        1
    }
}

/// The word, run of spaces or run of punctuation at `offset`.
pub fn word_at(text: &str, offset: usize) -> Range<usize> {
    let offset = floor_boundary(text, offset);
    let Some(probe) = text[offset..]
        .chars()
        .next()
        .filter(|c| *c != '\n')
        .or_else(|| text[..offset].chars().next_back())
    else {
        return offset..offset;
    };
    let class = char_class(probe);
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, c)| char_class(*c) == class && *c != '\n')
        .last()
        .map_or(offset, |(i, _)| i);
    let end = offset
        + text[offset..]
            .chars()
            .take_while(|c| char_class(*c) == class && *c != '\n')
            .map(char::len_utf8)
            .sum::<usize>();
    start..end
}

pub fn line_at(text: &str, offset: usize) -> Range<usize> {
    let offset = floor_boundary(text, offset);
    let start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let end = text[offset..].find('\n').map_or(text.len(), |i| offset + i);
    start..end
}

/// `runs` with the bytes in `range` painted over by `bg`, split where the range cuts a run.
pub fn highlight_runs(runs: Vec<TextRun>, range: Range<usize>, bg: Hsla) -> Vec<TextRun> {
    let mut out = Vec::with_capacity(runs.len() + 2);
    let mut at = 0;
    for run in runs {
        let (start, end) = (at, at + run.len);
        at = end;
        let cuts = [
            start,
            range.start.clamp(start, end),
            range.end.clamp(start, end),
            end,
        ];
        for w in cuts.windows(2) {
            if w[1] > w[0] {
                let mut piece = run.clone();
                piece.len = w[1] - w[0];
                if w[0] >= range.start && w[1] <= range.end {
                    piece.background_color = Some(bg);
                }
                out.push(piece);
            }
        }
    }
    out
}

pub fn selection_bg() -> Hsla {
    tone(0.22)
}

/// Text laid out in the last frame, in paint order.
pub struct Hit {
    pub key: SegKey,
    pub layout: TextLayout,
    /// Triple-click takes a line here instead of the whole text: code.
    pub lines: bool,
}

#[derive(Default)]
pub struct State {
    pub selection: Option<Selection>,
    pub hits: Vec<Hit>,
    /// The pointer while the button is down after a press on text.
    pub drag: Option<Point<Pixels>>,
    pub autoscroll: bool,
    /// The feed's bounds, and the line below which the composer covers it.
    pub view: Bounds<Pixels>,
    pub floor: Pixels,
}

impl State {
    fn live(&self) -> Option<Selection> {
        self.selection.filter(|s| !s.is_empty())
    }
}

pub type Shared = Rc<RefCell<State>>;

/// Handle the feed's rows use to paint and register selectable text.
#[derive(Clone)]
pub struct Scope(pub Shared);

impl Scope {
    pub fn has_selection(&self) -> bool {
        self.0.borrow().live().is_some()
    }

    pub fn range(&self, key: SegKey, text: &str) -> Option<Range<usize>> {
        self.0.borrow().live()?.range_in(key, text)
    }

    /// `child` is the element showing the text of `layout`; the wrapper records the layout
    /// after prepaint, when its bounds are known.
    pub fn wrap(
        &self,
        key: SegKey,
        layout: TextLayout,
        lines: bool,
        child: impl IntoElement,
    ) -> Div {
        let state = self.0.clone();
        div()
            .on_children_prepainted(move |_, _, _| {
                state.borrow_mut().hits.push(Hit {
                    key,
                    layout: layout.clone(),
                    lines,
                });
            })
            .child(child)
    }

    /// Plain text in the inherited style.
    pub fn text(&self, key: SegKey, text: String) -> Div {
        let range = self.range(key, &text);
        let mut styled = StyledText::new(text);
        if let Some(range) = range {
            styled = styled.with_highlights([(
                range,
                HighlightStyle {
                    background_color: Some(selection_bg()),
                    ..HighlightStyle::default()
                },
            )]);
        }
        let layout = styled.layout().clone();
        self.wrap(key, layout, false, styled)
    }
}

fn index_in(layout: &TextLayout, pos: Point<Pixels>) -> usize {
    let b = layout.bounds();
    let p = point(
        pos.x.clamp(b.left(), b.right()),
        pos.y.clamp(b.top(), (b.bottom() - px(1.)).max(b.top())),
    );
    layout
        .index_for_position(p)
        .unwrap_or_else(|closest| closest)
        .min(layout.len())
}

fn caret_under(hits: &[Hit], pos: Point<Pixels>) -> Option<&Hit> {
    hits.iter().find(|h| h.layout.bounds().contains(&pos))
}

/// The caret a drag at `pos` reaches: inside the text on that row, else the end of the text
/// above it, else the start of the first text below.
fn caret_near(hits: &[Hit], pos: Point<Pixels>) -> Option<Caret> {
    let gap = |b: Bounds<Pixels>| {
        if pos.x < b.left() {
            b.left() - pos.x
        } else if pos.x > b.right() {
            pos.x - b.right()
        } else {
            px(0.)
        }
    };
    let row = hits
        .iter()
        .filter(|h| {
            let b = h.layout.bounds();
            pos.y >= b.top() && pos.y < b.bottom()
        })
        .min_by(|a, b| {
            gap(a.layout.bounds())
                .partial_cmp(&gap(b.layout.bounds()))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    if let Some(h) = row {
        return Some(Caret {
            seg: h.key,
            offset: index_in(&h.layout, pos),
        });
    }
    let above = hits
        .iter()
        .filter(|h| h.layout.bounds().bottom() <= pos.y)
        .max_by(|a, b| {
            (a.layout.bounds().bottom(), a.key)
                .partial_cmp(&(b.layout.bounds().bottom(), b.key))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    if let Some(h) = above {
        return Some(Caret {
            seg: h.key,
            offset: h.layout.len(),
        });
    }
    hits.iter()
        .min_by(|a, b| {
            (a.layout.bounds().top(), a.key)
                .partial_cmp(&(b.layout.bounds().top(), b.key))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|h| Caret {
            seg: h.key,
            offset: 0,
        })
}

const EDGE: f32 = 36.;
const AUTOSCROLL_EVERY: Duration = Duration::from_millis(16);

impl Desk {
    pub(crate) fn sel_scope(&self) -> Scope {
        Scope(self.sel.clone())
    }

    pub(crate) fn clear_selection(&mut self) -> bool {
        let mut st = self.sel.borrow_mut();
        st.drag = None;
        st.selection.take().is_some_and(|s| !s.is_empty())
    }

    pub(crate) fn selected_text(&self) -> Option<String> {
        let sel = self.sel.borrow().live()?;
        let (start, end) = sel.ordered();
        let mut segments = Vec::new();
        for ti in start.seg.turn..=end.seg.turn {
            segments.extend(self.turn_segments(ti));
        }
        Some(extract(&segments, &sel)).filter(|t| !t.is_empty())
    }

    pub(crate) fn copyable_daemon_error(&self) -> Option<String> {
        if let crate::desk::DaemonStart::Failed(err) = &self.daemon_start {
            return Some(err.to_string());
        }
        match &self.store.connection {
            hrn_desk_core::Connection::Offline(err)
            | hrn_desk_core::Connection::Reconnecting(err)
                if self.selected_tab().is_none()
                    || matches!(self.daemon_start, crate::desk::DaemonStart::Failed(_)) =>
            {
                Some(err.clone())
            }
            _ => None,
        }
    }

    pub(crate) fn copy_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        } else if let Some(err) = self.copyable_daemon_error() {
            cx.write_to_clipboard(ClipboardItem::new_string(err));
            self.show_toast("Copied error".into(), cx);
        }
    }

    pub(crate) fn sel_mouse_down(
        &mut self,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut st = self.sel.borrow_mut();
        if e.position.y >= st.floor {
            return;
        }
        let Some(hit) = caret_under(&st.hits, e.position) else {
            st.drag = None;
            if st.selection.take().is_some_and(|s| !s.is_empty()) {
                cx.notify();
            }
            return;
        };
        let caret = Caret {
            seg: hit.key,
            offset: index_in(&hit.layout, e.position),
        };
        let selection = match e.click_count {
            1 if e.modifiers.shift => match st.selection {
                Some(s) => Selection::new(s.anchor, caret),
                None => Selection::new(caret, caret),
            },
            1 => Selection::new(caret, caret),
            n => {
                let text = hit.layout.text();
                let range = if n == 2 {
                    word_at(&text, caret.offset)
                } else if hit.lines {
                    line_at(&text, caret.offset)
                } else {
                    0..text.len()
                };
                let at = |offset| Caret {
                    seg: hit.key,
                    offset,
                };
                Selection::new(at(range.start), at(range.end))
            }
        };
        st.selection = Some(selection);
        st.drag = Some(e.position);
        let selected = !selection.is_empty();
        drop(st);
        if selected {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    fn sel_drag_to(&mut self, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let (changed, selected, start_scroll) = {
            let mut guard = self.sel.borrow_mut();
            let st = &mut *guard;
            if st.drag.is_none() {
                return;
            }
            st.drag = Some(pos);
            let (Some(head), Some(sel)) = (caret_near(&st.hits, pos), st.selection.as_mut()) else {
                return;
            };
            let changed = sel.head != head;
            sel.head = head;
            let edge = pos.y < st.view.top() + px(EDGE) || pos.y > st.floor - px(EDGE);
            let start_scroll = edge && !st.autoscroll;
            st.autoscroll |= edge;
            (changed, !sel.is_empty(), start_scroll)
        };
        if changed {
            if selected && !self.focus.is_focused(window) {
                window.focus(&self.focus, cx);
            }
            cx.notify();
        }
        if start_scroll {
            self.autoscroll(cx);
        }
    }

    /// Scrolls while a drag holds the pointer near the top or bottom of the feed.
    fn autoscroll(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(AUTOSCROLL_EVERY).await;
                let keep = this
                    .update(cx, |desk, cx| desk.autoscroll_step(cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn autoscroll_step(&mut self, cx: &mut Context<Self>) -> bool {
        let mut st = self.sel.borrow_mut();
        let Some(pos) = st.drag else {
            st.autoscroll = false;
            return false;
        };
        let top = st.view.top() + px(EDGE);
        let bottom = st.floor - px(EDGE);
        let delta = if pos.y < top {
            -(top - pos.y).min(px(EDGE))
        } else if pos.y > bottom {
            (pos.y - bottom).min(px(EDGE))
        } else {
            st.autoscroll = false;
            return false;
        };
        let delta = delta * 0.5;
        if let Some(head) = caret_near(&st.hits, pos)
            && let Some(sel) = st.selection.as_mut()
        {
            sel.head = head;
        }
        drop(st);
        self.list.scroll_by(delta);
        cx.notify();
        true
    }

    fn sel_mouse_up(&mut self) {
        self.sel.borrow_mut().drag = None;
    }

    /// Invisible layer over the feed: records its bounds and, while a drag is on, follows
    /// the pointer anywhere in the window.
    pub(crate) fn selection_layer(
        &self,
        bottom_inset: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = self.sel.clone();
        let dragging = state.borrow().drag.is_some();
        let this = cx.entity().downgrade();
        canvas(
            move |bounds, _, _| {
                let mut st = state.borrow_mut();
                st.view = bounds;
                st.floor = bounds.bottom() - px(bottom_inset);
            },
            move |_, _, window, _| {
                if !dragging {
                    return;
                }
                let on_move = this.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if !phase.bubble() {
                        return;
                    }
                    let _ = on_move.update(cx, |desk, cx| {
                        if e.pressed_button == Some(MouseButton::Left) {
                            desk.sel_drag_to(e.position, window, cx);
                        } else {
                            desk.sel_mouse_up();
                        }
                    });
                });
                let on_up = this.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase.bubble() && e.button == MouseButton::Left {
                        let _ = on_up.update(cx, |desk, _| desk.sel_mouse_up());
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }
}

thread_local! {
    static COPIED: RefCell<Option<(SharedString, Instant)>> = const { RefCell::new(None) };
}

const COPIED_FOR: Duration = Duration::from_millis(1400);

fn just_copied(id: &SharedString) -> bool {
    COPIED.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|(k, at)| k == id && at.elapsed() < COPIED_FOR)
    })
}

/// "Copy" that turns into "Copied" for a moment after a click.
pub fn copy_button(id: impl Into<SharedString>, text: impl Into<SharedString>) -> Stateful<Div> {
    let text: SharedString = text.into();
    copy_button_lazy(id, move |_, _| Some(text.to_string()))
}

/// "Copy" button that resolves the clipboard payload lazily on click, avoiding cloning large
/// messages or tool outputs during hot 180Hz feed renders.
pub fn copy_button_lazy(
    id: impl Into<SharedString>,
    resolve: impl Fn(&mut Window, &mut App) -> Option<String> + 'static,
) -> Stateful<Div> {
    let id: SharedString = id.into();
    let copied = just_copied(&id);
    let key = id.clone();
    div()
        .id(ElementId::Name(id))
        .flex()
        .items_center()
        .gap(px(6.))
        .px(px(8.))
        .h(px(22.))
        .rounded(px(6.))
        .cursor_pointer()
        .text_color(ink(if copied { W2 } else { W4 }))
        .hover(|d| d.bg(tone(0.07)).text_color(ink(W1)))
        .on_click(move |_, window, cx: &mut App| {
            let Some(text) = resolve(window, cx) else {
                return;
            };
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            COPIED.with(|c| *c.borrow_mut() = Some((key.clone(), Instant::now())));
            window.refresh();
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(COPIED_FOR).await;
                    let _ = cx.update(|window, _| window.refresh());
                })
                .detach();
        })
        .child(crate::icons::glyph(
            if copied { "\u{E73E}" } else { "\u{E8C8}" },
            11.,
        ))
        .child(
            div()
                .text_size(crate::theme::spx(11.))
                .child(if copied { "Copied" } else { "Copy" }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::font;

    fn at(seg: SegKey, offset: usize) -> Caret {
        Caret { seg, offset }
    }

    #[test]
    fn keys_sort_in_reading_order() {
        let prompt = SegKey::prompt(3);
        let first = SegKey::item(3, 0, 0);
        assert!(SegKey::item(2, 9, 9).at(9, 9) < prompt);
        assert!(prompt < first);
        assert!(first < first.at(0, 1));
        assert!(first.at(0, 1) < first.at(1, 0));
        assert!(first.at(5, 5) < SegKey::item(3, 0, 1));
        assert!(SegKey::item(3, 1, 0) < SegKey::prompt(4));
    }

    #[test]
    fn range_in_clips_to_each_segment() {
        let a = SegKey::item(0, 0, 0);
        let b = a.at(1, 0);
        let c = a.at(2, 0);
        let sel = Selection::new(at(c, 2), at(a, 3));
        assert_eq!(sel.range_in(a, "hello"), Some(3..5));
        assert_eq!(sel.range_in(b, "mid"), Some(0..3));
        assert_eq!(sel.range_in(c, "tail"), Some(0..2));
        assert_eq!(sel.range_in(a.at(3, 0), "after"), None);
        assert_eq!(sel.range_in(SegKey::prompt(0), "before"), None);
        // offsets past a shrunk text and inside a char clamp
        assert_eq!(sel.range_in(a, "he"), None);
        assert_eq!(
            Selection::new(at(a, 1), at(a, 3)).range_in(a, "\u{00E9}\u{00E9}"),
            Some(0..2)
        );
        assert_eq!(Selection::new(at(a, 1), at(a, 1)).range_in(a, "abc"), None);
    }

    #[test]
    fn extract_joins_blocks_lists_cells_and_code() {
        let k = SegKey::item(0, 0, 0);
        let segments = vec![
            Segment::new(SegKey::prompt(0), "Fix it", "\n\n"),
            Segment::new(k.at(0, 0), "Plan", "\n\n"),
            Segment {
                prefix: "- ".into(),
                ..Segment::new(k.at(1, 0), "first", "\n\n")
            },
            Segment {
                prefix: "  1. ".into(),
                ..Segment::new(k.at(2, 0), "second", "\n")
            },
            Segment::new(k.at(3, 0), "a", "\n\n"),
            Segment::new(k.at(3, 1), "", "\t"),
            Segment::new(k.at(3, 2), "b", "\t"),
            Segment {
                whole: Some("l1\nl2\nl3".into()),
                ..Segment::new(k.at(4, 0), "l1\nl2", "\n\n")
            },
            Segment::new(k.at(5, 0), "after", "\n\n"),
        ];
        let all = Selection::new(at(SegKey::prompt(0), 0), at(k.at(5, 0), 5));
        assert_eq!(
            extract(&segments, &all),
            "Fix it\n\nPlan\n\n- first\n  1. second\n\na\t\tb\n\nl1\nl2\nl3\n\nafter"
        );
        // starting inside a list item drops its bullet; part of a code block stays partial
        let part = Selection::new(at(k.at(1, 0), 2), at(k.at(4, 0), 4));
        assert_eq!(
            extract(&segments, &part),
            "rst\n  1. second\n\na\t\tb\n\nl1\nl"
        );
        // backwards drags read the same
        let back = Selection::new(at(k.at(0, 0), 4), at(SegKey::prompt(0), 4));
        assert_eq!(extract(&segments, &back), "it\n\nPlan");
        assert_eq!(extract(&segments, &Selection::new(at(k, 1), at(k, 1))), "");
    }

    #[test]
    fn words_and_lines_around_a_caret() {
        let t = "let foo_bar = x.y();\nnext line";
        assert_eq!(&t[word_at(t, 5)], "foo_bar");
        assert_eq!(&t[word_at(t, 4)], "foo_bar");
        assert_eq!(&t[word_at(t, 11)], " ");
        assert_eq!(&t[word_at(t, 17)], "();");
        assert_eq!(&t[word_at(t, 20)], "();");
        assert_eq!(&t[word_at(t, t.len())], "line");
        assert_eq!(&t[line_at(t, 3)], "let foo_bar = x.y();");
        assert_eq!(&t[line_at(t, 22)], "next line");
        let ru = "\u{041F}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442} \u{043C}\u{0438}\u{0440}";
        assert_eq!(
            &ru[word_at(ru, 3)],
            "\u{041F}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442}"
        );
        assert_eq!(word_at("", 0), 0..0);
    }

    #[test]
    fn highlight_splits_runs_at_the_selection() {
        let run = |len: usize| TextRun {
            len,
            font: font("x"),
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let bg = gpui::white();
        let out = highlight_runs(vec![run(4), run(6)], 2..7, bg);
        let shape: Vec<(usize, bool)> = out
            .iter()
            .map(|r| (r.len, r.background_color == Some(bg)))
            .collect();
        assert_eq!(shape, vec![(2, false), (2, true), (3, true), (3, false)]);
        let whole = highlight_runs(vec![run(3)], 0..3, bg);
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].background_color, Some(bg));
    }
}
