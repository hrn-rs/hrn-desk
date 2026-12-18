//! Obsidian Glass tokens in a Dark and a Light palette. Text and controls are achromatic:
//! hierarchy comes from brightness alone. Hues are kept to status, diffs and the ambient glow.
//! Views take every color from here; the root view sets the active palette each frame.

use std::cell::Cell;

use gpui::{
    BoxShadow, Div, Hsla, ParentElement, Rgba, Styled, div, hsla, linear_color_stop,
    linear_gradient, point, px,
};
pub use hrn_desk_core::settings::{Mode, SurfacePalette};

pub const W1: f32 = 0.96;
pub const W2: f32 = 0.78;
pub const W3: f32 = 0.58;
pub const W4: f32 = 0.42;
pub const W5: f32 = 0.30;

#[cfg(target_os = "linux")]
pub const SANS: &str = "Inter";
#[cfg(target_os = "macos")]
pub const SANS: &str = ".SystemUIFont";
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub const SANS: &str = "Segoe UI Variable Text";

#[cfg(target_os = "linux")]
pub const MONO: &str = "JetBrains Mono";
#[cfg(target_os = "macos")]
pub const MONO: &str = "Menlo";
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub const MONO: &str = "Cascadia Mono";

#[cfg(windows)]
pub const ICONS: &str = "Segoe Fluent Icons";

#[cfg(target_os = "linux")]
const SANS_CANDIDATES: &[&str] = &[
    "Inter",
    "Adwaita Sans",
    "Cantarell",
    "IBM Plex Sans",
    "Noto Sans",
    "Ubuntu",
    "DejaVu Sans",
    "Liberation Sans",
];

#[cfg(target_os = "macos")]
const SANS_CANDIDATES: &[&str] = &[".SystemUIFont", "Inter", "Helvetica Neue"];

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const SANS_CANDIDATES: &[&str] = &["Segoe UI Variable Text", "Segoe UI"];

#[cfg(target_os = "linux")]
const MONO_CANDIDATES: &[&str] = &[
    "JetBrains Mono",
    "Adwaita Mono",
    "Cascadia Mono",
    "IBM Plex Mono",
    "Fira Code",
    "Source Code Pro",
    "Noto Sans Mono",
    "DejaVu Sans Mono",
    "Liberation Mono",
];

#[cfg(target_os = "macos")]
const MONO_CANDIDATES: &[&str] = &["SF Mono", "JetBrains Mono", "Menlo"];

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const MONO_CANDIDATES: &[&str] = &["Cascadia Mono", "Consolas"];

/// Picks the first preferred family present in `available` (case-insensitive), else `fallback`.
pub fn pick_font<'a>(available: &[String], candidates: &[&'a str], fallback: &'a str) -> &'a str {
    candidates
        .iter()
        .copied()
        .find(|cand| available.iter().any(|name| name.eq_ignore_ascii_case(cand)))
        .unwrap_or(fallback)
}

/// Resolves the active UI and monospace font families against installed system fonts.
pub fn init_fonts(available: &[String]) {
    let sans = pick_font(available, SANS_CANDIDATES, SANS);
    let mono = pick_font(available, MONO_CANDIDATES, MONO);
    SANS_FAMILY.with(|f| f.set(sans));
    MONO_FAMILY.with(|f| f.set(mono));
    hrn_desk_term::view::set_font_family(mono);
}

pub fn sans() -> &'static str {
    SANS_FAMILY.with(Cell::get)
}

pub fn mono_family() -> &'static str {
    MONO_FAMILY.with(Cell::get)
}

pub const TITLEBAR_HEIGHT: f32 = 40.;
pub const RAIL_WIDTH: f32 = 300.;
pub const STAGE_MAX_WIDTH: f32 = 920.;

/// sRGB hex plus alpha, written the way THEME_ARCHITECTURE_PLAN.md lists the tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hex(u32, f32);

const fn hex(rgb: u32, a: f32) -> Hex {
    Hex(rgb, a)
}

impl Hex {
    pub fn hsla(self) -> Hsla {
        let Self(rgb, a) = self;
        let c = |shift: u32| ((rgb >> shift) & 0xFF) as f32 / 255.;
        Rgba {
            r: c(16),
            g: c(8),
            b: c(0),
            a,
        }
        .into()
    }

