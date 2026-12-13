//! "Ghostty Mono": every ANSI color collapses to a gray level. Hues that sit next to each
//! other in normal output (red/green, blue/magenta) get levels far enough apart to stay
//! distinguishable; errors (red) read brighter than success (green).

use std::cell::Cell;

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

/// Gray level, 0 black to 1 white.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lum(pub f32);

impl Lum {
    pub fn dimmed(self) -> Self {
        Self(self.0 * 0.62)
    }

    pub fn brightened(self) -> Self {
        Self((self.0 + 0.08).min(1.0))
    }
}

thread_local! {
    static LIGHT: Cell<bool> = const { Cell::new(false) };
}

/// Paints the grid for a light window: every level is mirrored, so the order stays.
pub fn set_light(light: bool) {
    LIGHT.with(|l| l.set(light));
}

/// Lightness to paint `lum` with under the current window theme.
pub fn shade(lum: Lum) -> f32 {
    if LIGHT.with(Cell::get) {
        1.0 - 0.97 * lum.0
    } else {
        lum.0
    }
}

pub const FOREGROUND: Lum = Lum(0.86);
pub const BACKGROUND: Lum = Lum(0.055);
pub const CURSOR: Lum = Lum(0.94);
pub const SELECTION: Lum = Lum(0.34);

/// Levels for the 16 base colors: black, red, green, yellow, blue, magenta, cyan, white,
/// then the bright variants.
const BASE: [f32; 16] = [
    0.20, 0.80, 0.60, 0.88, 0.46, 0.66, 0.72, 0.84, //
    0.42, 0.92, 0.74, 0.96, 0.58, 0.80, 0.84, 1.00,
];

fn luma(rgb: Rgb) -> Lum {
    let lin = |c: u8| f32::from(c) / 255.0;
    Lum(0.2126 * lin(rgb.r) + 0.7152 * lin(rgb.g) + 0.0722 * lin(rgb.b))
}

fn indexed(i: u8) -> Lum {
    match i {
        0..=15 => Lum(BASE[i as usize]),
        16..=231 => {
            let i = i - 16;
            let step = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            luma(Rgb {
                r: step(i / 36),
                g: step((i / 6) % 6),
                b: step(i % 6),
            })
        }
        232..=255 => Lum((8.0 + f32::from(i - 232) * 10.0) / 255.0),
    }
}

fn named(color: NamedColor) -> Lum {
    let n = color as usize;
    match color {
        NamedColor::Foreground | NamedColor::BrightForeground => FOREGROUND,
        NamedColor::DimForeground => FOREGROUND.dimmed(),
        NamedColor::Background => BACKGROUND,
        NamedColor::Cursor => CURSOR,
        _ if n < 16 => Lum(BASE[n]),
        // DimBlack..DimWhite follow the bright block in alacritty's numbering.
        _ if (259..267).contains(&n) => Lum(BASE[n - 259]).dimmed(),
        _ => FOREGROUND,
    }
}

/// Programs can override palette slots with OSC 4/10/11; those overrides keep their
/// brightness.
pub fn resolve(color: Color, _fg: bool, colors: &Colors) -> Lum {
    match color {
        Color::Spec(rgb) => luma(rgb),
        Color::Indexed(i) => colors[i as usize].map_or_else(|| indexed(i), luma),
        Color::Named(name) => colors[name].map_or_else(|| named(name), luma),
    }
}

/// `None` for the default background, so glass shows through.
pub fn resolve_bg(color: Color, colors: &Colors) -> Option<Lum> {
    match color {
        Color::Named(NamedColor::Background) => None,
        other => Some(resolve(other, false, colors)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_and_green_stay_apart() {
        let colors = Colors::default();
        let red = resolve(Color::Named(NamedColor::Red), true, &colors);
        let green = resolve(Color::Named(NamedColor::Green), true, &colors);
        assert!((red.0 - green.0).abs() > 0.15);
    }

    #[test]
    fn light_mirrors_levels_and_keeps_their_order() {
        set_light(true);
        assert!(shade(FOREGROUND) < 0.2 && shade(BACKGROUND) > 0.9);
        assert!(shade(Lum(0.3)) > shade(Lum(0.6)));
        set_light(false);
        assert_eq!(shade(FOREGROUND), FOREGROUND.0);
    }

    #[test]
    fn cube_and_ramp_are_monotonic_in_gray() {
        assert!(indexed(232).0 < indexed(255).0);
        assert!(indexed(16).0 < indexed(231).0);
    }
}
