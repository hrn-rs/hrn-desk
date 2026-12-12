//! Markdown for assistant messages: headings, emphasis, inline code, lists, quotes, tables,
//! fenced code with a language badge and copy button, and clickable links and file paths.

use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClipboardItem, Div, ElementId, Font, FontStyle, FontWeight, InteractiveText,
    SharedString, StyledText, TextRun, UnderlineStyle, div, font, hsla, px,
};

use crate::theme::{ICONS, MONO, SANS, W1, W2, W3, W4, W5, ink, mono, white};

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
    drive
        || text.starts_with("file://")
        || text.starts_with("http://")
        || text.starts_with("https://")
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

/// Opens a link target: web and file URLs go to the shell, plain paths to their default app.
pub fn open_target(target: &str, cx: &mut App) {
    if target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("file:")
    {
        cx.open_url(target);
        return;
    }
    let path = strip_line_suffix(target);
    let path = std::path::Path::new(path);
    if path.is_dir() {
        cx.reveal_path(path);
    } else if path.exists() {
        cx.open_with_system(path);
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
        ..font(SANS)
    }
}

fn styled(
    spans: &[Span],
    level: f32,
    weight: FontWeight,
) -> (StyledText, Vec<Range<usize>>, Vec<String>) {
    let mut text = String::new();
    let mut runs = Vec::new();
    let mut ranges = Vec::new();
    let mut targets = Vec::new();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&span.text);
        let font = if span.style.code {
            font(MONO)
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
            background_color: span.style.code.then(|| white(0.07)),
            underline: span.link.as_ref().map(|_| UnderlineStyle {
                thickness: px(1.),
                color: Some(white(0.28)),
                wavy: false,
            }),
            strikethrough: None,
        });
        if let Some(link) = &span.link {
            ranges.push(start..text.len());
            targets.push(link.clone());
        }
    }
    (StyledText::new(text).with_runs(runs), ranges, targets)
}

/// Inline spans as one text element; clickable when any span links somewhere.
pub fn render_spans(id: ElementId, spans: &[Span], level: f32, weight: FontWeight) -> AnyElement {
    let (text, ranges, targets) = styled(spans, level, weight);
    if ranges.is_empty() {
        return text.into_any_element();
    }
    InteractiveText::new(id, text)
        .on_click(ranges, move |ix, _, cx| {
            if let Some(target) = targets.get(ix) {
                open_target(target, cx);
            }
        })
        .into_any_element()
}

/// Rendered message body. `id` must be unique among the visible rows.
pub fn render(id: &str, text: &str) -> AnyElement {
    let blocks = parse(text);
    let mut col = div().flex().flex_col().gap(px(10.)).min_w(px(0.));
    let mut list_run: Option<Div> = None;
    for (bi, block) in blocks.into_iter().enumerate() {
        let bid = |suffix: &str| ElementId::Name(SharedString::from(format!("{id}-{bi}{suffix}")));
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
                        .text_size(px(size))
                        .line_height(px((size * 1.4f32).round()))
                        .child(render_spans(bid(""), &spans, W1, FontWeight::SEMIBOLD)),
                );
            }
            Block::Para(spans) => {
                col = col.child(
                    div()
                        .text_size(px(BODY_SIZE))
                        .line_height(px(BODY_LINE))
                        .child(render_spans(bid(""), &spans, W2, FontWeight::NORMAL)),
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
                let bullet = match &marker {
                    Some(m) => mono(12., W4).child(m.clone()).into_any_element(),
                    None => div()
                        .mt(px(9.))
                        .size(px(4.5))
                        .rounded_full()
                        .bg(ink(if depth == 0 { W3 } else { W5 }))
                        .into_any_element(),
                };
                list_run = Some(
                    list.child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(10.))
                            .pl(px(4. + depth as f32 * 18.))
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
                                    .text_size(px(BODY_SIZE))
                                    .line_height(px(BODY_LINE))
                                    .child(render_spans(bid(""), &spans, W2, FontWeight::NORMAL)),
                            ),
                    ),
                );
            }
            Block::Quote(spans) => {
                col = col.child(
                    div()
                        .pl(px(14.))
                        .border_l_2()
                        .border_color(white(0.16))
                        .text_size(px(BODY_SIZE))
                        .line_height(px(BODY_LINE))
                        .child(render_spans(bid(""), &spans, W3, FontWeight::NORMAL)),
                );
            }
            Block::Code { lang, text } => col = col.child(code_block(bid("-code"), &lang, &text)),
            Block::Table(rows) => col = col.child(table(&bid(""), rows)),
            Block::Rule => col = col.child(div().h(px(1.)).bg(white(0.08)).my(px(4.))),
        }
    }
    if let Some(list) = list_run {
        col = col.child(list);
    }
    col.into_any_element()
}

fn table(id: &ElementId, rows: Vec<Vec<Vec<Span>>>) -> Div {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut grid = div()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(white(0.07))
        .overflow_hidden();
    for (ri, row) in rows.into_iter().enumerate() {
        let mut line = div()
            .flex()
            .when(ri == 0, |d| d.bg(white(0.04)))
            .when(ri > 0, |d| d.border_t_1().border_color(white(0.05)));
        for ci in 0..columns {
            let spans = row.get(ci).cloned().unwrap_or_default();
            line = line.child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .px(px(12.))
                    .py(px(6.))
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .child(render_spans(
                        ElementId::Name(SharedString::from(format!("{id}-t{ri}-{ci}"))),
                        &spans,
                        if ri == 0 { W1 } else { W2 },
                        if ri == 0 {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        },
                    )),
            );
        }
        grid = grid.child(line);
    }
    grid
}

const CODE_LINES_SHOWN: usize = 60;

pub fn code_block(id: ElementId, lang: &str, text: &str) -> Div {
    let lines: Vec<&str> = text.lines().collect();
    let hidden = lines.len().saturating_sub(CODE_LINES_SHOWN);
    let copy = text.to_owned();
    div()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(white(0.07))
        .bg(hsla(0., 0., 0., 0.3))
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
                .border_color(white(0.05))
                .child(mono(10.5, W4).child(if lang.is_empty() {
                    "text".to_owned()
                } else {
                    lang.to_lowercase()
                }))
                .child(
                    div()
                        .id(id)
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(8.))
                        .h(px(22.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_color(ink(W4))
                        .hover(|d| d.bg(white(0.07)).text_color(ink(W1)))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                        })
                        .child(
                            div()
                                .font_family(ICONS)
                                .text_size(px(11.))
                                .child("\u{E8C8}"),
                        )
                        .child(div().text_size(px(11.)).child("Copy")),
                ),
        )
        .child(
            div()
                .px(px(14.))
                .py(px(10.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .children(
                    lines
                        .iter()
                        .take(CODE_LINES_SHOWN)
                        .map(|l| mono(12.5, W2).whitespace_nowrap().child((*l).to_owned())),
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
}
