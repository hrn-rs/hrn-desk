//! Ctrl+K ranking. The label carries the match; metadata (driver, workspace, transport, kind)
//! only catches what the label misses, below every label hit.

use crate::desk::PaletteItem;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Exact,
    Prefix,
    WordPrefix,
    Substring,
    Fuzzy,
    Metadata,
}

fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.char_indices()
        .filter(|&(i, c)| {
            c.is_alphanumeric()
                && text[..i]
                    .chars()
                    .next_back()
                    .is_none_or(|p| !p.is_alphanumeric())
        })
        .map(move |(i, _)| (i, &text[i..]))
}

/// Subsequence span, or None when the query is not a subsequence of `hay`.
fn subsequence_span(hay: &str, needle: &str) -> Option<usize> {
    let mut chars = hay.char_indices();
    let mut first = None;
    let mut last = 0;
    for n in needle.chars() {
        let (i, _) = chars.by_ref().find(|(_, c)| *c == n)?;
        first.get_or_insert(i);
        last = i;
    }
    Some(last - first.unwrap_or(0))
}

/// Lower sorts first. `query` is already trimmed and lowercased.
fn score(item: &PaletteItem, query: &str) -> Option<(Tier, usize)> {
    let label = item.label.to_lowercase();
    if label == query {
        return Some((Tier::Exact, 0));
    }
    if label.starts_with(query) {
        return Some((Tier::Prefix, 0));
    }
    if let Some((at, _)) = words(&label).find(|(_, rest)| rest.starts_with(query)) {
        return Some((Tier::WordPrefix, at));
    }
    if let Some(at) = label.find(query) {
        return Some((Tier::Substring, at));
    }
    if let Some(span) = subsequence_span(&label, query) {
        return Some((Tier::Fuzzy, span));
    }
    let meta = format!("{} {}", item.detail, item.kind).to_lowercase();
    meta.find(query).map(|at| (Tier::Metadata, at))
}

pub fn rank(items: Vec<PaletteItem>, query: &str) -> Vec<PaletteItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return items;
    }
    let mut scored: Vec<_> = items
        .into_iter()
        .filter_map(|item| score(&item, &q).map(|s| (s, item)))
        .collect();
    scored.sort_by_key(|(s, _)| *s);
    scored.into_iter().map(|(_, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::PaletteAction;

    fn item(kind: &'static str, label: &str, detail: &str) -> PaletteItem {
        PaletteItem {
            kind,
            label: label.into(),
            detail: detail.into(),
            action: PaletteAction::ToggleBlur,
        }
    }

    fn labels(items: &[PaletteItem], query: &str) -> Vec<String> {
        rank(items.to_vec(), query)
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    fn fixture() -> Vec<PaletteItem> {
        vec![
            item(
                "tab",
                "terraform plan",
                "ops \u{00B7} claude \u{00B7} structured",
            ),
            item(
                "tab",
                "dag scheduler",
                "core \u{00B7} codex \u{00B7} structured",
            ),
            item("tab", "Director", "claude \u{00B7} pty"),
            item("workspace", "core", "main"),
            item("command", "New tab", "Ctrl+T"),
            item("command", "Rename tab", "F2"),
            item("command", "Restart tab", "resume in place"),
            item("command", "Close tab", "terraform plan"),
            item("command", "Rename workspace", "core"),
            item("command", "Toggle blur", "B"),
        ]
    }

    #[test]
    fn re_puts_commands_with_the_prefix_first() {
        let got = labels(&fixture(), "re");
        assert_eq!(got[..3], ["Rename tab", "Restart tab", "Rename workspace"]);
        // Tabs still match, loosely and below: "Director" by substring, the rest by metadata.
        assert_eq!(
            got[3..],
            ["Director", "core", "dag scheduler", "terraform plan"]
        );
    }

    #[test]
    fn tiers_order_exact_prefix_word_substring_fuzzy_metadata() {
        let items = vec![
            item("command", "xcorex", ""),
            item("command", "c o r e", ""),
            item("command", "mid core", ""),
            item("command", "corefile", ""),
            item("command", "core", ""),
            item("tab", "dag scheduler", "core \u{00B7} codex"),
            item("command", "Scorer", ""),
        ];
        assert_eq!(
            labels(&items, "core"),
            [
                "core",
                "corefile",
                "mid core",
                "xcorex",
                "Scorer",
                "c o r e",
                "dag scheduler"
            ]
        );
    }

    #[test]
    fn metadata_only_matches_by_substring_and_query_is_case_insensitive() {
        let items = fixture();
        assert_eq!(labels(&items, "CODEX"), ["dag scheduler"]);
        assert_eq!(labels(&items, "  Toggle BLUR "), ["Toggle blur"]);
        // "cdx" is a subsequence of the driver but not of any label.
        assert!(labels(&items, "cdx").is_empty());
        assert_eq!(labels(&items, "").len(), items.len());
    }

    #[test]
    fn earlier_word_wins_then_build_order() {
        let got = labels(&fixture(), "tab");
        assert_eq!(
            got[..4],
            ["New tab", "Close tab", "Rename tab", "Restart tab"]
        );
        let got = labels(&fixture(), "ren");
        assert_eq!(got, ["Rename tab", "Rename workspace"]);
    }
}
