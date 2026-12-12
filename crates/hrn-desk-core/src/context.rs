//! Context window sizes for models whose driver does not report one.
//!
//! Codex reports `modelContextWindow` and Claude's result message carries one, but the
//! antigravity driver and the transcript fallback only give token counts. Unknown families
//! return `None`, so the caller shows tokens used without a limit.

pub const GEMINI_WINDOW: u64 = 1_048_576;
pub const CLAUDE_WINDOW: u64 = 200_000;
pub const CLAUDE_1M_WINDOW: u64 = 1_000_000;

/// Window for a model id or display name, e.g. `gemini-3-pro`, `Gemini 3 Pro (High)`,
/// `claude-opus-4-5[1m]`.
pub fn model_window(model: &str) -> Option<u64> {
    let m = model.trim().to_ascii_lowercase();
    if m.contains("gemini") {
        return Some(GEMINI_WINDOW);
    }
    let claude = ["claude", "opus", "sonnet", "haiku"]
        .iter()
        .any(|k| m.contains(k));
    if claude {
        let one_m = m.contains("[1m]") || m.ends_with("-1m") || m.contains("1m context");
        return Some(if one_m {
            CLAUDE_1M_WINDOW
        } else {
            CLAUDE_WINDOW
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_is_one_mebi_token() {
        assert_eq!(model_window("gemini-2.5-pro"), Some(1_048_576));
        assert_eq!(model_window("gemini-3-flash"), Some(1_048_576));
        assert_eq!(model_window("Gemini 3 Pro (High)"), Some(1_048_576));
        assert_eq!(model_window("gemini-4-neon-xhigh"), Some(1_048_576));
    }

    #[test]
    fn claude_by_variant() {
        assert_eq!(model_window("claude-sonnet-4-5-20250929"), Some(200_000));
        assert_eq!(model_window("opus"), Some(200_000));
        assert_eq!(model_window("claude-opus-4-5[1m]"), Some(1_000_000));
        assert_eq!(model_window("sonnet[1m]"), Some(1_000_000));
    }

    #[test]
    fn codex_and_unknown_wait_for_a_reported_window() {
        assert_eq!(model_window("gpt-5-codex"), None);
        assert_eq!(model_window("codex"), None);
        assert_eq!(model_window(""), None);
    }
}
