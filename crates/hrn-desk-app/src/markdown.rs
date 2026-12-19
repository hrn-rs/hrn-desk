//! Markdown for assistant messages: headings, emphasis, inline code, lists, quotes, tables,
//! fenced code with a language badge and copy button, and clickable links and file paths.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Div, ElementId, Font, FontStyle, FontWeight, InteractiveText, SharedString,
    StyledText, TextRun, UnderlineStyle, div, font, px,
};

use crate::select::{Scope, SegKey, Segment, copy_button, highlight_runs, selection_bg};
use crate::theme::{
    W1, W2, W3, W4, W5, code_bg, ink, mono, mono_family, sans as sans_family, tone,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpanStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: SpanStyle,
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Heading(u8, Vec<Span>),
    Para(Vec<Span>),
    Item {
        depth: usize,
        marker: Option<String>,
        spans: Vec<Span>,
    },
    Quote(Vec<Span>),
    Code {
        lang: String,
        text: String,
    },
    Table(Vec<Vec<Vec<Span>>>),
    Rule,
}

const PARSE_CACHE_MAX_ENTRIES: usize = 1024;
const PARSE_CACHE_MAX_TEXT_BYTES: usize = 512 * 1024;
const PARSE_CACHE_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const MESSAGE_CHUNK_WEIGHT: usize = 6;

type ParsedBlocks = Arc<Vec<Block>>;

struct CacheEntry {
    text: String,
    blocks: ParsedBlocks,
    last_used: u64,
}

#[derive(Default)]
struct ParseCache {
    map: HashMap<(u64, usize), CacheEntry>,
    total_bytes: usize,
    tick: u64,
}

impl ParseCache {
    fn get_or_parse(&mut self, text: &str) -> ParsedBlocks {
        if text.len() > PARSE_CACHE_MAX_TEXT_BYTES {
            return Arc::new(parse(text));
        }
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let key = (hasher.finish(), text.len());
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self.map.get_mut(&key)
            && entry.text == text
        {
            entry.last_used = tick;
            return Arc::clone(&entry.blocks);
        }
        let blocks = Arc::new(parse(text));
        let bytes = text.len();
        if let Some(old) = self.map.insert(
            key,
            CacheEntry {
                text: text.to_owned(),
                blocks: Arc::clone(&blocks),
                last_used: tick,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(old.text.len());
        }
        self.total_bytes += bytes;
        while (self.map.len() > PARSE_CACHE_MAX_ENTRIES
            || self.total_bytes > PARSE_CACHE_MAX_TOTAL_BYTES)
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
                self.total_bytes = self.total_bytes.saturating_sub(removed.text.len());
            }
        }
        blocks
    }
}

