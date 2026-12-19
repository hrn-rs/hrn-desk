//! Unified diff rendering by brightness: added lines bright on a faint lift, removed lines
//! dim, context in between; inside a line keywords lift and comments/strings sink.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Hunk,
    Added,
    Removed,
    Context,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Plain,
    Keyword,
    String,
    Comment,
    Number,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub spans: Vec<(Tok, String)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub added: usize,
    pub removed: usize,
}

const KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "class",
    "const",
    "continue",
    "crate",
    "def",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "fn",
    "for",
    "from",
    "func",
    "function",
    "if",
    "impl",
    "import",
    "in",
    "interface",
    "let",
    "loop",
    "match",
    "mod",
    "mut",
    "None",
    "null",
    "pub",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "Some",
    "super",
    "trait",
    "true",
    "type",
    "unsafe",
    "use",
    "var",
    "where",
    "while",
    "yield",
];

pub fn highlight(code: &str) -> Vec<(Tok, String)> {
    let mut out: Vec<(Tok, String)> = Vec::new();
    let push = |out: &mut Vec<(Tok, String)>, tok: Tok, s: &str| {
        if s.is_empty() {
            return;
        }
        match out.last_mut() {
            Some((t, text)) if *t == tok => text.push_str(s),
            _ => out.push((tok, s.to_owned())),
        }
    };
    let chars: Vec<(usize, char)> = code.char_indices().collect();
    let end_of = |i: usize| chars.get(i).map_or(code.len(), |(b, _)| *b);
    let mut i = 0;
    while i < chars.len() {
        let (start, ch) = chars[i];
        let rest = &code[start..];
        if rest.starts_with("//") || (ch == '#' && rest[1..].starts_with(' ')) {
            push(&mut out, Tok::Comment, rest);
            break;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].1 != ch {
                if chars[j].1 == '\\' {
                    j += 1;
                }
                j += 1;
            }
            let stop = end_of((j + 1).min(chars.len()));
            // Char literals are short ('x', '\n'); anything longer is a Rust lifetime.
            if ch == '\'' && (j >= chars.len() || j - i > 3) {
                push(&mut out, Tok::Plain, &code[start..end_of(i + 1)]);
                i += 1;
                continue;
            }
            push(&mut out, Tok::String, &code[start..stop]);
            i = j + 1;
            continue;
        }
        if ch.is_ascii_digit() {
            let mut j = i;
            while j < chars.len()
                && (chars[j].1.is_ascii_alphanumeric() || chars[j].1 == '.' || chars[j].1 == '_')
            {
                j += 1;
            }
            push(&mut out, Tok::Number, &code[start..end_of(j)]);
            i = j;
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let mut j = i;
            while j < chars.len() && (chars[j].1.is_alphanumeric() || chars[j].1 == '_') {
                j += 1;
            }
            let word = &code[start..end_of(j)];
            let tok = if KEYWORDS.contains(&word) {
                Tok::Keyword
            } else {
                Tok::Plain
            };
            push(&mut out, tok, word);
            i = j;
            continue;
        }
        push(&mut out, Tok::Plain, &code[start..end_of(i + 1)]);
        i += 1;
    }
    out
}

fn hunk_start(header: &str) -> Option<(u32, u32)> {
    let mut parts = header.split_whitespace().skip(1);
    let num = |p: Option<&str>| {
        p?.trim_start_matches(['-', '+'])
            .split(',')
            .next()?
            .parse::<u32>()
            .ok()
    };
    Some((num(parts.next())?, num(parts.next())?))
}

const DIFF_CACHE_MAX_ENTRIES: usize = 512;
const DIFF_CACHE_MAX_BYTES: usize = 1024 * 1024;
const DIFF_CACHE_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const DIFF_CACHE_MAX_LARGE_ENTRIES: usize = 2;
const DIFF_CACHE_MAX_LARGE_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const PREVIEW_FAST_THRESHOLD_BYTES: usize = 32 * 1024;

type ParsedDiff = Arc<(Vec<DiffLine>, DiffStat)>;
pub type ParsedPreview = Arc<(Vec<DiffLine>, usize)>;

struct DiffCacheEntry {
    diff: String,
    parsed: ParsedDiff,
    last_used: u64,
}

#[derive(Default)]
struct DiffCache {
    map: HashMap<(u64, usize), DiffCacheEntry>,
    large: Vec<((u64, usize), DiffCacheEntry)>,
    total_bytes: usize,
    tick: u64,
}

