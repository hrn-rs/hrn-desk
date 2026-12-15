//! Context window sizes for models whose driver does not report one.
//!
//! Codex reports `modelContextWindow` and Claude's result message carries one, but the
//! antigravity driver and the transcript fallback only give token counts. Unknown families
//! return `None`, so the caller shows tokens used without a limit.

use std::sync::Arc;

use crate::store::{Timeline, Turn};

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

/// `(used, window)` for the context pill. The daemon's `context_used` / `context_window`
/// win; prompt tokens of the last turn and the model table are for daemons without them.
pub fn indicator(
    timeline: Option<&Timeline>,
    turns: &[Arc<Turn>],
    model_table: Option<u64>,
) -> Option<(u64, Option<u64>)> {
    let reported = timeline.and_then(|t| t.context_window);
    let used = match timeline.and_then(|t| t.context_used) {
        Some(used) => used,
        None => Some(turns.iter().rev().find_map(|t| t.usage)?.prompt_tokens).filter(|&n| n > 0)?,
    };
    let window = reported.or_else(|| model_table.and_then(|table| table_window(table, used)));
    Some((used, window))
}

/// The table only knows the model family. A Claude session already past 200k is on the
/// 1M beta; any other guess below the usage is dropped.
fn table_window(table: u64, used: u64) -> Option<u64> {
    if used <= table {
        Some(table)
    } else if table == CLAUDE_WINDOW && used <= CLAUDE_1M_WINDOW {
        Some(CLAUDE_1M_WINDOW)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{TabEvent, TabEventEnvelope, Usage};
    use crate::store::TurnState;

    fn apply(tl: &mut Timeline, seq: u64, json: serde_json::Value) {
        let event: TabEvent = serde_json::from_value(json).unwrap();
        tl.apply(&TabEventEnvelope {
            tab_id: "t".into(),
            seq,
            generation: 1,
            timestamp_ms: 0,
            turn_id: Some("t1".into()),
            step_id: None,
            sub_id: None,
            event,
        });
    }

    fn prompt(n: u64) -> serde_json::Value {
        serde_json::json!({"prompt_tokens": n, "completion_tokens": 10, "total_tokens": n + 10})
    }

    #[test]
    fn daemon_context_used_wins_over_the_turn_total() {
        let mut tl = Timeline::default();
        apply(
            &mut tl,
            1,
            serde_json::json!({"type": "llm_call", "model": "m",
            "usage": prompt(40_000), "context_window": 1_000_000, "context_used": 41_802}),
        );
        assert_eq!(
            indicator(Some(&tl), &[], Some(200_000)),
            Some((41_802, Some(1_000_000)))
        );
        // Old-shape call after an exact one does not regress to usage.
        apply(
            &mut tl,
            2,
            serde_json::json!({"type": "llm_call", "model": "m", "usage": prompt(9)}),
        );
        assert_eq!(tl.context_used, Some(41_802));
        // TurnDone.usage is a multi-request total and is ignored for context.
        apply(
            &mut tl,
            3,
            serde_json::json!({"type": "turn_done", "turn_id": "t1",
            "usage": prompt(500_000), "context_used": 45_120}),
        );
        assert_eq!(
            indicator(Some(&tl), &tl.turns, None),
            Some((45_120, Some(1_000_000)))
        );
    }

    #[test]
    fn turn_done_without_context_keeps_the_last_llm_call() {
        let mut tl = Timeline::default();
        apply(
            &mut tl,
            1,
            serde_json::json!({"type": "llm_call", "model": "m",
            "context_used": 30_000, "context_window": 1_048_576}),
        );
        apply(
            &mut tl,
            2,
            serde_json::json!({"type": "turn_done", "turn_id": "t1",
            "usage": prompt(310_000)}),
        );
        assert_eq!(
            indicator(Some(&tl), &tl.turns, None),
            Some((30_000, Some(1_048_576)))
        );
    }

    #[test]
    fn old_daemons_fall_back_to_usage_and_the_table() {
        let mut tl = Timeline::default();
        apply(
            &mut tl,
            1,
            serde_json::json!({"type": "llm_call", "model": "m",
            "usage": prompt(12_000)}),
        );
        assert_eq!(
            indicator(Some(&tl), &tl.turns, Some(200_000)),
            Some((12_000, Some(200_000)))
        );
        let turns = [Arc::new(Turn {
            state: TurnState::Done,
            usage: Some(Usage {
                prompt_tokens: 7_000,
                ..Usage::default()
            }),
            ..Turn::default()
        })];
        assert_eq!(indicator(None, &turns, None), Some((7_000, None)));
        assert_eq!(indicator(None, &[], Some(200_000)), None);
        // A window from events still beats the table when only usage gives the count.
        let mut tl = Timeline::default();
        apply(
            &mut tl,
            1,
            serde_json::json!({"type": "turn_done", "turn_id": "t1",
            "context_window": 1_000_000}),
        );
        assert_eq!(
            indicator(Some(&tl), &turns, Some(200_000)),
            Some((7_000, Some(1_000_000)))
        );
    }

    #[test]
    fn table_guess_below_usage_is_promoted_or_dropped() {
        let turns = |n| {
            [Arc::new(Turn {
                usage: Some(Usage {
                    prompt_tokens: n,
                    ..Usage::default()
                }),
                ..Turn::default()
            })]
        };
        assert_eq!(
            indicator(None, &turns(253_000), Some(CLAUDE_WINDOW)),
            Some((253_000, Some(CLAUDE_1M_WINDOW)))
        );
        assert_eq!(
            indicator(None, &turns(1_200_000), Some(GEMINI_WINDOW)),
            Some((1_200_000, None))
        );
        // A window the daemon reported is never second-guessed.
        let mut tl = Timeline::default();
        apply(
            &mut tl,
            1,
            serde_json::json!({"type": "llm_call", "model": "m",
            "context_used": 250_000, "context_window": 200_000}),
        );
        assert_eq!(
            indicator(Some(&tl), &[], Some(CLAUDE_WINDOW)),
            Some((250_000, Some(200_000)))
        );
    }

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