/// Splits a parsed markdown message into bounded-height chunks so giant assistant replies
/// virtualize cleanly in `ListState` without losing `SegKey` block indices.
pub fn block_chunks(blocks: &[Block]) -> Vec<Range<usize>> {
    if blocks.is_empty() {
        return Vec::new();
    }
    let weight_of = |b: &Block| -> usize {
        match b {
            Block::Code { text, .. } => {
                let lines = text.lines().take(CODE_LINES_SHOWN).count();
                (lines / 8).clamp(2, MESSAGE_CHUNK_WEIGHT)
            }
            Block::Table(rows) => rows.len().clamp(2, MESSAGE_CHUNK_WEIGHT),
            _ => 1,
        }
    };
    let total_weight: usize = blocks.iter().map(weight_of).sum();
    if blocks.len() <= MESSAGE_CHUNK_WEIGHT && total_weight <= MESSAGE_CHUNK_WEIGHT {
        return std::iter::once(0..blocks.len()).collect();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut acc = 0usize;
    for (i, block) in blocks.iter().enumerate() {
        let w = weight_of(block);
        if i > start && acc + w > MESSAGE_CHUNK_WEIGHT {
            chunks.push(start..i);
            start = i;
            acc = 0;
        }
        acc += w;
    }
    if start < blocks.len() {
        chunks.push(start..blocks.len());
    }
    chunks
}

thread_local! {
    static PARSE_CACHE: RefCell<ParseCache> = RefCell::new(ParseCache::default());
}

/// Memoized markdown parse for hot 180Hz feed renders; falls back to uncached parse for huge texts.
pub fn parse_cached(text: &str) -> Arc<Vec<Block>> {
    PARSE_CACHE.with(|cache| cache.borrow_mut().get_or_parse(text))
}

pub fn parse(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let mut lines = text.lines().peekable();
    let flush = |para: &mut Vec<&str>, blocks: &mut Vec<Block>| {
        if !para.is_empty() {
            blocks.push(Block::Para(inline(&para.join("\n"))));
            para.clear();
        }
    };
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        if let Some(fence) = trimmed.strip_prefix("```") {
            flush(&mut para, &mut blocks);
            let lang = fence.trim().to_owned();
            let mut code = Vec::new();
            for next in lines.by_ref() {
                if next.trim_start().starts_with("```") {
                    break;
                }
                code.push(next);
            }
            blocks.push(Block::Code {
                lang,
                text: code.join("\n"),
            });
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut para, &mut blocks);
            continue;
        }
        if let Some(level) = heading_level(trimmed) {
            flush(&mut para, &mut blocks);
            let body = trimmed[level as usize..]
                .trim()
                .trim_end_matches('#')
                .trim();
            blocks.push(Block::Heading(level, inline(body)));
            continue;
        }
        if is_rule(trimmed) {
            flush(&mut para, &mut blocks);
            blocks.push(Block::Rule);
            continue;
        }
        if trimmed.starts_with('|') {
            flush(&mut para, &mut blocks);
            let mut rows = vec![table_row(trimmed)];
            while let Some(next) = lines.peek() {
                let t = next.trim_start();
                if !t.starts_with('|') {
                    break;
                }
                if !is_table_separator(t) {
                    rows.push(table_row(t));
                }
                lines.next();
            }
            blocks.push(Block::Table(rows));
            continue;
        }
        if let Some(body) = trimmed.strip_prefix('>') {
            flush(&mut para, &mut blocks);
            blocks.push(Block::Quote(inline(body.trim_start())));
            continue;
        }
        if let Some((marker, body)) = list_item(trimmed) {
            flush(&mut para, &mut blocks);
            let indent = line.len() - trimmed.len();
            blocks.push(Block::Item {
                depth: (indent / 2).min(4),
                marker,
                spans: inline(body),
            });
            continue;
        }
        // A continuation line of a list item belongs to that item.
        if !para.is_empty() || !matches!(blocks.last(), Some(Block::Item { .. })) || line == trimmed
        {
            para.push(line.trim_end());
        } else if let Some(Block::Item { spans, .. }) = blocks.last_mut() {
            spans.push(plain(" "));
            spans.extend(inline(trimmed));
        }
    }
    flush(&mut para, &mut blocks);
    blocks
}

fn heading_level(line: &str) -> Option<u8> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    ((1..=6).contains(&hashes) && line[hashes..].starts_with(' ')).then_some(hashes as u8)
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3 && (t.chars().all(|c| c == '-') || t.chars().all(|c| c == '*'))
}

fn is_table_separator(line: &str) -> bool {
    line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn table_row(line: &str) -> Vec<Vec<Span>> {
    let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
    inner.split('|').map(|cell| inline(cell.trim())).collect()
}

fn list_item(line: &str) -> Option<(Option<String>, &str)> {
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            return Some((None, rest));
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits) {
        let rest = &line[digits..];
        if let Some(body) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((Some(format!("{}.", &line[..digits])), body));
        }
    }
    None
}

fn plain(text: &str) -> Span {
    Span {
        text: text.to_owned(),
        style: SpanStyle::default(),
        link: None,
    }
}

