//! Composition state behind the terminal's `EntityInputHandler`. The terminal has no editable
//! buffer, so the IME only ever sees the in-progress composition; a commit becomes PTY bytes.

use std::ops::Range;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImeState {
    marked: String,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

impl ImeState {
    pub fn marked(&self) -> &str {
        &self.marked
    }

    pub fn is_composing(&self) -> bool {
        !self.marked.is_empty()
    }

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.is_composing().then(|| 0..utf16_len(&self.marked))
    }

    /// Caret at the end of the composition, in UTF-16 units.
    pub fn caret(&self) -> Range<usize> {
        let end = utf16_len(&self.marked);
        end..end
    }

    pub fn mark(&mut self, text: &str) {
        text.clone_into(&mut self.marked);
    }

    pub fn unmark(&mut self) {
        self.marked.clear();
    }

    /// Ends any composition and returns the bytes to write. Control characters are dropped:
    /// Enter, Tab and Backspace reach the PTY through the key path.
    pub fn commit(&mut self, text: &str) -> Vec<u8> {
        self.marked.clear();
        text.chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_then_commit_sends_only_committed_text() {
        let mut ime = ImeState::default();
        ime.mark("ni");
        assert_eq!(ime.marked_range(), Some(0..2));
        ime.mark("你");
        assert_eq!(ime.marked_range(), Some(0..1));
        let bytes = ime.commit("你好");
        assert_eq!(bytes, "你好".as_bytes());
        assert!(!ime.is_composing());
        assert_eq!(ime.marked_range(), None);
    }

    #[test]
    fn cyrillic_and_astral_text_is_utf8_and_utf16_aware() {
        let mut ime = ImeState::default();
        assert_eq!(ime.commit("Привет"), "Привет".as_bytes());
        ime.mark("𝄞a");
        assert_eq!(ime.caret(), 3..3);
    }

    #[test]
    fn control_characters_are_not_committed() {
        let mut ime = ImeState::default();
        assert_eq!(ime.commit("a\r\u{8}b"), b"ab");
    }
}