    pub fn alpha(self, a: f32) -> Hsla {
        Self(self.0, a).hsla()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub mode: Mode,
    /// Opaque window base.
    pub surface: Hex,
    /// Added to the user's tint when the backdrop blurs.
    pub tint_boost: f32,
    pub panel: Hex,
    pub elevated: Hex,
    #[allow(dead_code)]
    pub glass_tint: Hex,
    #[allow(dead_code)]
    pub glass_saturation: f32,
    #[allow(dead_code)]
    pub glass_highlight: f32,
    /// Overlay color of `tone`: white on Dark, cool black on Light.
    pub tone: Hex,
    /// Attention rims read heavier as dark lines on a light base, so Light draws a hairline.
    pub rim_gain: f32,
    pub rim_height: f32,
    /// Ink lightness at W1..W5; on Dark it is the level itself.
    pub ink: [f32; 5],
    pub ink_hue: f32,
    pub ink_sat: f32,
    pub on_accent: Hex,
    pub ok: Hex,
    pub err: Hex,
    pub warn: Hex,
    pub warn_ink: Hex,
    pub code_bg: Hex,
    pub term_well: Hex,
    pub scrim: Hex,
    pub shadow: Hex,
    pub ambient: Hex,
    pub glow_a: Hex,
    pub glow_b: Hex,
    pub mark_bus: Hex,
    pub mark_bright: Hex,
    pub mark_accent: Hex,
}

impl Palette {
    pub const DARK: Self = Self {
        mode: Mode::Dark,
        surface: hex(0x0B0C10, 1.),
        tint_boost: 0.,
        panel: hex(0x111218, 0.42),
        elevated: hex(0x15171E, 0.98),
        glass_tint: hex(0x13151B, 0.48),
        glass_saturation: 0.15,
        glass_highlight: 0.42,
        tone: hex(0xFFFFFF, 1.),
        rim_gain: 1.,
        rim_height: 2.,
        ink: [W1, W2, W3, W4, W5],
        ink_hue: 0.,
        ink_sat: 0.,
        on_accent: hex(0x0A0A0A, 1.),
        ok: hex(0x79C398, 1.),
        err: hex(0xD87981, 1.),
        warn: hex(0xD3B069, 1.),
        warn_ink: hex(0xDFC590, 1.),
        code_bg: hex(0x000000, 0.3),
        term_well: hex(0x080808, 0.55),
        scrim: hex(0x000000, 0.45),
        shadow: hex(0x000000, 0.42),
        ambient: hex(0x15182D, 0.55),
        glow_a: hex(0x262B73, 0.22),
        glow_b: hex(0x2F3341, 0.16),
        mark_bus: hex(0xE5E8F5, 0.28),
        mark_bright: hex(0xF5F6FA, 1.),
        mark_accent: hex(0x8E97E6, 1.),
    };

    pub const LIGHT: Self = Self {
        mode: Mode::Light,
        surface: hex(0xF4F5F8, 1.),
        tint_boost: 0.08,
        panel: hex(0xFFFFFF, 0.5),
        elevated: hex(0xFAFBFD, 1.),
        glass_tint: hex(0xFFFFFF, 0.62),
        glass_saturation: 0.6,
        glass_highlight: 0.7,
        tone: hex(0x0E1118, 1.),
        rim_gain: 0.32,
        rim_height: 1.,
        // #15171C #353841 #5C616B #7E838D #A4A8B0
        ink: [0.096, 0.231, 0.390, 0.524, 0.667],
        ink_hue: 222. / 360.,
        ink_sat: 0.12,
        on_accent: hex(0xFFFFFF, 1.),
        ok: hex(0x297A4B, 1.),
        err: hex(0xBE2D39, 1.),
        warn: hex(0x986416, 1.),
        warn_ink: hex(0x7A4F10, 1.),
        code_bg: hex(0x0E1118, 0.035),
        term_well: hex(0xFFFFFF, 0.6),
        scrim: hex(0x141820, 0.22),
        shadow: hex(0x141820, 0.12),
        ambient: hex(0xDBE1F0, 0.7),
        glow_a: hex(0xC8D1EF, 0.45),
        glow_b: hex(0xD9E0E8, 0.4),
        mark_bus: hex(0x282E50, 0.28),
        mark_bright: hex(0x15171C, 1.),
        mark_accent: hex(0x5560C8, 1.),
    };

