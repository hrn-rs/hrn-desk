//! Obsidian Glass tokens. Everything is achromatic: hierarchy comes from brightness alone.

use gpui::{BoxShadow, Div, Hsla, Styled, div, hsla, point, px};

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

/// Smoked base painted over the DWM Acrylic backdrop.
pub fn base() -> Hsla {
    hsla(0., 0., 0.035, 0.74)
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
            .backdrop_tint(hsla(0., 0., 0.085, 0.36))
            .backdrop_noise(0.018)
            .backdrop_highlight(0.42)
    } else {
        panel.bg(hsla(0., 0., 0.12, 0.97))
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