/// Inline markup: `**bold**`, `*italic*`, `` `code` ``, `[text](url)`, bare URLs and paths.
pub fn inline(text: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut style = SpanStyle::default();
    let mut buf = String::new();
    let push = |spans: &mut Vec<Span>, buf: &mut String, style: SpanStyle| {
        if !buf.is_empty() {
            for (piece, link) in autolink(buf) {
                spans.push(Span {
                    text: piece,
                    style,
                    link,
                });
            }
            buf.clear();
        }
    };
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|x| *x == '`') {
                push(&mut spans, &mut buf, style);
                let code: String = chars[i + 1..i + 1 + end].iter().collect();
                let link = looks_like_path(&code).then(|| code.clone());
                spans.push(Span {
                    text: code,
                    style: SpanStyle {
                        code: true,
                        ..style
                    },
                    link,
                });
                i += end + 2;
                continue;
            }
        } else if c == '*' && next == Some('*') {
            push(&mut spans, &mut buf, style);
            style.bold = !style.bold;
            i += 2;
            continue;
        } else if (c == '*' || c == '_')
            && next.is_some_and(|n| n != ' ')
            && emphasis_closes(&chars, i, c)
        {
            let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
            if !(c == '_' && prev_alnum) {
                push(&mut spans, &mut buf, style);
                style.italic = !style.italic;
                i += 1;
                continue;
            }
        } else if (c == '*' || c == '_') && style.italic && i > 0 && chars[i - 1] != ' ' {
            push(&mut spans, &mut buf, style);
            style.italic = false;
            i += 1;
            continue;
        } else if c == '['
            && let Some((label, url, used)) = md_link(&chars[i..])
        {
            push(&mut spans, &mut buf, style);
            let label_spans = inline(&label);
            for mut span in label_spans {
                span.style.bold |= style.bold;
                span.style.italic |= style.italic;
                span.link = Some(url.clone());
                spans.push(span);
            }
            i += used;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    push(&mut spans, &mut buf, style);
    spans
}

fn emphasis_closes(chars: &[char], at: usize, mark: char) -> bool {
    chars[at + 1..]
        .iter()
        .enumerate()
        .any(|(k, c)| *c == mark && k > 0 && chars[at + k] != ' ')
}

fn md_link(chars: &[char]) -> Option<(String, String, usize)> {
    let close = chars.iter().position(|c| *c == ']')?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = chars[close + 2..].iter().position(|c| *c == ')')? + close + 2;
    let label: String = chars[1..close].iter().collect();
    let url: String = chars[close + 2..end].iter().collect();
    Some((label, url, end + 1))
}

fn looks_like_path(text: &str) -> bool {
    if text.contains(' ') || text.len() < 3 {
        return false;
    }
    let b = text.as_bytes();
    let drive =
        b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    drive || text.starts_with("http://") || text.starts_with("https://")
}

/// Splits plain text around bare URLs and absolute paths.
fn autolink(text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut last = 0;
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        if ch.is_whitespace() || i + ch.len_utf8() == text.len() {
            let end = if ch.is_whitespace() { i } else { text.len() };
            let word = &text[start..end];
            let token = word.trim_end_matches(['.', ',', ';', ')', ':']);
            let token_start = start + (word.len() - word.trim_start_matches('(').len());
            let token = &text[token_start..start + token.len()];
            if looks_like_path(token) {
                if token_start > last {
                    out.push((text[last..token_start].to_owned(), None));
                }
                out.push((token.to_owned(), Some(token.to_owned())));
                last = token_start + token.len();
            }
            start = i + ch.len_utf8();
        }
    }
    if last < text.len() {
        out.push((text[last..].to_owned(), None));
    }
    out
}

const BLOCKED_TARGET_EXTENSIONS: &[&str] = &[
    "exe", "dll", "com", "scr", "pif", "msi", "msp", "msix", "appx", "bat", "cmd", "ps1", "psm1",
    "psd1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "cpl", "msc", "jar", "reg", "inf",
    "lnk", "url", "scf", "sh", "bash", "zsh", "fish", "command", "app", "dmg", "pkg", "deb", "rpm",
    "appimage",
];

#[derive(Debug, PartialEq, Eq)]
enum TargetAction<'a> {
    Url(&'a str),
    LocalPath(&'a str),
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

fn classify_target(target: &str) -> Option<TargetAction<'_>> {
    if target.is_empty() || target.trim() != target || target.chars().any(char::is_control) {
        return None;
    }
    let lower = target.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty()
            || authority.contains('\\')
            || authority.chars().any(char::is_whitespace)
        {
            return None;
        }
        return Some(TargetAction::Url(target));
    }
    // Reject UNC/device prefixes and any non-http(s) URI scheme.
    if target.starts_with("\\\\")
        || target.starts_with("//")
        || target.starts_with("\\/")
        || target.starts_with("/\\")
        || target.contains("://")
    {
        return None;
    }
    if let Some(colon) = target.find(':') {
        let sep = target.find(['/', '\\']).unwrap_or(target.len());
        if colon < sep && !is_windows_drive_path(target) {
            return None;
        }
    }
    let path = strip_line_suffix(target);
    if path.is_empty() || path.ends_with('.') || path.ends_with(' ') {
        return None;
    }
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if file_name.is_empty() || file_name.ends_with('.') || file_name.ends_with(' ') {
        return None;
    }
    if let Some((_, ext)) = file_name.rsplit_once('.')
        && BLOCKED_TARGET_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
    {
        return None;
    }
    Some(TargetAction::LocalPath(path))
}

