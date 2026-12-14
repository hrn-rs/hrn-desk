//! Terminal state without any UI: alacritty `Term` fed by a `vte` processor, with a plain
//! snapshot type the element paints from.

use std::sync::{Arc, Mutex};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, Processor};

use crate::palette::{self, Lum};

/// A full grid holds this many lines above the screen, about 38 MB at 160 columns.
pub const SCROLLBACK_LINES: usize = 10_000;

#[derive(Clone, Copy, Debug)]
struct Dims {
    cols: usize,
    rows: usize,
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Collects terminal replies (DA, DSR, OSC queries) that a shell expects back on its input.
#[derive(Clone, Default)]
struct Replies(Arc<Mutex<Vec<u8>>>);

impl EventListener for Replies {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event
            && let Ok(mut buf) = self.0.lock()
        {
            buf.extend_from_slice(text.as_bytes());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellView {
    pub ch: char,
    pub fg: Lum,
    pub bg: Option<Lum>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// Occupies two columns; the next cell is a spacer and is not emitted.
    pub wide: bool,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    pub cols: usize,
    pub rows: Vec<Vec<CellView>>,
    /// `(column, row)` of a visible cursor.
    pub cursor: Option<(usize, usize)>,
    pub display_offset: usize,
}

pub struct TermModel {
    term: Term<Replies>,
    parser: Processor,
    replies: Replies,
    dims: Dims,
}

impl TermModel {
    pub fn new(cols: u16, rows: u16) -> Self {
        let dims = Dims {
            cols: cols.max(2) as usize,
            rows: rows.max(1) as usize,
        };
        let replies = Replies::default();
        let config = Config {
            scrolling_history: SCROLLBACK_LINES,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &dims, replies.clone()),
            parser: Processor::new(),
            replies,
            dims,
        }
    }

    pub const fn cols(&self) -> usize {
        self.dims.cols
    }

    pub const fn rows(&self) -> usize {
        self.dims.rows
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    /// Replies queued by the parser since the last call.
    pub fn take_replies(&mut self) -> Vec<u8> {
        self.replies
            .0
            .lock()
            .map(|mut buf| std::mem::take(&mut *buf))
            .unwrap_or_default()
    }

    /// Returns `true` when the size changed.
    pub fn resize(&mut self, cols: u16, rows: u16) -> bool {
        let dims = Dims {
            cols: cols.max(2) as usize,
            rows: rows.max(1) as usize,
        };
        if dims.cols == self.dims.cols && dims.rows == self.dims.rows {
            return false;
        }
        self.dims = dims;
        self.term.resize(dims);
        true
    }

    pub fn scroll_lines(&mut self, delta: i32) {
        self.term.scroll_display(Scroll::Delta(delta));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn app_cursor(&self) -> bool {
        self.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.mode().contains(TermMode::BRACKETED_PASTE)
    }

    fn grid_point(&self, col: usize, row: usize) -> Point {
        let offset = self.term.grid().display_offset() as i32;
        Point::new(
            Line(row.min(self.dims.rows - 1) as i32 - offset),
            Column(col.min(self.dims.cols - 1)),
        )
    }

    pub fn start_selection(&mut self, col: usize, row: usize, kind: SelectionType) {
        let point = self.grid_point(col, row);
        self.term.selection = Some(Selection::new(kind, point, Side::Left));
    }

    pub fn update_selection(&mut self, col: usize, row: usize) {
        let point = self.grid_point(col, row);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, Side::Right);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    pub fn frame(&self) -> Frame {
        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        let mut rows: Vec<Vec<CellView>> = vec![Vec::with_capacity(self.dims.cols); self.dims.rows];
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset;
            if row < 0 || row as usize >= self.dims.rows {
                continue;
            }
            let cell = indexed.cell;
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let mut fg = palette::resolve(cell.fg, true, content.colors);
            let mut bg = palette::resolve_bg(cell.bg, content.colors);
            if cell.flags.contains(Flags::INVERSE) {
                let back = bg.unwrap_or(palette::BACKGROUND);
                bg = Some(fg);
                fg = back;
            }
            if cell.flags.contains(Flags::DIM) {
                fg = fg.dimmed();
            }
            if cell.flags.contains(Flags::BOLD) {
                fg = fg.brightened();
            }
            let selected = content.selection.is_some_and(|sel| {
                sel.contains_cell(&indexed, content.cursor.point, content.cursor.shape)
            });
            rows[row as usize].push(CellView {
                ch: if cell.flags.contains(Flags::HIDDEN) {
                    ' '
                } else {
                    cell.c
                },
                fg,
                bg,
                bold: cell.flags.contains(Flags::BOLD),
                italic: cell.flags.contains(Flags::ITALIC),
                underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
                strike: cell.flags.contains(Flags::STRIKEOUT),
                wide: cell.flags.contains(Flags::WIDE_CHAR),
                selected,
            });
        }
        let cursor = (content.mode.contains(TermMode::SHOW_CURSOR)
            && content.cursor.shape != CursorShape::Hidden)
            .then(|| {
                let row = content.cursor.point.line.0 + offset;
                (row >= 0 && (row as usize) < self.dims.rows)
                    .then_some((content.cursor.point.column.0, row as usize))
            })
            .flatten();
        Frame {
            cols: self.dims.cols,
            rows,
            cursor,
            display_offset: content.display_offset,
        }
    }

    /// Visible text, one string per row with trailing spaces trimmed.
    pub fn screen_text(&self) -> Vec<String> {
        self.frame()
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|c| c.ch)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_sgr_maps_to_gray_levels_and_flags() {
        let mut t = TermModel::new(20, 3);
        t.feed(b"\x1b[31;1mERR\x1b[0m ok \x1b[7mI\x1b[0m");
        let frame = t.frame();
        let row = &frame.rows[0];
        assert_eq!(t.screen_text()[0], "ERR ok I");
        assert!(row[0].bold);
        assert!(row[0].fg.0 > palette::FOREGROUND.0);
        assert_eq!(row[3].fg, palette::FOREGROUND);
        assert_eq!(row[3].bg, None);
        // Inverse swaps in the default background.
        assert_eq!(row[7].fg, palette::BACKGROUND);
        assert_eq!(row[7].bg, Some(palette::FOREGROUND));
    }

    #[test]
    fn cursor_movement_and_erase() {
        let mut t = TermModel::new(10, 3);
        t.feed(b"hello\r\nworld\x1b[1;1H\x1b[2KX");
        assert_eq!(t.screen_text()[..2], ["X".to_owned(), "world".to_owned()]);
        assert_eq!(t.frame().cursor, Some((1, 0)));
    }

    #[test]
    fn resize_reflows_grid_dimensions() {
        let mut t = TermModel::new(10, 4);
        t.feed(b"0123456789");
        assert!(t.resize(5, 6));
        assert!(!t.resize(5, 6));
        let frame = t.frame();
        assert_eq!((frame.cols, frame.rows.len()), (5, 6));
        assert!(frame.rows.iter().all(|r| r.len() <= 5));
        // The wrapped head moves into scrollback.
        assert_eq!(t.screen_text()[0], "56789");
        t.scroll_lines(1);
        assert_eq!(t.screen_text()[0], "01234");
    }

    #[test]
    fn wide_chars_skip_their_spacer() {
        let mut t = TermModel::new(10, 2);
        t.feed("a中b".as_bytes());
        let row = &t.frame().rows[0];
        assert_eq!(row[1].ch, '中');
        assert!(row[1].wide);
        assert_eq!(row[2].ch, 'b');
    }

    #[test]
    fn device_status_report_is_answered() {
        let mut t = TermModel::new(10, 2);
        t.feed(b"ab\x1b[6n");
        assert_eq!(t.take_replies(), b"\x1b[1;3R");
        assert!(t.take_replies().is_empty());
    }

    #[test]
    fn selection_and_scrollback() {
        let mut t = TermModel::new(12, 2);
        t.feed(b"first\r\nsecond\r\nthird");
        t.start_selection(0, 0, SelectionType::Lines);
        assert_eq!(
            t.selection_text().as_deref().map(str::trim_end),
            Some("second")
        );
        t.clear_selection();
        t.scroll_lines(1);
        assert_eq!(t.frame().display_offset, 1);
        assert_eq!(t.screen_text()[0], "first");
        t.scroll_to_bottom();
        assert_eq!(t.screen_text()[1], "third");
    }
}