    pub const SLATE_DARK: Self = Self {
        mode: Mode::Dark,
        surface: hex(0x141820, 1.),
        tint_boost: 0.,
        panel: hex(0x1B212C, 0.94),
        elevated: hex(0x212936, 0.98),
        glass_tint: hex(0x1B212C, 0.72),
        glass_saturation: 0.22,
        glass_highlight: 0.45,
        tone: hex(0xDCE6F5, 1.),
        rim_gain: 1.,
        rim_height: 2.,
        ink: [0.95, 0.81, 0.64, 0.49, 0.36],
        ink_hue: 215. / 360.,
        ink_sat: 0.14,
        on_accent: hex(0x0B1018, 1.),
        ok: hex(0x6EC995, 1.),
        err: hex(0xE27D87, 1.),
        warn: hex(0xE5B454, 1.),
        warn_ink: hex(0xF0CA7A, 1.),
        code_bg: hex(0x0D1017, 0.62),
        term_well: hex(0x0F131A, 0.82),
        scrim: hex(0x080B10, 0.50),
        shadow: hex(0x05070B, 0.48),
        ambient: hex(0x1E2738, 0.58),
        glow_a: hex(0x2F528A, 0.22),
        glow_b: hex(0x3B465E, 0.18),
        mark_bus: hex(0xC9D8F2, 0.30),
        mark_bright: hex(0xEEF3FB, 1.),
        mark_accent: hex(0x6CA6F8, 1.),
    };

    pub const SLATE_LIGHT: Self = Self {
        mode: Mode::Light,
        surface: hex(0xEDF1F6, 1.),
        tint_boost: 0.06,
        panel: hex(0xF6F8FC, 0.94),
        elevated: hex(0xFFFFFF, 1.),
        glass_tint: hex(0xFFFFFF, 0.78),
        glass_saturation: 0.5,
        glass_highlight: 0.72,
        tone: hex(0x162235, 1.),
        rim_gain: 0.42,
        rim_height: 1.,
        // High-contrast cool slate inks on #EDF1F6
        ink: [0.10, 0.23, 0.37, 0.49, 0.62],
        ink_hue: 218. / 360.,
        ink_sat: 0.18,
        on_accent: hex(0xFFFFFF, 1.),
        ok: hex(0x1F7546, 1.),
        err: hex(0xB82A36, 1.),
        warn: hex(0x945E12, 1.),
        warn_ink: hex(0x73490D, 1.),
        code_bg: hex(0x162235, 0.055),
        term_well: hex(0xFFFFFF, 0.85),
        scrim: hex(0x141C2B, 0.24),
        shadow: hex(0x141C2B, 0.14),
        ambient: hex(0xD8E2F2, 0.65),
        glow_a: hex(0xBFD0EE, 0.42),
        glow_b: hex(0xD5DCE6, 0.38),
        mark_bus: hex(0x28416B, 0.30),
        mark_bright: hex(0x141C2B, 1.),
        mark_accent: hex(0x2E65B8, 1.),
    };

    #[cfg(test)]
    pub const fn of(mode: Mode) -> &'static Self {
        match mode {
            Mode::Dark => &Self::DARK,
            Mode::Light => &Self::LIGHT,
        }
    }

    pub const fn get(mode: Mode, surface: SurfacePalette) -> &'static Self {
        match (mode, surface) {
            (Mode::Dark, SurfacePalette::Monochrome) => &Self::DARK,
            (Mode::Light, SurfacePalette::Monochrome) => &Self::LIGHT,
            (Mode::Dark, SurfacePalette::Slate) => &Self::SLATE_DARK,
            (Mode::Light, SurfacePalette::Slate) => &Self::SLATE_LIGHT,
        }
    }

    /// Lightness of ink at brightness `level` (W1 brightest). Light interpolates between its
    /// W anchors and keeps the end slopes past W1 and W5.
    pub fn ink_lightness(&self, level: f32) -> f32 {
        if self.mode == Mode::Dark {
            return level.clamp(0., 1.);
        }
        let levels = [W1, W2, W3, W4, W5];
        let seg = (0..4).find(|&i| level >= levels[i + 1]).unwrap_or(3);
        let (l0, l1) = (levels[seg], levels[seg + 1]);
        let (v0, v1) = (self.ink[seg], self.ink[seg + 1]);
        (v0 + (level - l0) * (v1 - v0) / (l1 - l0)).clamp(0.04, 0.94)
    }

    pub fn ink(&self, level: f32) -> Hsla {
        hsla(self.ink_hue, self.ink_sat, self.ink_lightness(level), 1.)
    }
}

