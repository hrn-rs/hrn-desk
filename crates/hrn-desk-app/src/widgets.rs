//! Form controls shared by Settings, the ask card and the New tab dialog: a segmented picker,
//! a switch and a stepped slider, all in the achromatic glass language.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    BoxShadow, ClickEvent, Context, Div, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    SharedString, Stateful, Window, div, point, px, relative,
};

use crate::desk::Desk;
use crate::theme::{W1, W2, W3, W4, W5, elevated, ink, on_accent, shadow, tone};

type Pick = Rc<dyn Fn(&mut Desk, usize, &mut Window, &mut Context<Desk>)>;

pub struct Segment {
    pub label: SharedString,
    pub active: bool,
    pub enabled: bool,
}

impl Segment {
    pub fn new(label: impl Into<SharedString>, active: bool) -> Self {
        Self {
            label: label.into(),
            active,
            enabled: true,
        }
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// One-of-n picker. `on_pick` gets the index of the clicked, enabled segment.
pub fn segmented(
    id: &str,
    segments: Vec<Segment>,
    on_pick: impl Fn(&mut Desk, usize, &mut Window, &mut Context<Desk>) + 'static,
    cx: &mut Context<Desk>,
) -> Div {
    let on_pick: Pick = Rc::new(on_pick);
    let options = segments.into_iter().enumerate().map(|(i, seg)| {
        let pick = on_pick.clone();
        div()
            .id(SharedString::from(format!("{id}-{i}")))
            .flex_1()
            .min_w(px(0.))
            .h(px(28.))
            .px(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .text_size(crate::theme::spx(12.5))
            .truncate()
            .text_color(ink(match (seg.active, seg.enabled) {
                (true, _) => W1,
                (false, true) => W3,
                (false, false) => W5,
            }))
            .when(seg.active, |d| d.bg(tone(0.1)))
            .when(!seg.active && seg.enabled, |d| {
                d.cursor_pointer()
                    .hover(|d| d.bg(tone(0.05)).text_color(ink(W2)))
            })
            .when(seg.enabled, |d| {
                d.on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
                    pick(desk, i, window, cx);
                    cx.notify();
                }))
            })
            .child(seg.label)
    });
    div()
        .flex()
        .gap(px(2.))
        .p(px(3.))
        // 3 px around 6 px segments.
        .rounded(px(9.))
        .border_1()
        .border_color(tone(0.08))
        .children(options)
}

/// On/off switch with its label on the left; the whole row toggles.
pub fn switch(
    id: &'static str,
    label: impl Into<SharedString>,
    on: bool,
    on_flip: impl Fn(&mut Desk, &mut Window, &mut Context<Desk>) + 'static,
    cx: &mut Context<Desk>,
) -> Stateful<Div> {
    let knob = div()
        .size(px(14.))
        .rounded_full()
        .bg(if on { on_accent() } else { tone(0.62) });
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(12.))
        .min_h(px(32.))
        .cursor_pointer()
        .on_click(cx.listener(move |desk, _: &ClickEvent, window, cx| {
            on_flip(desk, window, cx);
            cx.notify();
        }))
        .child(
            div()
                .flex_1()
                .text_size(crate::theme::spx(13.))
                .text_color(ink(W2))
                .child(label.into()),
        )
        .child(
            div()
                .w(px(32.))
                .h(px(18.))
                .p(px(2.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .when(on, |d| d.justify_end().bg(ink(W1)))
                .when(!on, |d| d.bg(tone(0.1)))
                .rounded_full()
                .child(knob),
        )
}

pub const SLIDER_STEPS: usize = 20;

/// Stepped slider over `0..=1`. `on_set` runs on press and while dragging; `on_release` once
/// the button comes up over the track.
pub fn slider(
    id: &'static str,
    fraction: f32,
    on_set: impl Fn(&mut Desk, f32, &mut Context<Desk>) + 'static,
    on_release: impl Fn(&mut Desk, &mut Context<Desk>) + 'static,
    cx: &mut Context<Desk>,
) -> Stateful<Div> {
    let fraction = fraction.clamp(0., 1.);
    let on_set = Rc::new(on_set);
    let on_release = Rc::new(on_release);
    let cells = (0..=SLIDER_STEPS).map(|i| {
        let at = i as f32 / SLIDER_STEPS as f32;
        let (down, moved, up) = (on_set.clone(), on_set.clone(), on_release.clone());
        div()
            .flex_1()
            .h_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |desk, _: &MouseDownEvent, _, cx| {
                    down(desk, at, cx);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |desk, e: &MouseMoveEvent, _, cx| {
                if e.pressed_button == Some(MouseButton::Left) {
                    moved(desk, at, cx);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |desk, _: &MouseUpEvent, _, cx| up(desk, cx)),
            )
    });
    div()
        .id(id)
        .relative()
        .w_full()
        .h(px(22.))
        .cursor_pointer()
        .child(
            div()
                .absolute()
                .left(px(7.))
                .right(px(7.))
                .top(px(9.))
                .h(px(4.))
                .rounded_full()
                .bg(tone(0.1))
                .child(
                    div()
                        .h_full()
                        .rounded_full()
                        .w(relative(fraction))
                        .bg(ink(W4)),
                ),
        )
        .child(
            div()
                .absolute()
                .left(px(7.))
                .right(px(7.))
                .top(px(4.))
                .h(px(14.))
                .child(
                    div()
                        .absolute()
                        .left(relative(fraction))
                        .ml(px(-7.))
                        .size(px(14.))
                        .rounded_full()
                        .bg(ink(W1))
                        .shadow(vec![BoxShadow {
                            color: shadow(),
                            offset: point(px(0.), px(1.)),
                            blur_radius: px(4.),
                            spread_radius: px(0.),
                            inset: false,
                        }]),
                ),
        )
        .child(div().absolute().inset_0().flex().children(cells))
}

/// Text field frame, brighter while focused.
pub fn field_box(focused: bool) -> Div {
    div()
        .px(px(10.))
        .py(px(5.))
        .rounded(px(8.))
        .border_1()
        .border_color(tone(if focused { 0.24 } else { 0.08 }))
        .bg(tone(0.03))
        .text_size(crate::theme::spx(13.))
}

/// Hover text for a stateful element: `.tooltip(tip("..."))`.
pub fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut gpui::App) -> gpui::AnyView {
    let text = text.into();
    move |_, cx| cx.new(|_| Tip(text.clone())).into()
}

struct Tip(SharedString);

impl gpui::Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.))
            .py(px(4.))
            .rounded(px(6.))
            .border_1()
            .border_color(tone(0.1))
            .bg(elevated())
            .font_family(crate::theme::sans())
            .text_size(crate::theme::spx(12.))
            .text_color(ink(W2))
            .child(self.0.clone())
    }
}