/// Opens a validated link target: only `http(s)` URLs go to the shell; local paths are revealed.
pub fn open_target(target: &str, cx: &mut App) {
    let Some(action) = classify_target(target) else {
        return;
    };
    match action {
        TargetAction::Url(url) => cx.open_url(url),
        TargetAction::LocalPath(raw) => {
            let path = std::path::Path::new(raw);
            if path.exists() {
                cx.reveal_path(path);
            }
        }
    }
}

fn strip_line_suffix(path: &str) -> &str {
    // `C:\x\y.rs:12:4` keeps the drive colon and drops trailing line and column numbers.
    let mut p = path;
    while let Some((head, tail)) = p.rsplit_once(':') {
        if head.len() > 1 && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            p = head;
        } else {
            break;
        }
    }
    p
}

// ---- rendering ----

const BODY_SIZE: f32 = 14.;
const BODY_LINE: f32 = 23.;

fn sans(weight: FontWeight, italic: bool) -> Font {
    Font {
        weight,
        style: if italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
        ..font(sans_family())
    }
}

/// The text a span list lays out as, which selection offsets index into.
pub fn spans_text(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

fn styled(
    spans: &[Span],
    level: f32,
    weight: FontWeight,
    scope: &Scope,
    key: SegKey,
) -> (StyledText, Vec<Range<usize>>, Vec<String>) {
    let total_len: usize = spans.iter().map(|s| s.text.len()).sum();
    let mut text = String::with_capacity(total_len);
    let mut runs = Vec::with_capacity(spans.len());
    let mut ranges = Vec::new();
    let mut targets = Vec::new();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&span.text);
        let font = if span.style.code {
            font(mono_family())
        } else {
            sans(
                if span.style.bold {
                    FontWeight::SEMIBOLD
                } else {
                    weight
                },
                span.style.italic,
            )
        };
        let color = if span.link.is_some() {
            ink(W1)
        } else if span.style.code || span.style.bold {
            ink(level.max(W1 - 0.02))
        } else {
            ink(level)
        };
        runs.push(TextRun {
            len: span.text.len(),
            font,
            color,
            background_color: span.style.code.then(|| tone(0.07)),
            underline: span.link.as_ref().map(|_| UnderlineStyle {
                thickness: px(1.),
                color: Some(tone(0.28)),
                wavy: false,
            }),
            strikethrough: None,
        });
        if let Some(link) = &span.link {
            ranges.push(start..text.len());
            targets.push(link.clone());
        }
    }
    let runs = if scope.has_selection()
        && let Some(range) = scope.range(key, &text)
    {
        highlight_runs(runs, range, selection_bg())
    } else {
        runs
    };
    (StyledText::new(text).with_runs(runs), ranges, targets)
}

/// Inline spans as one selectable text element; clickable when any span links somewhere.
pub fn render_spans(
    id: ElementId,
    spans: &[Span],
    level: f32,
    weight: FontWeight,
    scope: &Scope,
    key: SegKey,
) -> AnyElement {
    let (text, ranges, targets) = styled(spans, level, weight, scope, key);
    let layout = text.layout().clone();
    let el = if ranges.is_empty() {
        text.into_any_element()
    } else {
        InteractiveText::new(id, text)
            .on_click(ranges, move |ix, _, cx| {
                if let Some(target) = targets.get(ix) {
                    open_target(target, cx);
                }
            })
            .into_any_element()
    };
    scope.wrap(key, layout, false, el).into_any_element()
}

