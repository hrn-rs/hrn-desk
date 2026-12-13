//! Assets compiled into the binary and served to GPUI's `svg()`.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

pub const MARK_BRIGHT: &str = "mark-bright.svg";
pub const MARK_BUS: &str = "mark-bus.svg";
pub const MARK_ACCENT: &str = "mark-accent.svg";

const FILES: &[(&str, &[u8])] = &[
    (MARK_BRIGHT, include_bytes!("../assets/mark-bright.svg")),
    (MARK_BUS, include_bytes!("../assets/mark-bus.svg")),
    (MARK_ACCENT, include_bytes!("../assets/mark-accent.svg")),
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(FILES
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(FILES
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_load() {
        for name in [MARK_BRIGHT, MARK_BUS, MARK_ACCENT] {
            let bytes = Assets.load(name).unwrap().unwrap();
            assert!(bytes.starts_with(b"<svg"));
        }
        assert!(Assets.load("missing.svg").unwrap().is_none());
    }
}