impl DiffCache {
    fn get_or_parse_large(&mut self, diff: &str, key: (u64, usize), tick: u64) -> ParsedDiff {
        if diff.len() > DIFF_CACHE_MAX_LARGE_TOTAL_BYTES {
            return Arc::new(parse(diff));
        }
        if let Some((_, entry)) = self
            .large
            .iter_mut()
            .find(|(k, e)| *k == key && e.diff == diff)
        {
            entry.last_used = tick;
            return Arc::clone(&entry.parsed);
        }
        let parsed = Arc::new(parse(diff));
        self.large.push((
            key,
            DiffCacheEntry {
                diff: diff.to_owned(),
                parsed: Arc::clone(&parsed),
                last_used: tick,
            },
        ));
        let mut total: usize = self.large.iter().map(|(_, e)| e.diff.len()).sum();
        while (self.large.len() > DIFF_CACHE_MAX_LARGE_ENTRIES
            || total > DIFF_CACHE_MAX_LARGE_TOTAL_BYTES)
            && self.large.len() > 1
        {
            let Some((idx, _)) = self
                .large
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, e))| e.last_used)
            else {
                break;
            };
            total = total.saturating_sub(self.large.remove(idx).1.diff.len());
        }
        parsed
    }

    fn get_or_parse(&mut self, diff: &str) -> ParsedDiff {
        let mut hasher = DefaultHasher::new();
        diff.hash(&mut hasher);
        let key = (hasher.finish(), diff.len());
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if diff.len() > DIFF_CACHE_MAX_BYTES {
            return self.get_or_parse_large(diff, key, tick);
        }
        if let Some(entry) = self.map.get_mut(&key)
            && entry.diff == diff
        {
            entry.last_used = tick;
            return Arc::clone(&entry.parsed);
        }
        let parsed = Arc::new(parse(diff));
        let bytes = diff.len();
        if let Some(old) = self.map.insert(
            key,
            DiffCacheEntry {
                diff: diff.to_owned(),
                parsed: Arc::clone(&parsed),
                last_used: tick,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(old.diff.len());
        }
        self.total_bytes += bytes;
        while (self.map.len() > DIFF_CACHE_MAX_ENTRIES
            || self.total_bytes > DIFF_CACHE_MAX_TOTAL_BYTES)
            && self.map.len() > 1
        {
            let Some(victim) = self
                .map
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(removed) = self.map.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.diff.len());
            }
        }
        parsed
    }
}

struct PreviewEntry {
    diff_hash: u64,
    diff_len: usize,
    max_lines: usize,
    prefix: String,
    parsed: ParsedPreview,
    last_used: u64,
}

#[derive(Default)]
struct PreviewCache {
    map: HashMap<(u64, usize, usize), PreviewEntry>,
    tick: u64,
}

impl PreviewCache {
    fn get_or_parse(&mut self, diff: &str, max_lines: usize) -> ParsedPreview {
        let mut hasher = DefaultHasher::new();
        diff.hash(&mut hasher);
        let h = hasher.finish();
        let key = (h, diff.len(), max_lines);
        let prefix_len = diff.len().min(256);
        let prefix_end = diff.floor_char_boundary(prefix_len);
        let prefix = &diff[..prefix_end];
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self.map.get_mut(&key)
            && entry.diff_hash == h
            && entry.diff_len == diff.len()
            && entry.max_lines == max_lines
            && entry.prefix == prefix
        {
            entry.last_used = tick;
            return Arc::clone(&entry.parsed);
        }
        let parsed = Arc::new(parse_preview(diff, max_lines));
        self.map.insert(
            key,
            PreviewEntry {
                diff_hash: h,
                diff_len: diff.len(),
                max_lines,
                prefix: prefix.to_owned(),
                parsed: Arc::clone(&parsed),
                last_used: tick,
            },
        );
        while self.map.len() > DIFF_CACHE_MAX_ENTRIES {
            let Some(victim) = self
                .map
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            self.map.remove(&victim);
        }
        parsed
    }
}

thread_local! {
    static DIFF_CACHE: RefCell<DiffCache> = RefCell::new(DiffCache::default());
    static DIFF_PREVIEW_CACHE: RefCell<PreviewCache> = RefCell::new(PreviewCache::default());
}

/// Memoized diff parse + syntax highlight for hot 180Hz feed renders.
pub fn parse_cached(diff: &str) -> ParsedDiff {
    DIFF_CACHE.with(|cache| cache.borrow_mut().get_or_parse(diff))
}

/// Fast memoized preview parse for collapsed diffs: highlights at most `max_lines` lines
/// and counts the remaining diff lines without syntax-highlighting thousands of hidden lines.
pub fn parse_preview_cached(diff: &str, max_lines: usize) -> ParsedPreview {
    if diff.len() <= PREVIEW_FAST_THRESHOLD_BYTES {
        let full = parse_cached(diff);
        let total = full.0.len();
        let shown = total.min(max_lines);
        return Arc::new((full.0[..shown].to_vec(), total));
    }
    DIFF_PREVIEW_CACHE.with(|cache| cache.borrow_mut().get_or_parse(diff, max_lines))
}

