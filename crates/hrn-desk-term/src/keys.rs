//! Keystroke to PTY bytes, xterm style. Printable text is not handled here: it arrives through
//! the platform input handler (`WM_CHAR` / IME commit) so layouts and composition work.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Mods {
    /// xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl.
    const fn param(self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8
    }

    const fn any(self) -> bool {
        self.ctrl || self.alt || self.shift
    }
}

fn csi_cursor(letter: char, mods: Mods, app_cursor: bool) -> Vec<u8> {
    if mods.any() {
        format!("\x1b[1;{}{letter}", mods.param()).into_bytes()
    } else if app_cursor {
        format!("\x1bO{letter}").into_bytes()
    } else {
        format!("\x1b[{letter}").into_bytes()
    }
}

fn csi_tilde(code: u8, mods: Mods) -> Vec<u8> {
    if mods.any() {
        format!("\x1b[{code};{}~", mods.param()).into_bytes()
    } else {
        format!("\x1b[{code}~").into_bytes()
    }
}

/// Bytes for a non-text key, or `None` when the key should reach the text input path.
/// `key` uses gpui names (`enter`, `up`, `f5`, `a`).
pub fn encode_key(key: &str, mods: Mods, app_cursor: bool) -> Option<Vec<u8>> {
    let bytes = match key {
        "enter" => {
            if mods.alt {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            }
        }
        "backspace" => match (mods.ctrl, mods.alt) {
            (true, _) => vec![0x08],
            (false, true) => b"\x1b\x7f".to_vec(),
            (false, false) => vec![0x7f],
        },
        "tab" if mods.shift => b"\x1b[Z".to_vec(),
        "tab" => b"\t".to_vec(),
        "escape" => b"\x1b".to_vec(),
        "up" => csi_cursor('A', mods, app_cursor),
        "down" => csi_cursor('B', mods, app_cursor),
        "right" => csi_cursor('C', mods, app_cursor),
        "left" => csi_cursor('D', mods, app_cursor),
        "home" => csi_cursor('H', mods, app_cursor),
        "end" => csi_cursor('F', mods, app_cursor),
        "insert" => csi_tilde(2, mods),
        "delete" => csi_tilde(3, mods),
        "pageup" => csi_tilde(5, mods),
        "pagedown" => csi_tilde(6, mods),
        "f1" | "f2" | "f3" | "f4" => {
            let letter = (b'P' + key[1..].parse::<u8>().ok()? - 1) as char;
            if mods.any() {
                format!("\x1b[1;{}{letter}", mods.param()).into_bytes()
            } else {
                format!("\x1bO{letter}").into_bytes()
            }
        }
        "f5" => csi_tilde(15, mods),
        "f6" => csi_tilde(17, mods),
        "f7" => csi_tilde(18, mods),
        "f8" => csi_tilde(19, mods),
        "f9" => csi_tilde(20, mods),
        "f10" => csi_tilde(21, mods),
        "f11" => csi_tilde(23, mods),
        "f12" => csi_tilde(24, mods),
        "space" if mods.ctrl => vec![0],
        _ if mods.ctrl && !mods.alt => return ctrl_byte(key).map(|b| vec![b]),
        _ if mods.alt && !mods.ctrl && key.chars().count() == 1 => {
            let mut out = vec![0x1b];
            let ch = if mods.shift {
                key.to_uppercase()
            } else {
                key.to_owned()
            };
            out.extend_from_slice(ch.as_bytes());
            out
        }
        _ => return None,
    };
    Some(bytes)
}

fn ctrl_byte(key: &str) -> Option<u8> {
    let mut chars = key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match ch {
        'a'..='z' => Some(ch as u8 - b'a' + 1),
        '@' | '2' => Some(0),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '-' | '7' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

/// Clipboard text for the PTY: CRLF normalized to CR, wrapped when the program asked for
/// bracketed paste. Escape bytes inside the paste are dropped so the paste cannot close the
/// bracket early.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        let mut out = b"\x1b[200~".to_vec();
        out.extend(normalized.bytes().filter(|&b| b != 0x1b));
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: false,
    };
    const CTRL: Mods = Mods {
        ctrl: true,
        alt: false,
        shift: false,
    };

    #[test]
    fn arrows_follow_cursor_key_mode() {
        assert_eq!(encode_key("up", NONE, false).unwrap(), b"\x1b[A");
        assert_eq!(encode_key("up", NONE, true).unwrap(), b"\x1bOA");
        assert_eq!(encode_key("left", CTRL, true).unwrap(), b"\x1b[1;5D");
    }

    #[test]
    fn control_letters_and_specials() {
        assert_eq!(encode_key("c", CTRL, false).unwrap(), [3]);
        assert_eq!(encode_key("[", CTRL, false).unwrap(), [0x1b]);
        assert_eq!(encode_key("enter", NONE, false).unwrap(), b"\r");
        let shift = Mods {
            shift: true,
            ..NONE
        };
        assert_eq!(encode_key("enter", shift, false).unwrap(), b"\r");
        assert_eq!(encode_key("backspace", NONE, false).unwrap(), [0x7f]);
        assert_eq!(encode_key("f5", NONE, false).unwrap(), b"\x1b[15~");
        assert_eq!(encode_key("f2", NONE, false).unwrap(), b"\x1bOQ");
        let alt = Mods { alt: true, ..NONE };
        assert_eq!(encode_key("x", alt, false).unwrap(), b"\x1bx");
    }

    #[test]
    fn printable_keys_go_to_text_input() {
        assert_eq!(encode_key("a", NONE, false), None);
        let shift = Mods {
            shift: true,
            ..NONE
        };
        assert_eq!(encode_key("a", shift, false), None);
        assert_eq!(encode_key("space", NONE, false), None);
    }

    #[test]
    fn bracketed_paste_wraps_and_strips_escapes() {
        assert_eq!(encode_paste("a\r\nb\n", false), b"a\rb\r");
        assert_eq!(
            encode_paste("x\x1b[201~y", true),
            b"\x1b[200~x[201~y\x1b[201~"
        );
    }
}
