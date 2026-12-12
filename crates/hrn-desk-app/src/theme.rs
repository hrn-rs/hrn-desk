//! Obsidian Glass tokens. Text and controls are achromatic: hierarchy comes from brightness
//! alone. The only hue in the surfaces is the cold Obsidian base and its ambient glow.

use gpui::{
    BoxShadow, Div, Hsla, ParentElement, Styled, div, hsla, linear_color_stop, linear_gradient,
    point, px,
};

pub const W1: f32 = 0.96;
pub const W2: f32 = 0.78;
pub const W3: f32 = 0.58;
pub const W4: f32 = 0.42;
pub const W5: f32 = 0.30;

pub const SANS: &str = "Segoe UI Variable Text";
pub const MONO: &str = "Cascadia Mono";
pub const ICONS: &str = "Segoe Fluent Icons";

pub const TITLEBAR_HEIGHT: f32 = 40.;
pub const RAIL_WIDTH: f32 = 300.;
pub const GLASS_BLUR: f32 = 28.;
pub const STAGE_MAX_WIDTH: f32 = 920.;

pub fn ink(level: f32) -> Hsla {
    hsla(0., 0., level, 1.)
}

pub fn white(alpha: f32) -> Hsla {
    hsla(0., 0., 1., alpha)
}

/// #0B0C10.
fn obsidian(alpha: f32) -> Hsla {
    hsla(228. / 360., 0.19, 0.053, alpha)
}

fn slate(lightness: f32, alpha: f32) -> Hsla {
    hsla(228. / 360., 0.16, lightness, alpha)
}

/// Window base. Over a blurring backdrop it is a frosted tint of alpha `tint`; when the system
/// does not blur (remote desktop) it is opaque, so nothing behind the window is ever readable.
pub fn base(backdrop_blurs: bool, tint: f32) -> Hsla {
    obsidian(if backdrop_blurs { tint } else { 1. })
}

/// Ambient light behind everything: a deep indigo glow top left and a slate one bottom right,
/// both fading into charcoal, scaled by `density`. Paint it as the first child of a relative
/// container.
pub fn ambient(density: f32) -> Div {
    let k = density.max(0.);
    let glow = |color: Hsla, blur: f32| {
        div()
            .absolute()
            .size(px(520.))
            .rounded_full()
            .shadow(vec![BoxShadow {
                color,
                offset: point(px(0.), px(0.)),
                blur_radius: px(blur),
                spread_radius: px(40.),
            }])
    };
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .overflow_hidden()
        .bg(linear_gradient(
            160.,
            linear_color_stop(hsla(234. / 360., 0.36, 0.13, (0.55 * k).min(1.)), 0.),
            linear_color_stop(obsidian(0.), 0.62),
        ))
        .child(
            glow(hsla(236. / 360., 0.5, 0.3, (0.22 * k).min(1.)), 280.)
                .top(px(-260.))
                .left(px(-140.)),
        )
        .child(
            glow(slate(0.22, (0.16 * k).min(1.)), 320.)
                .bottom(px(-300.))
                .right(px(-120.)),
        )
}

/// Dims the whole window under a modal or the palette.
pub fn scrim() -> Hsla {
    hsla(0., 0., 0., 0.45)
}

/// Rail surface, a touch denser than the base.
pub fn rail_fill() -> Hsla {
    slate(0.08, 0.42)
}

/// Floating glass panel. Without blur it falls back to a near-opaque smoked fill.
pub fn glass(blur: bool) -> Div {
    let panel = div()
        .rounded(px(16.))
        .border_1()
        .border_color(white(0.085))
        .shadow(vec![BoxShadow {
            color: hsla(0., 0., 0., 0.42),
            offset: point(px(0.), px(18.)),
            blur_radius: px(44.),
            spread_radius: px(-6.),
        }]);
    if blur {
        panel
            .backdrop_blur(px(GLASS_BLUR))
            .backdrop_saturation(0.15)
            .backdrop_tint(slate(0.09, 0.48))
            .backdrop_noise(0.018)
            .backdrop_highlight(0.42)
    } else {
        panel.bg(slate(0.1, 0.98))
    }
}

/// Small monospace label.
pub fn mono(size: f32, level: f32) -> Div {
    div()
        .font_family(MONO)
        .text_size(px(size))
        .line_height(px((size * 1.55).round()))
        .text_color(ink(level))
}

pub fn chip(level: f32) -> Div {
    mono(10.5, level)
        .px(px(6.))
        .py(px(1.))
        .rounded(px(5.))
        .border_1()
        .border_color(white(0.08))
}

/// Muted diff and failure tints, the only hues in the palette.
pub fn green(alpha: f32) -> Hsla {
    hsla(145. / 360., 0.38, 0.62, alpha)
}

pub fn red(alpha: f32) -> Hsla {
    hsla(355. / 360., 0.55, 0.66, alpha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_is_opaque_unless_the_backdrop_blurs() {
        assert_eq!(base(false, 0.6).a, 1.);
        assert_eq!(base(true, 0.82).a, 0.82);
        assert_eq!(base(true, 0.82).l, base(false, 0.82).l);
    }
}