/// What each block of a message gives the copy, keyed like `render` keys its text.
pub fn segments(key: SegKey, text: &str) -> Vec<Segment> {
    let blocks = parse_cached(text);
    let mut out = Vec::new();
    let mut prev_item = false;
    for (bi, block) in blocks.iter().enumerate() {
        let k = key.at(bi, 0);
        let is_item = matches!(block, Block::Item { .. });
        match block {
            Block::Heading(_, spans) | Block::Para(spans) | Block::Quote(spans) => {
                out.push(Segment::new(k, spans_text(spans), "\n\n"));
            }
            Block::Item {
                depth,
                marker,
                spans,
            } => out.push(Segment {
                prefix: format!(
                    "{}{} ",
                    "  ".repeat(*depth),
                    marker.as_deref().unwrap_or("-")
                ),
                ..Segment::new(k, spans_text(spans), if prev_item { "\n" } else { "\n\n" })
            }),
            Block::Code { text, .. } => {
                let shown = code_shown(text);
                out.push(Segment {
                    whole: (shown != *text).then(|| text.clone()),
                    ..Segment::new(k, shown, "\n\n")
                });
            }
            Block::Table(rows) => {
                let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
                for (ri, row) in rows.iter().enumerate() {
                    for ci in 0..columns {
                        let cell = row.get(ci).map(|c| spans_text(c)).unwrap_or_default();
                        let sep = match (ri, ci) {
                            (0, 0) => "\n\n",
                            (_, 0) => "\n",
                            _ => "\t",
                        };
                        out.push(Segment::new(key.at(bi, ri * columns + ci), cell, sep));
                    }
                }
            }
            Block::Rule => {}
        }
        prev_item = is_item;
    }
    out
}

/// Rendered message body. `id` must be unique among the visible rows; `key` is the item's.
#[allow(dead_code)]
pub fn render(id: &str, text: &str, scope: &Scope, key: SegKey) -> AnyElement {
    let blocks = parse_cached(text);
    render_block_range(id, &blocks, 0..blocks.len(), scope, key)
}

/// Renders a contiguous slice `range` of `blocks`, preserving each block's absolute index
/// for `ElementId` and `SegKey` so chunked rows keep identical selection & copy semantics.
pub fn render_block_range(
    id: &str,
    blocks: &[Block],
    range: Range<usize>,
    scope: &Scope,
    key: SegKey,
) -> AnyElement {
    let end = range.end.min(blocks.len());
    let start = range.start.min(end);
    let mut col = div().flex().flex_col().gap(px(10.)).min_w(px(0.));
    let mut list_run: Option<Div> = None;
    for (bi, block) in blocks.iter().enumerate().take(end).skip(start) {
        let bid = |suffix: &str| ElementId::Name(SharedString::from(format!("{id}-{bi}{suffix}")));
        let k = key.at(bi, 0);
        if !matches!(block, Block::Item { .. })
            && let Some(list) = list_run.take()
        {
            col = col.child(list);
        }
        match block {
            Block::Heading(level, spans) => {
                let size = match level {
                    1 => 19.,
                    2 => 16.5,
                    _ => 14.5,
                };
                col = col.child(
                    div()
                        .pt(px(if bi == 0 { 0. } else { 6. }))
                        .text_size(crate::theme::spx(size))
                        .line_height(crate::theme::spx((size * 1.4f32).round()))
                        .child(render_spans(
                            bid(""),
                            spans,
                            W1,
                            FontWeight::SEMIBOLD,
                            scope,
                            k,
                        )),
                );
            }
            Block::Para(spans) => {
                col = col.child(
                    div()
                        .text_size(crate::theme::spx(BODY_SIZE))
                        .line_height(crate::theme::spx(BODY_LINE))
                        .child(render_spans(
                            bid(""),
                            spans,
                            W2,
                            FontWeight::NORMAL,
                            scope,
                            k,
                        )),
                );
            }
            Block::Item {
                depth,
                marker,
                spans,
            } => {
                let list = list_run
                    .take()
                    .unwrap_or_else(|| div().flex().flex_col().gap(px(4.)));
                let bullet = match marker {
                    Some(m) => mono(12., W4).child(m.clone()).into_any_element(),
                    None => div()
                        .mt(px(9.))
                        .size(px(4.5))
                        .rounded_full()
                        .bg(ink(if *depth == 0 { W3 } else { W5 }))
                        .into_any_element(),
                };
                list_run = Some(
                    list.child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(10.))
                            .pl(px(4. + *depth as f32 * 18.))
                            .child(
                                div()
                                    .w(px(if marker.is_some() { 20. } else { 8. }))
                                    .flex_shrink_0()
                                    .flex()
                                    .justify_end()
                                    .pt(px(if marker.is_some() { 2. } else { 0. }))
                                    .child(bullet),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(crate::theme::spx(BODY_SIZE))
                                    .line_height(crate::theme::spx(BODY_LINE))
                                    .child(render_spans(
                                        bid(""),
                                        spans,
                                        W2,
                                        FontWeight::NORMAL,
                                        scope,
                                        k,
                                    )),
                            ),
                    ),
                );
            }
            Block::Quote(spans) => {
                col = col.child(
                    div()
                        .pl(px(14.))
                        .border_l_2()
                        .border_color(tone(0.16))
                        .text_size(crate::theme::spx(BODY_SIZE))
                        .line_height(crate::theme::spx(BODY_LINE))
                        .child(render_spans(
                            bid(""),
                            spans,
                            W3,
                            FontWeight::NORMAL,
                            scope,
                            k,
                        )),
                );
            }
            Block::Code { lang, text } => {
                col = col.child(code_block(&format!("{id}-{bi}-code"), lang, text, scope, k));
            }
            Block::Table(rows) => col = col.child(table(&bid(""), rows, scope, k)),
            Block::Rule => col = col.child(div().h(px(1.)).bg(tone(0.08)).my(px(4.))),
        }
    }
    if let Some(list) = list_run {
        col = col.child(list);
    }
    col.into_any_element()
}

