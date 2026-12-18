//! UI icons: Segoe Fluent Icons on Windows, bundled monochrome Lucide-style SVGs on Linux/macOS.
//! Painting the SVG through a `canvas` lets every icon inherit its ancestor's `text_color`,
//! `:hover` text color and `opacity` just like a font glyph.

use gpui::{Div, ParentElement, Styled, div, px};
#[cfg(not(windows))]
use gpui::{TransformationMatrix, canvas};

/// Maps every Segoe Fluent PUA codepoint used by the desk to its bundled SVG asset path.
#[cfg(any(not(windows), test))]
pub fn asset_for(glyph: &str) -> Option<&'static str> {
    Some(match glyph {
        "\u{E70D}" => "icons/chevron-down.svg",
        "\u{E70E}" => "icons/chevron-up.svg",
        "\u{E70F}" => "icons/edit.svg",
        "\u{E710}" => "icons/plus.svg",
        "\u{E711}" | "\u{E8BB}" => "icons/x.svg",
        "\u{E712}" => "icons/more.svg",
        "\u{E713}" => "icons/settings.svg",
        "\u{E716}" => "icons/agent.svg",
        "\u{E71A}" => "icons/stop.svg",
        "\u{E721}" => "icons/search.svg",
        "\u{E723}" => "icons/paperclip.svg",
        "\u{E72E}" => "icons/lock.svg",
        "\u{E739}" => "icons/checkbox.svg",
        "\u{E73E}" => "icons/check.svg",
        "\u{E74A}" => "icons/arrow-up.svg",
        "\u{E756}" => "icons/terminal.svg",
        "\u{E768}" => "icons/play.svg",
        "\u{E76C}" => "icons/chevron-right.svg",
        "\u{E774}" => "icons/globe.svg",
        "\u{E7BA}" => "icons/warning.svg",
        "\u{E823}" => "icons/clock.svg",
        "\u{E8A5}" => "icons/file-text.svg",
        "\u{E8A7}" => "icons/external-link.svg",
        "\u{E8C8}" => "icons/copy.svg",
        "\u{E8E5}" => "icons/file.svg",
        "\u{E90F}" => "icons/wrench.svg",
        "\u{E921}" => "icons/minus.svg",
        "\u{E922}" => "icons/square.svg",
        "\u{E943}" => "icons/plug.svg",
        "\u{E945}" => "icons/spark.svg",
        "\u{E946}" => "icons/info.svg",
        "\u{E9CE}" => "icons/help.svg",
        "\u{E9D5}" => "icons/list-checks.svg",
        "\u{E9F5}" => "icons/layers.svg",
        "\u{EA8F}" => "icons/bell.svg",
        _ => return None,
    })
}

/// Renders one UI icon at `size` logical pixels, inheriting the enclosing `text_color`.
pub fn glyph(codepoint: &'static str, size: f32) -> Div {
    #[cfg(windows)]
    {
        div()
            .font_family(crate::theme::ICONS)
            .text_size(crate::theme::spx(size))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(codepoint)
    }

    #[cfg(not(windows))]
    {
        // 24x24 Lucide viewboxes include a 2px margin, so scale slightly for optical parity.
        let box_size = (size * 1.15).round().max(8.);
        let mut el = div().flex().items_center().justify_center().flex_shrink_0();
        if let Some(path) = asset_for(codepoint) {
            el = el.child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, cx| {
                        if bounds.size.width > px(0.) && bounds.size.height > px(0.) {
                            let color = window.text_style().color;
                            let _ = window.paint_svg(
                                bounds,
                                path.into(),
                                None,
                                TransformationMatrix::unit(),
                                color,
                                cx,
                            );
                        }
                    },
                )
                .size(px(box_size))
                .flex_shrink_0(),
            );
        }
        el
    }
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource;

    use super::*;
    use crate::assets::Assets;

    const ALL_GLYPHS: &[&str] = &[
        "\u{E70D}", "\u{E70E}", "\u{E70F}", "\u{E710}", "\u{E711}", "\u{E712}", "\u{E713}",
        "\u{E716}", "\u{E71A}", "\u{E721}", "\u{E723}", "\u{E72E}", "\u{E739}", "\u{E73E}",
        "\u{E74A}", "\u{E756}", "\u{E768}", "\u{E76C}", "\u{E774}", "\u{E7BA}", "\u{E823}",
        "\u{E8A5}", "\u{E8A7}", "\u{E8BB}", "\u{E8C8}", "\u{E8E5}", "\u{E90F}", "\u{E921}",
        "\u{E922}", "\u{E943}", "\u{E945}", "\u{E946}", "\u{E9CE}", "\u{E9D5}", "\u{E9F5}",
        "\u{EA8F}",
    ];

    #[test]
    fn every_ui_glyph_maps_to_a_bundled_svg() {
        for &g in ALL_GLYPHS {
            let path = asset_for(g).unwrap_or_else(|| panic!("unmapped glyph {g:?}"));
            let bytes = Assets
                .load(path)
                .expect("asset load")
                .unwrap_or_else(|| panic!("missing SVG asset {path}"));
            let text = std::str::from_utf8(&bytes).expect("utf-8 svg");
            assert!(
                text.starts_with("<svg ") && text.contains("viewBox=\"0 0 24 24\""),
                "{path} is not a 24x24 svg"
            );
        }
        assert_eq!(asset_for("?"), None);
    }
}