const DIFF_LINE_MAX_CHARS: usize = 320;

fn highlight_diff_line(body: &str) -> Vec<(Tok, String)> {
    let expanded;
    let src = if body.contains('\t') {
        expanded = body.replace('\t', "    ");
        expanded.as_str()
    } else {
        body
    };
    if src.len() <= DIFF_LINE_MAX_CHARS {
        return highlight(src);
    }
    if let Some((cut, _)) = src.char_indices().nth(DIFF_LINE_MAX_CHARS) {
        let mut spans = highlight(&src[..cut]);
        spans.push((Tok::Comment, "\u{2026}".to_owned()));
        spans
    } else {
        highlight(src)
    }
}

fn parse_preview(diff: &str, max_lines: usize) -> (Vec<DiffLine>, usize) {
    let mut lines = Vec::with_capacity(max_lines.min(64));
    let mut total = 0usize;
    let (mut old_no, mut new_no) = (0u32, 0u32);
    for raw in diff.lines() {
        if raw.starts_with("---") || raw.starts_with("+++") || raw.starts_with("diff ") {
            continue;
        }
        total += 1;
        if lines.len() >= max_lines {
            continue;
        }
        if raw.starts_with("@@") {
            if let Some((o, n)) = hunk_start(raw) {
                old_no = o;
                new_no = n;
            }
            lines.push(DiffLine {
                kind: LineKind::Hunk,
                old_no: None,
                new_no: None,
                spans: vec![(Tok::Comment, raw.to_owned())],
            });
            continue;
        }
        let (kind, body) = match raw.chars().next() {
            Some('+') => (LineKind::Added, &raw[1..]),
            Some('-') => (LineKind::Removed, &raw[1..]),
            Some(' ') => (LineKind::Context, &raw[1..]),
            _ => (LineKind::Context, raw),
        };
        let (o, n) = match kind {
            LineKind::Added => {
                new_no += 1;
                (None, Some(new_no - 1))
            }
            LineKind::Removed => {
                old_no += 1;
                (Some(old_no - 1), None)
            }
            _ => {
                old_no += 1;
                new_no += 1;
                (Some(old_no - 1), Some(new_no - 1))
            }
        };
        lines.push(DiffLine {
            kind,
            old_no: o,
            new_no: n,
            spans: highlight_diff_line(body),
        });
    }
    (lines, total)
}

pub fn parse(diff: &str) -> (Vec<DiffLine>, DiffStat) {
    let mut lines = Vec::new();
    let mut stat = DiffStat::default();
    let (mut old_no, mut new_no) = (0u32, 0u32);
    for raw in diff.lines() {
        if raw.starts_with("---") || raw.starts_with("+++") || raw.starts_with("diff ") {
            continue;
        }
        if raw.starts_with("@@") {
            if let Some((o, n)) = hunk_start(raw) {
                old_no = o;
                new_no = n;
            }
            lines.push(DiffLine {
                kind: LineKind::Hunk,
                old_no: None,
                new_no: None,
                spans: vec![(Tok::Comment, raw.to_owned())],
            });
            continue;
        }
        let (kind, body) = match raw.chars().next() {
            Some('+') => (LineKind::Added, &raw[1..]),
            Some('-') => (LineKind::Removed, &raw[1..]),
            Some(' ') => (LineKind::Context, &raw[1..]),
            _ => (LineKind::Context, raw),
        };
        let (o, n) = match kind {
            LineKind::Added => {
                stat.added += 1;
                new_no += 1;
                (None, Some(new_no - 1))
            }
            LineKind::Removed => {
                stat.removed += 1;
                old_no += 1;
                (Some(old_no - 1), None)
            }
            _ => {
                old_no += 1;
                new_no += 1;
                (Some(old_no - 1), Some(new_no - 1))
            }
        };
        lines.push(DiffLine {
            kind,
            old_no: o,
            new_no: n,
            spans: highlight_diff_line(body),
        });
    }
    (lines, stat)
}