fn table(id: &ElementId, rows: &[Vec<Vec<Span>>], scope: &Scope, key: SegKey) -> Div {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut grid = div()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(tone(0.07))
        .overflow_hidden();
    for (ri, row) in rows.iter().enumerate() {
        let mut line = div()
            .flex()
            .when(ri == 0, |d| d.bg(tone(0.04)))
            .when(ri > 0, |d| d.border_t_1().border_color(tone(0.05)));
        for ci in 0..columns {
            let spans = row.get(ci).map(Vec::as_slice).unwrap_or(&[]);
            line = line.child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .px(px(12.))
                    .py(px(6.))
                    .text_size(crate::theme::spx(13.))
                    .line_height(crate::theme::spx(20.))
                    .child(render_spans(
                        ElementId::Name(SharedString::from(format!("{id}-t{ri}-{ci}"))),
                        spans,
                        if ri == 0 { W1 } else { W2 },
                        if ri == 0 {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        },
                        scope,
                        key.at(key.block, ri * columns + ci),
                    )),
            );
        }
        grid = grid.child(line);
    }
    grid
}

const CODE_LINES_SHOWN: usize = 60;

/// The lines a code block shows; selection offsets index into this text.
fn code_shown(text: &str) -> String {
    text.lines()
        .take(CODE_LINES_SHOWN)
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn code_block(id: &str, lang: &str, text: &str, scope: &Scope, key: SegKey) -> Div {
    let mut shown = String::new();
    let mut total = 0usize;
    for line in text.lines() {
        if total < CODE_LINES_SHOWN {
            if total > 0 {
                shown.push('\n');
            }
            shown.push_str(line);
        }
        total += 1;
    }
    let hidden = total.saturating_sub(CODE_LINES_SHOWN);
    let selected = scope
        .has_selection()
        .then(|| scope.range(key, &shown))
        .flatten();
    let mut body = StyledText::new(shown);
    if let Some(range) = selected {
        body = body.with_highlights([(
            range,
            gpui::HighlightStyle {
                background_color: Some(selection_bg()),
                ..Default::default()
            },
        )]);
    }
    let layout = body.layout().clone();
    div()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(tone(0.07))
        .bg(code_bg())
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(28.))
                .pl(px(12.))
                .pr(px(4.))
                .border_b_1()
                .border_color(tone(0.05))
                .child(mono(10.5, W4).child(if lang.is_empty() {
                    "text".to_owned()
                } else {
                    lang.to_lowercase()
                }))
                .child(copy_button(id.to_owned(), text.to_owned())),
        )
        .child(
            div()
                .px(px(14.))
                .py(px(10.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    mono(12.5, W2)
                        .whitespace_nowrap()
                        .child(scope.wrap(key, layout, true, body)),
                )
                .when(hidden > 0, |d| {
                    d.child(
                        mono(11., W5)
                            .pt(px(4.))
                            .child(format!("{hidden} more lines")),
                    )
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(spans: &[Span]) -> Vec<(&str, bool, bool, bool, Option<&str>)> {
        spans
            .iter()
            .map(|s| {
                (
                    s.text.as_str(),
                    s.style.bold,
                    s.style.italic,
                    s.style.code,
                    s.link.as_deref(),
                )
            })
            .collect()
    }

    #[test]
    fn inline_markup() {
        let spans = inline("**Done:** run `cargo test` and *see* [docs](https://x.dev)");
        assert_eq!(
            texts(&spans),
            vec![
                ("Done:", true, false, false, None),
                (" run ", false, false, false, None),
                ("cargo test", false, false, true, None),
                (" and ", false, false, false, None),
                ("see", false, true, false, None),
                (" ", false, false, false, None),
                ("docs", false, false, false, Some("https://x.dev")),
            ]
        );
        // snake_case words stay plain.
        assert_eq!(texts(&inline("tab_events_w4"))[0].0, "tab_events_w4");
    }

    #[test]
    fn paths_become_links() {
        let spans = inline("open `C:/Users/x/a.rs` or C:\\tmp\\b.txt.");
        let links: Vec<_> = spans.iter().filter_map(|s| s.link.as_deref()).collect();
        assert_eq!(links, vec!["C:/Users/x/a.rs", "C:\\tmp\\b.txt"]);
        assert_eq!(strip_line_suffix("C:\\x\\y.rs:12:4"), "C:\\x\\y.rs");
    }

    #[test]
    fn segments_follow_the_rendered_text() {
        let key = SegKey::item(1, 2, 3);
        let code: String = (0..70).map(|i| format!("line {i}\n")).collect();
        let md = format!(
            "# Title **bold**\n\nSee [docs](https://x.dev) now\n\n- one\n  - two\n\n```sh\n{code}```\n| a | b |\n|---|---|\n| 1 |\n---\n> q"
        );
        let segs = segments(key, &md);
        let view: Vec<(SegKey, &str, &str, &str)> = segs
            .iter()
            .map(|s| (s.key, s.text.as_str(), s.sep, s.prefix.as_str()))
            .collect();
        assert_eq!(view[0], (key.at(0, 0), "Title bold", "\n\n", ""));
        assert_eq!(view[1], (key.at(1, 0), "See docs now", "\n\n", ""));
        assert_eq!(view[2], (key.at(2, 0), "one", "\n\n", "- "));
        assert_eq!(view[3], (key.at(3, 0), "two", "\n", "  - "));
        assert_eq!(segs[4].key, key.at(4, 0));
        assert_eq!(segs[4].text.lines().count(), CODE_LINES_SHOWN);
        assert_eq!(segs[4].whole.as_deref(), Some(code.trim_end()));
        assert_eq!(view[5], (key.at(5, 0), "a", "\n\n", ""));
        assert_eq!(view[6], (key.at(5, 1), "b", "\t", ""));
        assert_eq!(view[7], (key.at(5, 2), "1", "\n", ""));
        assert_eq!(view[8], (key.at(5, 3), "", "\t", ""));
        // the rule has no text; the quote keeps its block index
        assert_eq!(view[9], (key.at(7, 0), "q", "\n\n", ""));
        assert_eq!(segs.len(), 10);

        let all = crate::select::Selection::new(
            crate::select::Caret {
                seg: key,
                offset: 0,
            },
            crate::select::Caret {
                seg: key.at(9, 0),
                offset: 0,
            },
        );
        let copied = crate::select::extract(&segs, &all);
        assert!(copied.starts_with("Title bold\n\nSee docs now\n\n- one\n  - two\n\nline 0\n"));
        assert!(copied.contains("line 69\n\na\tb\n1\t\n\nq"));
        assert!(segments(key, "```\nx\n```")[0].whole.is_none());
    }

    #[test]
    fn blocks() {
        let md = "# Title\n\nIntro line\nsecond\n\n- one\n  - nested\n2. two\n\n```rust\nfn x() {}\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n> quote\n---";
        let blocks = parse(md);
        assert!(matches!(&blocks[0], Block::Heading(1, _)));
        assert!(matches!(&blocks[1], Block::Para(s) if s[0].text == "Intro line\nsecond"));
        assert!(matches!(
            &blocks[2],
            Block::Item {
                depth: 0,
                marker: None,
                ..
            }
        ));
        assert!(matches!(&blocks[3], Block::Item { depth: 1, .. }));
        assert!(matches!(&blocks[4], Block::Item { marker: Some(m), .. } if m == "2."));
        assert!(
            matches!(&blocks[5], Block::Code { lang, text } if lang == "rust" && text == "fn x() {}")
        );
        assert!(matches!(&blocks[6], Block::Table(rows) if rows.len() == 2));
        assert!(matches!(&blocks[7], Block::Quote(_)));
        assert!(matches!(&blocks[8], Block::Rule));
    }

    #[test]
    fn parse_cached_reuses_arc_for_identical_markdown() {
        let md = "# Heading\n\nBody with `code` and **bold**.";
        let first = parse_cached(md);
        let second = parse_cached(md);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.len(), 2);
    }

    #[test]
    fn parse_cache_keeps_550_blocks_hot_with_lru_and_chunks_long_messages() {
        let mut refs = Vec::with_capacity(550);
        for i in 0..550 {
            let md = format!("## Section {i}\n\nParagraph {i} with `code_{i}`.");
            refs.push((md.clone(), parse_cached(&md)));
        }
        // Capacity is 1024 entries (> old 256 limit): block 0 stays cached without thrashing.
        let again = parse_cached(&refs[0].0);
        assert!(Arc::ptr_eq(&refs[0].1, &again));

        // Long 24-block message splits into contiguous bounded chunks covering 0..blocks.len().
        let long_md = (0..24)
            .map(|i| format!("Paragraph {i} describing step {i}."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let parsed = parse_cached(&long_md);
        assert_eq!(parsed.len(), 24);
        let chunks = block_chunks(&parsed);
        assert!(chunks.len() >= 4, "expected chunking, got {:?}", chunks);
        assert_eq!(chunks.first().unwrap().start, 0);
        assert_eq!(chunks.last().unwrap().end, parsed.len());
        for w in chunks.windows(2) {
            assert_eq!(w[0].end, w[1].start);
        }
    }

    #[test]
    fn classify_target_allows_only_safe_http_urls_and_rejects_dangerous_targets() {
        assert_eq!(
            classify_target("http://example.com"),
            Some(TargetAction::Url("http://example.com"))
        );
        assert_eq!(
            classify_target("https://example.com/docs?a=1#top"),
            Some(TargetAction::Url("https://example.com/docs?a=1#top"))
        );
        assert_eq!(
            classify_target("HTTPS://EXAMPLE.COM/path"),
            Some(TargetAction::Url("HTTPS://EXAMPLE.COM/path"))
        );
        assert_eq!(
            classify_target(r"C:\Users\dev\notes.txt"),
            Some(TargetAction::LocalPath(r"C:\Users\dev\notes.txt"))
        );
        assert_eq!(
            classify_target("C:/Users/dev/main.rs:12:4"),
            Some(TargetAction::LocalPath("C:/Users/dev/main.rs"))
        );
        assert_eq!(
            classify_target("/home/user/notes.md"),
            Some(TargetAction::LocalPath("/home/user/notes.md"))
        );

        let rejected = [
            "",
            "   ",
            " https://example.com",
            "https://example.com ",
            "https://example.com\n",
            "https://",
            "https:///path",
            r"https://evil\host",
            "http://bad host/path",
            "file:///C:/Windows/System32/calc.exe",
            "file:C:/foo.txt",
            "FILE:///etc/passwd",
            "ms-msdt:/id",
            "search-ms:query=x",
            "smb://server/share",
            "javascript:alert(1)",
            "javascript:123",
            "data:text/html,<script>",
            r"\\server\share\a.txt",
            "//server/share/a.txt",
            r"\/server\share",
            r"/\server/share",
            r"\\.\pipe\test",
            r"C:\tmp\evil.exe",
            r"C:\tmp\run.BAT",
            r"C:\tmp\run.cmd",
            r"C:\tmp\run.ps1",
            r"C:\tmp\run.vbs",
            r"C:\tmp\run.js",
            r"C:\tmp\link.lnk",
            "/tmp/run.sh",
            "/Applications/Foo.app",
            r"C:\tmp\notes.txt.",
            r"C:\tmp\notes.txt ",
            "C:relative.txt",
        ];
        for target in rejected {
            assert_eq!(
                classify_target(target),
                None,
                "expected target to be rejected: {target:?}"
            );
        }
    }

    #[test]
    fn file_urls_are_not_autolinked() {
        assert!(!looks_like_path("file:///etc/passwd"));
        assert!(!looks_like_path("file:///C:/Windows/System32/calc.exe"));
        let spans = inline("open file:///C:/Windows/System32/calc.exe and https://example.com");
        let links: Vec<_> = spans.iter().filter_map(|s| s.link.as_deref()).collect();
        assert_eq!(links, vec!["https://example.com"]);
    }
}