thread_local! {
    static MODE: Cell<Mode> = const { Cell::new(Mode::Dark) };
    static SURFACE_PALETTE: Cell<SurfacePalette> = const { Cell::new(SurfacePalette::Monochrome) };
    static SANS_FAMILY: Cell<&'static str> = const { Cell::new(SANS) };
    static MONO_FAMILY: Cell<&'static str> = const { Cell::new(MONO) };
    static UI_SCALE: Cell<f32> = const { Cell::new(1.0) };
}

pub fn set_mode(mode: Mode) {
    MODE.with(|m| m.set(mode));
    hrn_desk_term::palette::set_light(mode == Mode::Light);
}

pub fn set_palette(surface: SurfacePalette) {
    SURFACE_PALETTE.with(|p| p.set(surface));
}

pub fn is_slate() -> bool {
    SURFACE_PALETTE.with(Cell::get) == SurfacePalette::Slate
}

pub fn set_ui_scale(scale: f32) {
    let snapped = hrn_desk_core::settings::snap_ui_scale(scale);
    UI_SCALE.with(|s| s.set(snapped));
    hrn_desk_term::view::set_font_scale(snapped);
}

pub fn ui_scale() -> f32 {
    UI_SCALE.with(Cell::get)
}

/// Scales a base pixel size by the active UI scale factor.
pub fn spx(base: f32) -> gpui::Pixels {
    px((base * ui_scale()).max(1.))
}

/// Effective left rail width, growing gently when UI scale exceeds 100% so labels don't crush.
pub fn rail_width() -> f32 {
    (RAIL_WIDTH * ui_scale().max(1.0)).round()
}

pub fn palette() -> &'static Palette {
    Palette::get(MODE.with(Cell::get), SURFACE_PALETTE.with(Cell::get))
}

/// Text at brightness `level`, W1 primary through W5 faint.
pub fn ink(level: f32) -> Hsla {
    palette().ink(level)
}

/// Overlay of the ink polarity: white on Dark, black on Light.
pub fn tone(alpha: f32) -> Hsla {
    palette().tone.alpha(alpha)
}

/// Calm brand accent tint for transient navigation highlights (Dark `#8E97E6`, Light `#5560C8`).
pub fn accent(alpha: f32) -> Hsla {
    palette().mark_accent.alpha(alpha)
}

/// Top rim of a card that wants attention (approval countdown, open ask).
pub fn rim(alpha: f32) -> Div {
    let p = palette();
    div()
        .h(px(p.rim_height))
        .bg(p.tone.alpha(alpha * p.rim_gain))
}

pub fn on_accent() -> Hsla {
    palette().on_accent.hsla()
}

pub fn code_bg() -> Hsla {
    palette().code_bg.hsla()
}

pub fn term_well() -> Hsla {
    palette().term_well.hsla()
}

pub fn shadow() -> Hsla {
    palette().shadow.hsla()
}

pub fn elevated() -> Hsla {
    palette().elevated.hsla()
}

pub fn warn(alpha: f32) -> Hsla {
    palette().warn.alpha(alpha)
}

pub fn warn_ink() -> Hsla {
    palette().warn_ink.hsla()
}

/// Success and diff-add tint.
pub fn ok(alpha: f32) -> Hsla {
    palette().ok.alpha(alpha)
}

/// Failure and diff-remove tint.
pub fn fail(alpha: f32) -> Hsla {
    palette().err.alpha(alpha)
}