/// Text brightness for a token on a line of the given kind.
pub fn level(kind: LineKind, tok: Tok) -> f32 {
    let base: f32 = match kind {
        LineKind::Added => 0.94,
        LineKind::Removed => 0.46,
        LineKind::Context => 0.66,
        LineKind::Hunk => 0.36,
    };
    match tok {
        Tok::Keyword => (base + 0.06).min(1.0),
        Tok::String => base - 0.12,
        Tok::Comment => base - 0.22,
        Tok::Number => base - 0.04,
        Tok::Plain => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunks_with_line_numbers_and_stats() {
        let (lines, stat) = parse("--- a/x\n+++ b/x\n@@ -10,3 +10,4 @@ fn x\n a\n-b\n+c\n+d\n e");
        assert_eq!(
            stat,
            DiffStat {
                added: 2,
                removed: 1
            }
        );
        assert_eq!(lines[0].kind, LineKind::Hunk);
        assert_eq!((lines[1].old_no, lines[1].new_no), (Some(10), Some(10)));
        assert_eq!(lines[2].old_no, Some(11));
        assert_eq!(lines[3].new_no, Some(11));
        assert_eq!((lines[5].old_no, lines[5].new_no), (Some(12), Some(13)));
    }

    #[test]
    fn highlighter_marks_keywords_strings_comments() {
        let spans = highlight("let s = \"hi\"; // note");
        assert_eq!(spans[0], (Tok::Keyword, "let".into()));
        assert!(spans.contains(&(Tok::String, "\"hi\"".into())));
        assert_eq!(spans.last().unwrap(), &(Tok::Comment, "// note".into()));
        let lifetime = highlight("fn f<'a>(x: &'a str)");
        assert!(lifetime.iter().all(|(t, _)| *t != Tok::String));
    }

    #[test]
    fn added_lines_outshine_removed() {
        assert!(level(LineKind::Added, Tok::Plain) > level(LineKind::Context, Tok::Plain));
        assert!(level(LineKind::Context, Tok::Plain) > level(LineKind::Removed, Tok::Plain));
    }

    #[test]
    fn parse_cached_reuses_arc_for_identical_diff() {
        let sample = "@@ -1,2 +1,2 @@\n-let a = 1;\n+let a = 2;";
        let first = parse_cached(sample);
        let second = parse_cached(sample);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.1.added, 1);
        assert_eq!(first.1.removed, 1);
    }

    #[test]
    fn diff_cache_keeps_200_diffs_hot_and_preview_caps_huge_lines() {
        let mut samples = Vec::with_capacity(200);
        for i in 0..200 {
            let d = format!("@@ -1,1 +1,1 @@\n-let x = {i};\n+let x = {};", i + 1);
            samples.push((d.clone(), parse_cached(&d)));
        }
        assert!(Arc::ptr_eq(&samples[0].1, &parse_cached(&samples[0].0)));

        // >32 KB diff with 1,000 lines and a 20 KB minified line hits the fast preview path
        // and caps the rendered minified line instead of passing 20k chars to HarfBuzz.
        let mut huge = String::from("@@ -1,1000 +1,1000 @@\n+");
        huge.extend(std::iter::repeat_n('x', 20_000));
        huge.push('\n');
        for i in 0..1000 {
            huge.push_str(&format!("+let line_{i} = {i}; // padding for threshold\n"));
        }
        assert!(huge.len() > PREVIEW_FAST_THRESHOLD_BYTES);
        let preview = parse_preview_cached(&huge, 14);
        assert_eq!(preview.0.len(), 14);
        assert_eq!(preview.1, 1002);
        let minified_len: usize = preview.0[1]
            .spans
            .iter()
            .map(|(_, s)| s.chars().count())
            .sum();
        assert!(
            minified_len <= DIFF_LINE_MAX_CHARS + 1,
            "minified diff line should be capped, got {minified_len}"
        );
        assert_eq!(
            preview.0[1].spans.last().map(|(_, s)| s.as_str()),
            Some("\u{2026}")
        );
    }

    #[test]
    fn parse_cached_caches_diff_over_1mb_without_evicting_small_diffs() {
        let mut samples = Vec::with_capacity(DIFF_CACHE_MAX_ENTRIES);
        for i in 0..DIFF_CACHE_MAX_ENTRIES {
            let d = format!(
                "@@ -1,1 +1,1 @@\n-let small_keep_{i} = {i};\n+let small_keep_{i} = {};",
                i + 1
            );
            samples.push((d.clone(), parse_cached(&d)));
        }
        let mut big = String::from("@@ -1,1 +1,1 @@\n+");
        big.extend(std::iter::repeat_n('a', 1_200_000));
        assert!(big.len() > DIFF_CACHE_MAX_BYTES);

        let first = parse_cached(&big);
        let second = parse_cached(&big);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&samples[0].1, &parse_cached(&samples[0].0)));
    }

    #[test]
    fn parse_cached_large_diff_detects_late_mutation() {
        let mut base = String::from("@@ -1,1 +1,1 @@\n+");
        base.extend(std::iter::repeat_n('b', 1_200_000));
        assert!(base.len() > DIFF_CACHE_MAX_BYTES);

        let mut mutated = base.clone();
        mutated.pop();
        mutated.push('c');
        assert_eq!(base.len(), mutated.len());

        let first = parse_cached(&base);
        let second = parse_cached(&mutated);
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &parse_cached(&base)));
        assert!(Arc::ptr_eq(&second, &parse_cached(&mutated)));
    }
}