/// Window base. Over a blurring backdrop it is a frosted tint of alpha `tint`; when the system
/// does not blur (remote desktop) it is opaque, so nothing behind the window is ever readable.
pub fn base(backdrop_blurs: bool, tint: f32) -> Hsla {
    let p = palette();
    p.surface.alpha(if backdrop_blurs {
        (tint + p.tint_boost).min(0.97)
    } else {
        1.
    })
}

/// Ambient light behind everything: a glow top left and a slate one bottom right, both
/// fading into the base, scaled by `density`. Paint it as the first child of a relative
/// container.
pub fn ambient(density: f32) -> Div {
    let p = palette();
    let k = density.max(0.);
    let scaled = |c: Hex| c.alpha((c.1 * k).min(1.));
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
                inset: false,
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
            linear_color_stop(scaled(p.ambient), 0.),
            linear_color_stop(p.surface.alpha(0.), 0.62),
        ))
        .child(glow(scaled(p.glow_a), 280.).top(px(-260.)).left(px(-140.)))
        .child(
            glow(scaled(p.glow_b), 320.)
                .bottom(px(-300.))
                .right(px(-120.)),
        )
}

/// Dims the whole window under a modal or the palette.
pub fn scrim() -> Hsla {
    palette().scrim.hsla()
}

/// Rail surface, a touch denser than the base.
pub fn rail_fill() -> Hsla {
    palette().panel.hsla()
}

/// Floating glass panel. Upstream GPUI 0.3 does not paint in-window backdrop blur, so when
/// blur is enabled we use a slightly translucent elevated fill that keeps underlying feed text
/// crisp while letting compositor blur (`background-effect { blur true; }`) breathe around it.
pub fn glass(blur: bool) -> Div {
    let p = palette();
    let light = p.mode == Mode::Light;
    let panel = div()
        .rounded(px(16.))
        .border_1()
        .border_color(tone(if light { 0.1 } else { 0.085 }))
        .shadow(vec![BoxShadow {
            color: shadow(),
            offset: point(px(0.), px(if light { 14. } else { 18. })),
            blur_radius: px(if light { 36. } else { 44. }),
            spread_radius: px(if light { -8. } else { -6. }),
            inset: false,
        }]);
    if blur {
        panel.bg(p.elevated.alpha(if light { 0.96 } else { 0.94 }))
    } else {
        panel.bg(p.elevated.hsla())
    }
}

/// Small monospace label.
pub fn mono(size: f32, level: f32) -> Div {
    div()
        .font_family(mono_family())
        .text_size(spx(size))
        .line_height(spx((size * 1.55).round()))
        .text_color(ink(level))
}

pub fn chip(level: f32) -> Div {
    mono(11., level)
        .px(px(6.))
        .py(px(1.))
        .rounded(px(5.))
        .border_1()
        .border_color(tone(0.08))
}

pub enum BrandLayer {
    Bus,
    Bright,
    Accent,
}

pub fn brand(layer: BrandLayer) -> Hsla {
    let p = palette();
    match layer {
        BrandLayer::Bus => p.mark_bus,
        BrandLayer::Bright => p.mark_bright,
        BrandLayer::Accent => p.mark_accent,
    }
    .hsla()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_mode<T>(mode: Mode, f: impl FnOnce() -> T) -> T {
        set_mode(mode);
        let out = f();
        set_mode(Mode::Dark);
        out
    }

    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let lum = |c: Hsla| {
            let c = Rgba::from(c);
            let lin = |v: f32| {
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn base_is_opaque_unless_the_backdrop_blurs() {
        for mode in [Mode::Dark, Mode::Light] {
            with_mode(mode, || {
                assert_eq!(base(false, 0.6).a, 1.);
                assert!((base(true, 0.82).l - base(false, 0.82).l).abs() < 1e-6);
                assert!(base(true, 0.97).a <= 0.97);
            });
        }
        assert_eq!(with_mode(Mode::Dark, || base(true, 0.82).a), 0.82);
        assert!((with_mode(Mode::Light, || base(true, 0.82).a) - 0.90).abs() < 1e-6);
    }

    #[test]
    fn hex_tokens_match_the_plan() {
        let back = Rgba::from(Palette::DARK.surface.hsla());
        let bytes = [back.r, back.g, back.b].map(|c| (c * 255.).round() as u8);
        assert_eq!(bytes, [0x0B, 0x0C, 0x10]);
        assert_eq!(Palette::LIGHT.on_accent.hsla().l, 1.);
    }

    #[test]
    fn dark_ink_is_the_level_and_light_ink_inverts_it() {
        let dark = Palette::of(Mode::Dark);
        let light = Palette::of(Mode::Light);
        assert_eq!(dark.ink(W3).l, W3);
        for (i, w) in [W1, W2, W3, W4, W5].into_iter().enumerate() {
            assert!((light.ink_lightness(w) - light.ink[i]).abs() < 1e-5);
        }
        let mut last = 0.;
        for level in [1., W1, 0.9, W2, W3, W4, W5, 0.2, 0.] {
            let l = light.ink_lightness(level);
            assert!(l >= last, "light ink must darken as the level brightens");
            last = l;
        }
    }

    #[test]
    fn tokens_follow_the_active_mode() {
        assert_eq!(with_mode(Mode::Dark, || tone(0.07).l), 1.);
        assert!(with_mode(Mode::Light, || tone(0.07).l) < 0.1);
        assert!((with_mode(Mode::Light, || tone(0.07).a) - 0.07).abs() < 1e-6);
        assert_eq!(with_mode(Mode::Light, || palette().mode), Mode::Light);
        assert!(with_mode(Mode::Light, || fail(1.).l) < with_mode(Mode::Dark, || fail(1.).l));
        assert!(with_mode(Mode::Light, on_accent).l > 0.99);
        assert!(with_mode(Mode::Dark, on_accent).l < 0.05);
    }

    #[test]
    fn light_rim_is_a_soft_hairline() {
        let (dark, light) = (Palette::of(Mode::Dark), Palette::of(Mode::Light));
        assert_eq!(light.rim_height, 1.);
        assert!(light.rim_height < dark.rim_height);
        assert!(0.9 * light.rim_gain < 0.35);
    }

    #[test]
    fn pick_font_prefers_first_installed_candidate_and_falls_back() {
        let candidates = &["Inter", "Adwaita Sans", "Noto Sans"];
        let have = |names: &[&str]| names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            pick_font(&have(&["Noto Sans", "Inter"]), candidates, "Fallback"),
            "Inter"
        );
        assert_eq!(
            pick_font(
                &have(&["Noto Sans", "adwaita sans"]),
                candidates,
                "Fallback"
            ),
            "Adwaita Sans"
        );
        assert_eq!(
            pick_font(&have(&["DejaVu Serif"]), candidates, "Fallback"),
            "Fallback"
        );
        assert_eq!(pick_font(&[], candidates, "Fallback"), "Fallback");
    }

    #[test]
    fn light_ink_keeps_readable_contrast_on_the_base() {
        let p = Palette::of(Mode::Light);
        let bg = p.surface.hsla();
        assert!(contrast(p.ink(W1), bg) > 15.);
        assert!(contrast(p.ink(W2), bg) > 9.);
        assert!(contrast(p.ink(W3), bg) > 5.);
        assert!(contrast(p.ink(W4), bg) > 3.5);
        assert!(contrast(p.err.hsla(), bg) > 4.5);
        assert!(contrast(p.ok.hsla(), bg) > 4.5);
        assert!(contrast(p.warn_ink.hsla(), bg) > 4.5);
    }

    #[test]
    fn slate_palettes_keep_readable_contrast_and_distinct_panels() {
        for mode in [Mode::Dark, Mode::Light] {
            let p = Palette::get(mode, SurfacePalette::Slate);
            let bg = p.surface.hsla();
            assert_ne!(p.surface, p.panel);
            assert_ne!(p.panel, p.elevated);
            assert!(contrast(p.ink(W1), bg) > 12.);
            assert!(contrast(p.ink(W2), bg) > 7.);
            assert!(contrast(p.ink(W3), bg) > 4.5);
            assert!(contrast(p.err.hsla(), bg) > 4.5);
            assert!(contrast(p.ok.hsla(), bg) > 4.5);
            assert!(contrast(p.warn_ink.hsla(), bg) > 4.5);
            assert!(contrast(p.mark_accent.hsla(), bg) > 4.0);
        }
    }
}
