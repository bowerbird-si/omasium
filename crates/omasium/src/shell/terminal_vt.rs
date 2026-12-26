//! Production-grade pure-Rust 2D VT100/xterm/DEC/Kitty terminal emulator
//! powering Omasium's embedded Agent terminal tab (`Ctrl+Alt+A`).
//!
//! Capabilities:
//! - True 2D cell grid (`rows × cols`) + 4,000-line scrollback ring + live resize
//! - Alternate screen buffer (`DEC 1049` / `1047` / `47`) with independent cursor state
//! - Synchronized output (`DEC 2026`) double-buffered snapshot so TUI redraws never tear
//! - `DECSTBM` scroll regions (`CSI top ; bottom r`), insert/delete lines & chars, erase ops
//! - 16-color, 256-color, and 24-bit TrueColor SGR (both `;` and `:` sub-parameters) +
//!   bold, dim, italic, underline, strikethrough, inverse, and hidden attributes
//! - Wide CJK/emoji cells (`unicode-width`) & combining grapheme cluster support (`DEC 2027`)
//! - Incremental UTF-8 byte-stream decoding across arbitrary PTY chunk boundaries
//! - OSC `0`/`2` window titles, OSC `8` hyperlinks, OSC `52` clipboard capture
//! - Device queries (`DSR 5n/6n`, `DA1`, `DA2`, `DECRQM`, Kitty keyboard query) via outbox
//! - DEC private modes: `DECCKM` (1), `DECOM` (6), `DECAWM` (7), `DECTCEM` (25),
//!   mouse tracking (`1000`/`1002`/`1003`/`1006`), focus events (`1004`),
//!   bracketed paste (`2004`), synchronized output (`2026`), grapheme clusters (`2027`),
//!   in-band resize (`2048`), and Kitty keyboard protocol push/pop stack
//! - Viewport scrollback offset, full-screen text extraction, and case-insensitive search

use std::collections::VecDeque;
use std::ops::Range;

use gpui::KeyDownEvent;
use unicode_width::UnicodeWidthChar;

/// Maximum primary-screen scrollback lines retained in memory.
pub const MAX_SCROLLBACK_ROWS: usize = 4_000;

/// Maximum OSC payload bytes accepted before aborting a malformed/runaway OSC.
const MAX_OSC_BYTES: usize = 256 * 1024;

/// Maximum Kitty keyboard protocol stack depth per screen.
const MAX_KITTY_STACK: usize = 8;

/// ANSI color value parsed from SGR escape sequences (`\x1b[...m`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnsiColor {
    /// Standard 16-color palette (`0..16` mapped to `theme.ansi`) or xterm 256-color index.
    Indexed(u8),
    /// 24-bit truecolor (`0xRRGGBB`).
    Rgb(u32),
}

/// Per-cell text attributes parsed from ANSI SGR escape sequences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnsiCellStyle {
    pub fg: Option<AnsiColor>,
    pub bg: Option<AnsiColor>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub inverse: bool,
    pub hidden: bool,
}

impl AnsiCellStyle {
    #[must_use]
    pub fn is_plain(self) -> bool {
        self == Self::default()
    }

    pub fn apply_sgr_params(&mut self, params: &str) {
        if params.trim().is_empty() {
            *self = Self::default();
            return;
        }
        let tokens: Vec<&str> = params.split(';').collect();
        let mut i = 0;
        while i < tokens.len() {
            let tok = tokens[i].trim();
            if tok.contains(':') {
                self.apply_colon_sgr_token(tok);
                i += 1;
                continue;
            }
            let code = tok.parse::<u16>().unwrap_or(0);
            match code {
                0 => *self = Self::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                7 => self.inverse = true,
                8 => self.hidden = true,
                9 => self.strikethrough = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.inverse = false,
                28 => self.hidden = false,
                29 => self.strikethrough = false,
                30..=37 => self.fg = Some(AnsiColor::Indexed((code - 30) as u8)),
                38 => {
                    if let Some((color, consumed)) = parse_extended_sgr_tokens(&tokens[i + 1..]) {
                        self.fg = Some(color);
                        i += consumed;
                    }
                }
                39 => self.fg = None,
                40..=47 => self.bg = Some(AnsiColor::Indexed((code - 40) as u8)),
                48 => {
                    if let Some((color, consumed)) = parse_extended_sgr_tokens(&tokens[i + 1..]) {
                        self.bg = Some(color);
                        i += consumed;
                    }
                }
                49 => self.bg = None,
                90..=97 => self.fg = Some(AnsiColor::Indexed((code - 90 + 8) as u8)),
                100..=107 => self.bg = Some(AnsiColor::Indexed((code - 100 + 8) as u8)),
                _ => {}
            }
            i += 1;
        }
    }

    fn apply_colon_sgr_token(&mut self, token: &str) {
        let parts: Vec<&str> = token.split(':').collect();
        let head = parts
            .first()
            .copied()
            .unwrap_or("")
            .parse::<u16>()
            .unwrap_or(0);
        match head {
            4 => {
                // `4:0` disables underline; `4:1..=5` enables underline styles.
                let style = parts
                    .get(1)
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(1);
                self.underline = style != 0;
            }
            38 | 48 => {
                let mode = parts
                    .get(1)
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(0);
                let color = match mode {
                    5 => parts
                        .get(2)
                        .and_then(|s| s.parse::<u16>().ok())
                        .map(|idx| AnsiColor::Indexed(idx.min(255) as u8)),
                    2 => {
                        // ITU T.416 allows either `38:2:r:g:b` (5 parts) or `38:2:cs:r:g:b` (6+ parts).
                        let (r_i, g_i, b_i) = if parts.len() >= 6 {
                            (3, 4, 5)
                        } else {
                            (2, 3, 4)
                        };
                        let r = parts
                            .get(r_i)
                            .and_then(|s| s.parse::<u32>().ok())
                            .unwrap_or(0)
                            .min(255);
                        let g = parts
                            .get(g_i)
                            .and_then(|s| s.parse::<u32>().ok())
                            .unwrap_or(0)
                            .min(255);
                        let b = parts
                            .get(b_i)
                            .and_then(|s| s.parse::<u32>().ok())
                            .unwrap_or(0)
                            .min(255);
                        Some(AnsiColor::Rgb((r << 16) | (g << 8) | b))
                    }
                    _ => None,
                };
                if let Some(c) = color {
                    if head == 38 {
                        self.fg = Some(c);
                    } else {
                        self.bg = Some(c);
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_extended_sgr_tokens(rest: &[&str]) -> Option<(AnsiColor, usize)> {
    let mode = rest.first()?.trim().parse::<u16>().ok()?;
    match mode {
        5 => {
            let idx = rest.get(1)?.trim().parse::<u16>().ok()?.min(255) as u8;
            Some((AnsiColor::Indexed(idx), 2))
        }
        2 => {
            let r = rest.get(1)?.trim().parse::<u32>().ok()?.min(255);
            let g = rest.get(2)?.trim().parse::<u32>().ok()?.min(255);
            let b = rest.get(3)?.trim().parse::<u32>().ok()?.min(255);
            Some((AnsiColor::Rgb((r << 16) | (g << 8) | b), 4))
        }
        _ => None,
    }
}

/// Snapshot of a single rendered terminal row with coalesced byte-range SGR spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledTerminalLine {
    pub text: String,
    pub spans: Vec<(Range<usize>, AnsiCellStyle)>,
    pub hyperlinks: Vec<(Range<usize>, String)>,
}

/// Coalesced render snapshot for GPUI (double-buffered during `DEC 2026` sync output).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalRenderSnapshot {
    pub lines: Vec<StyledTerminalLine>,
    /// Visible `(row, col)` within `lines` if cursor is visible and scrolled to bottom.
    pub cursor: Option<(usize, usize)>,
    pub title: Option<String>,
    pub alt_screen: bool,
    pub scrollback_len: usize,
    pub viewport_offset: usize,
    pub cols: usize,
    pub rows: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cell {
    /// Empty string represents a blank space cell `' '` without heap allocation.
    text: String,
    width: u8,
    continuation: bool,
    style: AnsiCellStyle,
    hyperlink_id: u32,
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank(AnsiCellStyle::default())
    }
}

impl Cell {
    fn blank(style: AnsiCellStyle) -> Self {
        Self {
            text: String::new(),
            width: 1,
            continuation: false,
            style,
            hyperlink_id: 0,
        }
    }

    fn continuation(style: AnsiCellStyle, hyperlink_id: u32) -> Self {
        Self {
            text: String::new(),
            width: 0,
            continuation: true,
            style,
            hyperlink_id,
        }
    }

    fn is_effectively_empty(&self) -> bool {
        !self.continuation
            && (self.text.is_empty() || self.text == " ")
            && self.style.is_plain()
            && self.hyperlink_id == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    cells: Vec<Cell>,
    wrapped: bool,
}

impl Row {
    fn blank(cols: usize, style: AnsiCellStyle) -> Self {
        Self {
            cells: vec![Cell::blank(style); cols],
            wrapped: false,
        }
    }

    fn clear_with(&mut self, style: AnsiCellStyle) {
        for cell in &mut self.cells {
            *cell = Cell::blank(style);
        }
        self.wrapped = false;
    }

    fn resize(&mut self, new_cols: usize, style: AnsiCellStyle) {
        if new_cols > self.cells.len() {
            self.cells.resize(new_cols, Cell::blank(style));
        } else if new_cols < self.cells.len() {
            self.cells.truncate(new_cols);
            // If truncation cut off the trailing continuation half of a wide char, blank the lead.
            if let Some(last) = self.cells.last_mut()
                && last.width == 2
            {
                *last = Cell::blank(last.style);
            }
        }
    }

    fn plain_text(&self) -> String {
        let last_used = self
            .cells
            .iter()
            .rposition(|c| !c.continuation && !(c.text.is_empty() || c.text == " "));
        let Some(end) = last_used else {
            return String::new();
        };
        let mut out = String::with_capacity(end + 1);
        for cell in &self.cells[..=end] {
            if cell.continuation {
                continue;
            }
            if cell.text.is_empty() {
                out.push(' ');
            } else {
                out.push_str(&cell.text);
            }
        }
        out
    }

    fn to_styled(&self, hyperlinks: &[String]) -> StyledTerminalLine {
        let last_used = self.cells.iter().rposition(|c| !c.is_effectively_empty());
        let Some(end) = last_used else {
            return StyledTerminalLine {
                text: String::new(),
                spans: Vec::new(),
                hyperlinks: Vec::new(),
            };
        };

        let mut text = String::with_capacity(end + 1);
        let mut spans: Vec<(Range<usize>, AnsiCellStyle)> = Vec::new();
        let mut links: Vec<(Range<usize>, String)> = Vec::new();

        for cell in &self.cells[..=end] {
            if cell.continuation {
                continue;
            }
            let byte_start = text.len();
            if cell.text.is_empty() {
                text.push(' ');
            } else {
                text.push_str(&cell.text);
            }
            let byte_end = text.len();

            if !cell.style.is_plain() {
                if let Some((prev_range, prev_style)) = spans.last_mut()
                    && *prev_style == cell.style
                    && prev_range.end == byte_start
                {
                    prev_range.end = byte_end;
                } else {
                    spans.push((byte_start..byte_end, cell.style));
                }
            }

            if cell.hyperlink_id > 0
                && let Some(uri) = hyperlinks.get((cell.hyperlink_id - 1) as usize)
            {
                if let Some((prev_range, prev_uri)) = links.last_mut()
                    && prev_uri == uri
                    && prev_range.end == byte_start
                {
                    prev_range.end = byte_end;
                } else {
                    links.push((byte_start..byte_end, uri.clone()));
                }
            }
        }

        StyledTerminalLine {
            text,
            spans,
            hyperlinks: links,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SavedCursor {
    row: usize,
    col: usize,
    pending_wrap: bool,
    style: AnsiCellStyle,
    origin_mode: bool,
    autowrap: bool,
}

#[derive(Clone, Debug)]
struct ScreenBuffer {
    cols: usize,
    rows: usize,
    grid: Vec<Row>,
    scrollback: VecDeque<Row>,
    keep_scrollback: bool,
    cursor_row: usize,
    cursor_col: usize,
    pending_wrap: bool,
    scroll_top: usize,
    scroll_bottom: usize,
    saved_cursor: Option<SavedCursor>,
    tab_stops: Vec<bool>,
    origin_mode: bool,
    autowrap: bool,
    kitty_keyboard_stack: Vec<u8>,
}

impl ScreenBuffer {
    fn new(cols: usize, rows: usize, keep_scrollback: bool) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let grid = (0..rows)
            .map(|_| Row::blank(cols, AnsiCellStyle::default()))
            .collect();
        Self {
            cols,
            rows,
            grid,
            scrollback: VecDeque::new(),
            keep_scrollback,
            cursor_row: 0,
            cursor_col: 0,
            pending_wrap: false,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            saved_cursor: None,
            tab_stops: default_tab_stops(cols),
            origin_mode: false,
            autowrap: true,
            kitty_keyboard_stack: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.grid = (0..self.rows)
            .map(|_| Row::blank(self.cols, AnsiCellStyle::default()))
            .collect();
        self.scrollback.clear();
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.saved_cursor = None;
        self.tab_stops = default_tab_stops(self.cols);
        self.origin_mode = false;
        self.autowrap = true;
        self.kitty_keyboard_stack.clear();
    }

    fn clear_grid(&mut self, style: AnsiCellStyle) {
        for row in &mut self.grid {
            row.clear_with(style);
        }
    }

    fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(2);
        let new_rows = new_rows.max(1);
        if self.cols == new_cols && self.rows == new_rows {
            return;
        }
        let blank_style = AnsiCellStyle::default();
        for row in &mut self.grid {
            row.resize(new_cols, blank_style);
        }
        if new_rows < self.rows {
            // Preserve the bottom-most active rows (including cursor row) by pushing
            // top rows into scrollback when shrinking vertically.
            let drop_count = self.rows - new_rows;
            let max_shift = self.cursor_row.min(drop_count);
            for _ in 0..max_shift {
                let evicted = self.grid.remove(0);
                if self.keep_scrollback {
                    self.push_scrollback(evicted);
                }
            }
            self.cursor_row = self.cursor_row.saturating_sub(max_shift);
            self.grid.truncate(new_rows);
        } else if new_rows > self.rows {
            let extra = new_rows - self.rows;
            for _ in 0..extra {
                self.grid.push(Row::blank(new_cols, blank_style));
            }
        }

        self.cols = new_cols;
        self.rows = new_rows;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.cursor_row = self.cursor_row.min(new_rows - 1);
        self.cursor_col = self.cursor_col.min(new_cols - 1);
        self.pending_wrap = false;
        self.tab_stops = default_tab_stops(new_cols);
    }

    fn push_scrollback(&mut self, row: Row) {
        if !self.keep_scrollback {
            return;
        }
        self.scrollback.push_back(row);
        while self.scrollback.len() > MAX_SCROLLBACK_ROWS {
            self.scrollback.pop_front();
        }
    }

    fn scroll_region_up(&mut self, count: usize, style: AnsiCellStyle) {
        let top = self.scroll_top.min(self.rows.saturating_sub(1));
        let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
        if top > bottom || count == 0 {
            return;
        }
        let region_len = bottom - top + 1;
        let steps = count.min(region_len);
        let full_screen = top == 0 && bottom == self.rows - 1;
        for _ in 0..steps {
            let removed = self.grid.remove(top);
            if full_screen && self.keep_scrollback {
                self.push_scrollback(removed);
            }
            self.grid.insert(bottom, Row::blank(self.cols, style));
        }
    }

    fn scroll_region_down(&mut self, count: usize, style: AnsiCellStyle) {
        let top = self.scroll_top.min(self.rows.saturating_sub(1));
        let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
        if top > bottom || count == 0 {
            return;
        }
        let region_len = bottom - top + 1;
        let steps = count.min(region_len);
        for _ in 0..steps {
            self.grid.remove(bottom);
            self.grid.insert(top, Row::blank(self.cols, style));
        }
    }

    fn line_feed(&mut self, style: AnsiCellStyle) {
        self.pending_wrap = false;
        if self.cursor_row == self.scroll_bottom {
            self.scroll_region_up(1, style);
        } else if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        }
    }

    fn reverse_index(&mut self, style: AnsiCellStyle) {
        self.pending_wrap = false;
        if self.cursor_row == self.scroll_top {
            self.scroll_region_down(1, style);
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
        }
    }

    fn clear_overlapping_wide(&mut self, row: usize, col: usize, style: AnsiCellStyle) {
        if row >= self.rows || col >= self.cols {
            return;
        }
        let cell = &self.grid[row].cells[col];
        if cell.continuation && col > 0 {
            self.grid[row].cells[col - 1] = Cell::blank(style);
            self.grid[row].cells[col] = Cell::blank(style);
        } else if cell.width == 2 && col + 1 < self.cols {
            self.grid[row].cells[col + 1] = Cell::blank(style);
        }
    }

    fn put_char(&mut self, ch: char, style: AnsiCellStyle, hyperlink_id: u32, grapheme_mode: bool) {
        let char_w = ch.width().unwrap_or(0);
        // Zero-width combining mark / variation selector / ZWJ attaches to previous cell.
        if char_w == 0 {
            if grapheme_mode || !ch.is_control() {
                let target_col = if self.pending_wrap {
                    Some(self.cursor_col)
                } else if self.cursor_col > 0 {
                    Some(self.cursor_col - 1)
                } else {
                    None
                };
                if let Some(mut col) = target_col {
                    if self.grid[self.cursor_row].cells[col].continuation && col > 0 {
                        col -= 1;
                    }
                    let cell = &mut self.grid[self.cursor_row].cells[col];
                    if !cell.text.is_empty() && cell.text.len() < 32 {
                        cell.text.push(ch);
                    }
                }
            }
            return;
        }

        let width = char_w.min(2);
        if self.pending_wrap {
            if self.autowrap {
                self.grid[self.cursor_row].wrapped = true;
                self.cursor_col = 0;
                self.line_feed(style);
            } else {
                self.pending_wrap = false;
            }
        }

        // If a 2-column glyph starts on the last column, wrap first when autowrap is enabled.
        if width == 2 && self.cursor_col + 1 >= self.cols {
            if self.autowrap {
                self.clear_overlapping_wide(self.cursor_row, self.cursor_col, style);
                self.grid[self.cursor_row].cells[self.cursor_col] = Cell::blank(style);
                self.grid[self.cursor_row].wrapped = true;
                self.cursor_col = 0;
                self.line_feed(style);
            } else {
                return;
            }
        }

        let row = self.cursor_row;
        let col = self.cursor_col;
        self.clear_overlapping_wide(row, col, style);
        if width == 2 && col + 1 < self.cols {
            self.clear_overlapping_wide(row, col + 1, style);
        }

        let text = if ch == ' ' {
            String::new()
        } else {
            ch.to_string()
        };
        self.grid[row].cells[col] = Cell {
            text,
            width: width as u8,
            continuation: false,
            style,
            hyperlink_id,
        };
        if width == 2 && col + 1 < self.cols {
            self.grid[row].cells[col + 1] = Cell::continuation(style, hyperlink_id);
        }

        if col + width >= self.cols {
            self.cursor_col = self.cols - 1;
            self.pending_wrap = self.autowrap;
        } else {
            self.cursor_col = col + width;
            self.pending_wrap = false;
        }
    }

    fn set_cursor_pos(&mut self, row_1: usize, col_1: usize) {
        let base_row = if self.origin_mode { self.scroll_top } else { 0 };
        let max_row = if self.origin_mode {
            self.scroll_bottom
        } else {
            self.rows.saturating_sub(1)
        };
        self.cursor_row = (base_row + row_1.saturating_sub(1)).min(max_row);
        self.cursor_col = col_1.saturating_sub(1).min(self.cols.saturating_sub(1));
        self.pending_wrap = false;
    }

    fn erase_in_display(&mut self, mode: u16, style: AnsiCellStyle) {
        match mode {
            0 => {
                // Cursor to end of display
                self.erase_in_line(0, style);
                for r in (self.cursor_row + 1)..self.rows {
                    self.grid[r].clear_with(style);
                }
            }
            1 => {
                // Start of display to cursor
                for r in 0..self.cursor_row {
                    self.grid[r].clear_with(style);
                }
                self.erase_in_line(1, style);
            }
            2 => {
                self.clear_grid(style);
            }
            3 => {
                self.scrollback.clear();
                self.clear_grid(style);
            }
            _ => {}
        }
    }

    fn erase_in_line(&mut self, mode: u16, style: AnsiCellStyle) {
        let r = self.cursor_row;
        let c = self.cursor_col;
        match mode {
            0 => {
                self.clear_overlapping_wide(r, c, style);
                for cell in &mut self.grid[r].cells[c..] {
                    *cell = Cell::blank(style);
                }
                self.grid[r].wrapped = false;
            }
            1 => {
                self.clear_overlapping_wide(r, c, style);
                for cell in &mut self.grid[r].cells[..=c.min(self.cols - 1)] {
                    *cell = Cell::blank(style);
                }
            }
            2 => {
                self.grid[r].clear_with(style);
            }
            _ => {}
        }
    }

    fn erase_chars(&mut self, count: usize, style: AnsiCellStyle) {
        let r = self.cursor_row;
        let start = self.cursor_col;
        let end = (start + count.max(1)).min(self.cols);
        for col in start..end {
            self.clear_overlapping_wide(r, col, style);
            self.grid[r].cells[col] = Cell::blank(style);
        }
    }

    fn insert_chars(&mut self, count: usize, style: AnsiCellStyle) {
        let r = self.cursor_row;
        let c = self.cursor_col;
        let n = count.max(1).min(self.cols - c);
        self.clear_overlapping_wide(r, c, style);
        for _ in 0..n {
            self.grid[r].cells.pop();
            self.grid[r].cells.insert(c, Cell::blank(style));
        }
        if let Some(last) = self.grid[r].cells.last_mut()
            && last.width == 2
        {
            *last = Cell::blank(style);
        }
    }

    fn delete_chars(&mut self, count: usize, style: AnsiCellStyle) {
        let r = self.cursor_row;
        let c = self.cursor_col;
        let n = count.max(1).min(self.cols - c);
        self.clear_overlapping_wide(r, c, style);
        if c + n < self.cols {
            self.clear_overlapping_wide(r, c + n, style);
        }
        for _ in 0..n {
            self.grid[r].cells.remove(c);
            self.grid[r].cells.push(Cell::blank(style));
        }
    }

    fn insert_lines(&mut self, count: usize, style: AnsiCellStyle) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        let n = count.max(1).min(self.scroll_bottom - self.cursor_row + 1);
        for _ in 0..n {
            self.grid.remove(self.scroll_bottom);
            self.grid
                .insert(self.cursor_row, Row::blank(self.cols, style));
        }
        self.cursor_col = 0;
        self.pending_wrap = false;
    }

    fn delete_lines(&mut self, count: usize, style: AnsiCellStyle) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        let n = count.max(1).min(self.scroll_bottom - self.cursor_row + 1);
        for _ in 0..n {
            self.grid.remove(self.cursor_row);
            self.grid
                .insert(self.scroll_bottom, Row::blank(self.cols, style));
        }
        self.cursor_col = 0;
        self.pending_wrap = false;
    }
}

fn default_tab_stops(cols: usize) -> Vec<bool> {
    (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
}

/// Mouse reporting mode negotiated by the running TUI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseTrackingMode {
    #[default]
    None,
    X10,
    ButtonEvent,
    AnyEvent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ParserState {
    #[default]
    Ground,
    Esc,
    EscCharset,
    Csi,
    Osc,
    OscEsc,
    Dcs,
    DcsEsc,
}

/// Pure-Rust 2D VT100/xterm/DEC/Kitty terminal emulator.
#[derive(Clone, Debug)]
pub struct TerminalEmulator {
    primary: ScreenBuffer,
    alternate: ScreenBuffer,
    use_alt_screen: bool,
    current_style: AnsiCellStyle,
    active_hyperlink_id: u32,
    hyperlinks: Vec<String>,
    title: Option<String>,
    parser: ParserState,
    csi_buf: String,
    osc_buf: String,
    utf8_pending: Vec<u8>,

    // DEC private modes
    cursor_visible: bool,
    app_cursor_keys: bool,
    bracketed_paste: bool,
    focus_events: bool,
    mouse_mode: MouseTrackingMode,
    sgr_mouse: bool,
    sync_output: bool,
    sync_snapshot: Option<TerminalRenderSnapshot>,
    grapheme_cluster_mode: bool,
    in_band_resize: bool,

    // Scrollback viewport offset (`0` = live bottom, `> 0` = scrolled up lines)
    viewport_offset: usize,

    // Queued terminal responses (DSR/DA/DECRQM/Kitty queries) to write back to PTY
    pending_responses: Vec<Vec<u8>>,
    // Latest OSC 52 clipboard text requested by the child process
    pending_clipboard: Option<String>,
}

impl Default for TerminalEmulator {
    fn default() -> Self {
        Self::new(80, 24)
    }
}

impl TerminalEmulator {
    #[must_use]
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            primary: ScreenBuffer::new(cols, rows, true),
            alternate: ScreenBuffer::new(cols, rows, false),
            use_alt_screen: false,
            current_style: AnsiCellStyle::default(),
            active_hyperlink_id: 0,
            hyperlinks: Vec::new(),
            title: None,
            parser: ParserState::Ground,
            csi_buf: String::new(),
            osc_buf: String::new(),
            utf8_pending: Vec::new(),
            cursor_visible: true,
            app_cursor_keys: false,
            bracketed_paste: false,
            focus_events: false,
            mouse_mode: MouseTrackingMode::None,
            sgr_mouse: false,
            sync_output: false,
            sync_snapshot: None,
            grapheme_cluster_mode: false,
            in_band_resize: false,
            viewport_offset: 0,
            pending_responses: Vec::new(),
            pending_clipboard: None,
        }
    }

    fn active_screen(&self) -> &ScreenBuffer {
        if self.use_alt_screen {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn active_screen_mut(&mut self) -> &mut ScreenBuffer {
        if self.use_alt_screen {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    pub fn clear(&mut self) {
        self.primary.reset();
        self.alternate.reset();
        self.use_alt_screen = false;
        self.current_style = AnsiCellStyle::default();
        self.active_hyperlink_id = 0;
        self.hyperlinks.clear();
        self.parser = ParserState::Ground;
        self.csi_buf.clear();
        self.osc_buf.clear();
        self.utf8_pending.clear();
        self.cursor_visible = true;
        self.app_cursor_keys = false;
        self.bracketed_paste = false;
        self.focus_events = false;
        self.mouse_mode = MouseTrackingMode::None;
        self.sgr_mouse = false;
        self.sync_output = false;
        self.sync_snapshot = None;
        self.in_band_resize = false;
        self.viewport_offset = 0;
        self.pending_responses.clear();
        self.pending_clipboard = None;
    }

    /// Resize both primary and alternate screens; returns optional `DEC 2048`
    /// in-band resize notification bytes when mode 2048 is enabled.
    pub fn resize(
        &mut self,
        new_cols: usize,
        new_rows: usize,
        width_px: u32,
        height_px: u32,
    ) -> Option<Vec<u8>> {
        let new_cols = new_cols.max(2);
        let new_rows = new_rows.max(1);
        let changed = self.primary.cols != new_cols || self.primary.rows != new_rows;
        self.primary.resize(new_cols, new_rows);
        self.alternate.resize(new_cols, new_rows);
        self.clamp_viewport_offset();
        if changed && self.in_band_resize {
            Some(format!("\x1b[48;{new_rows};{new_cols};{height_px};{width_px}t").into_bytes())
        } else {
            None
        }
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn dimensions(&self) -> (usize, usize) {
        (self.primary.cols, self.primary.rows)
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn is_alt_screen(&self) -> bool {
        self.use_alt_screen
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn is_bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn is_focus_events(&self) -> bool {
        self.focus_events
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn is_sync_output(&self) -> bool {
        self.sync_output
    }

    #[must_use]
    pub fn mouse_tracking_mode(&self) -> MouseTrackingMode {
        self.mouse_mode
    }

    #[must_use]
    pub fn kitty_keyboard_flags(&self) -> u8 {
        self.active_screen()
            .kitty_keyboard_stack
            .last()
            .copied()
            .unwrap_or(0)
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Drain any terminal query replies (`DSR`, `DA`, `DECRQM`, Kitty) to send to PTY.
    pub fn drain_responses(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.pending_responses)
    }

    /// Take the latest OSC 52 clipboard text if the child requested a clipboard copy.
    pub fn take_pending_clipboard(&mut self) -> Option<String> {
        self.pending_clipboard.take()
    }

    /// Scroll the scrollback viewport (`positive` scrolls up into history,
    /// `negative` scrolls down toward the live prompt).
    pub fn scroll_viewport(&mut self, delta_lines: isize) {
        if self.use_alt_screen {
            self.viewport_offset = 0;
            return;
        }
        let max_offset = self.primary.scrollback.len();
        if delta_lines >= 0 {
            self.viewport_offset = self
                .viewport_offset
                .saturating_add(delta_lines as usize)
                .min(max_offset);
        } else {
            self.viewport_offset = self
                .viewport_offset
                .saturating_sub(delta_lines.unsigned_abs());
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.viewport_offset = 0;
    }

    fn clamp_viewport_offset(&mut self) {
        if self.use_alt_screen {
            self.viewport_offset = 0;
        } else {
            self.viewport_offset = self.viewport_offset.min(self.primary.scrollback.len());
        }
    }

    /// Feed raw PTY bytes through the incremental UTF-8 decoder and VT parser.
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut combined = Vec::new();
        let input: &[u8] = if self.utf8_pending.is_empty() {
            bytes
        } else {
            combined.extend_from_slice(&self.utf8_pending);
            combined.extend_from_slice(bytes);
            self.utf8_pending.clear();
            &combined
        };

        let mut cursor = 0usize;
        while cursor < input.len() {
            match std::str::from_utf8(&input[cursor..]) {
                Ok(valid) => {
                    for ch in valid.chars() {
                        self.process_char(ch);
                    }
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = &input[cursor..cursor + valid_len];
                        if let Ok(s) = std::str::from_utf8(valid) {
                            for ch in s.chars() {
                                self.process_char(ch);
                            }
                        }
                        cursor += valid_len;
                    }
                    match err.error_len() {
                        None => {
                            // Incomplete trailing multi-byte UTF-8 sequence: hold for next read.
                            self.utf8_pending.extend_from_slice(&input[cursor..]);
                            break;
                        }
                        Some(bad_len) => {
                            self.process_char('\u{FFFD}');
                            cursor += bad_len;
                        }
                    }
                }
            }
        }
        self.clamp_viewport_offset();
    }

    fn process_char(&mut self, ch: char) {
        match self.parser {
            ParserState::Ground => match ch {
                '\x1b' => self.parser = ParserState::Esc,
                '\n' | '\x0b' | '\x0c' => {
                    let style = self.current_style;
                    self.active_screen_mut().line_feed(style);
                }
                '\r' => {
                    let scr = self.active_screen_mut();
                    scr.cursor_col = 0;
                    scr.pending_wrap = false;
                }
                '\x08' => {
                    let scr = self.active_screen_mut();
                    scr.pending_wrap = false;
                    if scr.cursor_col > 0 {
                        scr.cursor_col -= 1;
                    }
                }
                '\t' => {
                    let scr = self.active_screen_mut();
                    scr.pending_wrap = false;
                    let mut next = scr.cursor_col + 1;
                    while next < scr.cols && !scr.tab_stops.get(next).copied().unwrap_or(false) {
                        next += 1;
                    }
                    scr.cursor_col = next.min(scr.cols.saturating_sub(1));
                }
                '\x07' | '\x00' | '\x0e' | '\x0f' => {}
                c if !c.is_control() => {
                    let style = self.current_style;
                    let link = self.active_hyperlink_id;
                    let grapheme_mode = self.grapheme_cluster_mode;
                    self.active_screen_mut()
                        .put_char(c, style, link, grapheme_mode);
                }
                _ => {}
            },
            ParserState::Esc => match ch {
                '[' => {
                    self.csi_buf.clear();
                    self.parser = ParserState::Csi;
                }
                ']' => {
                    self.osc_buf.clear();
                    self.parser = ParserState::Osc;
                }
                'P' => {
                    self.parser = ParserState::Dcs;
                }
                '(' | ')' | '*' | '+' => {
                    self.parser = ParserState::EscCharset;
                }
                '7' => {
                    let style = self.current_style;
                    let scr = self.active_screen_mut();
                    scr.saved_cursor = Some(SavedCursor {
                        row: scr.cursor_row,
                        col: scr.cursor_col,
                        pending_wrap: scr.pending_wrap,
                        style,
                        origin_mode: scr.origin_mode,
                        autowrap: scr.autowrap,
                    });
                    self.parser = ParserState::Ground;
                }
                '8' => {
                    if let Some(saved) = self.active_screen().saved_cursor {
                        let scr = self.active_screen_mut();
                        scr.cursor_row = saved.row.min(scr.rows.saturating_sub(1));
                        scr.cursor_col = saved.col.min(scr.cols.saturating_sub(1));
                        scr.pending_wrap = saved.pending_wrap;
                        scr.origin_mode = saved.origin_mode;
                        scr.autowrap = saved.autowrap;
                        self.current_style = saved.style;
                    }
                    self.parser = ParserState::Ground;
                }
                'D' => {
                    let style = self.current_style;
                    self.active_screen_mut().line_feed(style);
                    self.parser = ParserState::Ground;
                }
                'E' => {
                    let style = self.current_style;
                    let scr = self.active_screen_mut();
                    scr.cursor_col = 0;
                    scr.line_feed(style);
                    self.parser = ParserState::Ground;
                }
                'M' => {
                    let style = self.current_style;
                    self.active_screen_mut().reverse_index(style);
                    self.parser = ParserState::Ground;
                }
                'H' => {
                    let scr = self.active_screen_mut();
                    if let Some(slot) = scr.tab_stops.get_mut(scr.cursor_col) {
                        *slot = true;
                    }
                    self.parser = ParserState::Ground;
                }
                'c' => {
                    self.clear();
                    self.parser = ParserState::Ground;
                }
                _ => {
                    self.parser = ParserState::Ground;
                }
            },
            ParserState::EscCharset => {
                self.parser = ParserState::Ground;
            }
            ParserState::Csi => {
                if ('@'..='~').contains(&ch) {
                    let params = std::mem::take(&mut self.csi_buf);
                    self.dispatch_csi(&params, ch);
                    self.parser = ParserState::Ground;
                } else if self.csi_buf.len() < 128 {
                    self.csi_buf.push(ch);
                }
            }
            ParserState::Osc => match ch {
                '\x07' => {
                    let payload = std::mem::take(&mut self.osc_buf);
                    self.dispatch_osc(&payload);
                    self.parser = ParserState::Ground;
                }
                '\x1b' => {
                    self.parser = ParserState::OscEsc;
                }
                _ => {
                    if self.osc_buf.len() < MAX_OSC_BYTES {
                        self.osc_buf.push(ch);
                    }
                }
            },
            ParserState::OscEsc => {
                if ch == '\\' {
                    let payload = std::mem::take(&mut self.osc_buf);
                    self.dispatch_osc(&payload);
                } else {
                    self.osc_buf.clear();
                }
                self.parser = ParserState::Ground;
            }
            ParserState::Dcs => {
                if ch == '\x1b' {
                    self.parser = ParserState::DcsEsc;
                }
            }
            ParserState::DcsEsc => {
                self.parser = if ch == '\\' {
                    ParserState::Ground
                } else {
                    ParserState::Dcs
                };
            }
        }
    }

    fn dispatch_csi(&mut self, raw_params: &str, final_ch: char) {
        // Handle DEC private modes (`CSI ? ...`) and DECRQM (`CSI ? mode $ p`).
        if let Some(rest) = raw_params.strip_prefix('?') {
            if final_ch == 'p'
                && let Some(mode_str) = rest.strip_suffix('$')
            {
                if let Ok(mode) = mode_str.parse::<u16>() {
                    let status = self.query_dec_private_mode(mode);
                    self.pending_responses
                        .push(format!("\x1b[?{mode};{status}$y").into_bytes());
                }
                return;
            }
            if final_ch == 'u' {
                let flags = self.kitty_keyboard_flags();
                self.pending_responses
                    .push(format!("\x1b[?{flags}u").into_bytes());
                return;
            }
            match final_ch {
                'h' | 'l' => {
                    let enable = final_ch == 'h';
                    for part in rest.split(';') {
                        if let Ok(mode) = part.trim().parse::<u16>() {
                            self.set_dec_private_mode(mode, enable);
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        // Kitty keyboard protocol push/pop (`CSI > flags u`, `CSI < count u`) & DA2 (`CSI > c`).
        if let Some(rest) = raw_params.strip_prefix('>') {
            match final_ch {
                'u' => {
                    let flags = rest.trim().parse::<u8>().unwrap_or(0);
                    let stack = &mut self.active_screen_mut().kitty_keyboard_stack;
                    if stack.len() >= MAX_KITTY_STACK {
                        stack.remove(0);
                    }
                    stack.push(flags);
                }
                'c' => {
                    self.pending_responses.push(b"\x1b[>0;10;1c".to_vec());
                }
                _ => {}
            }
            return;
        }
        if let Some(rest) = raw_params.strip_prefix('<') {
            if final_ch == 'u' {
                let count = rest.trim().parse::<usize>().unwrap_or(1).max(1);
                let stack = &mut self.active_screen_mut().kitty_keyboard_stack;
                let keep = stack.len().saturating_sub(count);
                stack.truncate(keep);
            }
            return;
        }

        let style = self.current_style;
        let param_n = |idx: usize, default: usize| -> usize {
            raw_params
                .split(';')
                .nth(idx)
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(default)
        };
        let param_raw = |idx: usize, default: u16| -> u16 {
            raw_params
                .split(';')
                .nth(idx)
                .and_then(|s| s.trim().parse::<u16>().ok())
                .unwrap_or(default)
        };

        match final_ch {
            'm' => self.current_style.apply_sgr_params(raw_params),
            'A' => {
                let n = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                let top = if scr.cursor_row >= scr.scroll_top {
                    scr.scroll_top
                } else {
                    0
                };
                scr.cursor_row = scr.cursor_row.saturating_sub(n).max(top);
            }
            'B' | 'e' => {
                let n = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                let bottom = if scr.cursor_row <= scr.scroll_bottom {
                    scr.scroll_bottom
                } else {
                    scr.rows - 1
                };
                scr.cursor_row = (scr.cursor_row + n).min(bottom);
            }
            'C' | 'a' => {
                let n = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                scr.cursor_col = (scr.cursor_col + n).min(scr.cols - 1);
            }
            'D' => {
                let n = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                scr.cursor_col = scr.cursor_col.saturating_sub(n);
            }
            'E' => {
                let n = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                scr.cursor_row = (scr.cursor_row + n).min(scr.rows - 1);
                scr.cursor_col = 0;
            }
            'F' => {
                let n = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                scr.cursor_row = scr.cursor_row.saturating_sub(n);
                scr.cursor_col = 0;
            }
            'G' | '`' => {
                let col_1 = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                scr.cursor_col = col_1.saturating_sub(1).min(scr.cols - 1);
            }
            'd' => {
                let row_1 = param_n(0, 1);
                let scr = self.active_screen_mut();
                scr.pending_wrap = false;
                scr.cursor_row = row_1.saturating_sub(1).min(scr.rows - 1);
            }
            'H' | 'f' => {
                let row_1 = param_n(0, 1);
                let col_1 = param_n(1, 1);
                self.active_screen_mut().set_cursor_pos(row_1, col_1);
            }
            'J' => {
                let mode = param_raw(0, 0);
                self.active_screen_mut().erase_in_display(mode, style);
            }
            'K' => {
                let mode = param_raw(0, 0);
                self.active_screen_mut().erase_in_line(mode, style);
            }
            'X' => {
                let n = param_n(0, 1);
                self.active_screen_mut().erase_chars(n, style);
            }
            '@' => {
                let n = param_n(0, 1);
                self.active_screen_mut().insert_chars(n, style);
            }
            'P' => {
                let n = param_n(0, 1);
                self.active_screen_mut().delete_chars(n, style);
            }
            'L' => {
                let n = param_n(0, 1);
                self.active_screen_mut().insert_lines(n, style);
            }
            'M' => {
                let n = param_n(0, 1);
                self.active_screen_mut().delete_lines(n, style);
            }
            'S' => {
                let n = param_n(0, 1);
                self.active_screen_mut().scroll_region_up(n, style);
            }
            'T' => {
                let n = param_n(0, 1);
                self.active_screen_mut().scroll_region_down(n, style);
            }
            'r' => {
                let scr = self.active_screen_mut();
                let top = param_n(0, 1).saturating_sub(1);
                let bottom = param_n(1, scr.rows).saturating_sub(1).min(scr.rows - 1);
                if top < bottom {
                    scr.scroll_top = top;
                    scr.scroll_bottom = bottom;
                } else {
                    scr.scroll_top = 0;
                    scr.scroll_bottom = scr.rows - 1;
                }
                scr.set_cursor_pos(1, 1);
            }
            's' => {
                let scr = self.active_screen_mut();
                scr.saved_cursor = Some(SavedCursor {
                    row: scr.cursor_row,
                    col: scr.cursor_col,
                    pending_wrap: scr.pending_wrap,
                    style,
                    origin_mode: scr.origin_mode,
                    autowrap: scr.autowrap,
                });
            }
            'u' => {
                if let Some(saved) = self.active_screen().saved_cursor {
                    let scr = self.active_screen_mut();
                    scr.cursor_row = saved.row.min(scr.rows - 1);
                    scr.cursor_col = saved.col.min(scr.cols - 1);
                    scr.pending_wrap = saved.pending_wrap;
                    scr.origin_mode = saved.origin_mode;
                    scr.autowrap = saved.autowrap;
                    self.current_style = saved.style;
                }
            }
            'g' => {
                let mode = param_raw(0, 0);
                let scr = self.active_screen_mut();
                match mode {
                    0 => {
                        if let Some(slot) = scr.tab_stops.get_mut(scr.cursor_col) {
                            *slot = false;
                        }
                    }
                    3 => {
                        scr.tab_stops.fill(false);
                    }
                    _ => {}
                }
            }
            'n' => {
                let code = param_raw(0, 0);
                match code {
                    5 => self.pending_responses.push(b"\x1b[0n".to_vec()),
                    6 => {
                        let scr = self.active_screen();
                        let r = scr.cursor_row + 1;
                        let c = scr.cursor_col + 1;
                        self.pending_responses
                            .push(format!("\x1b[{r};{c}R").into_bytes());
                    }
                    _ => {}
                }
            }
            'c' if raw_params.is_empty() || raw_params == "0" => {
                self.pending_responses.push(b"\x1b[?62;22c".to_vec());
            }
            _ => {}
        }
    }

    fn set_dec_private_mode(&mut self, mode: u16, enable: bool) {
        match mode {
            1 => self.app_cursor_keys = enable,
            6 => {
                let scr = self.active_screen_mut();
                scr.origin_mode = enable;
                scr.set_cursor_pos(1, 1);
            }
            7 => self.active_screen_mut().autowrap = enable,
            25 => self.cursor_visible = enable,
            47 | 1047 => {
                if enable && !self.use_alt_screen {
                    self.alternate.clear_grid(AnsiCellStyle::default());
                    self.use_alt_screen = true;
                    self.viewport_offset = 0;
                } else if !enable && self.use_alt_screen {
                    self.use_alt_screen = false;
                }
            }
            1049 => {
                if enable && !self.use_alt_screen {
                    let style = self.current_style;
                    self.primary.saved_cursor = Some(SavedCursor {
                        row: self.primary.cursor_row,
                        col: self.primary.cursor_col,
                        pending_wrap: self.primary.pending_wrap,
                        style,
                        origin_mode: self.primary.origin_mode,
                        autowrap: self.primary.autowrap,
                    });
                    self.alternate.reset();
                    self.use_alt_screen = true;
                    self.viewport_offset = 0;
                } else if !enable && self.use_alt_screen {
                    self.use_alt_screen = false;
                    if let Some(saved) = self.primary.saved_cursor {
                        self.primary.cursor_row = saved.row.min(self.primary.rows - 1);
                        self.primary.cursor_col = saved.col.min(self.primary.cols - 1);
                        self.primary.pending_wrap = saved.pending_wrap;
                        self.primary.origin_mode = saved.origin_mode;
                        self.primary.autowrap = saved.autowrap;
                        self.current_style = saved.style;
                    }
                }
            }
            1000 => {
                self.mouse_mode = if enable {
                    MouseTrackingMode::X10
                } else {
                    MouseTrackingMode::None
                };
            }
            1002 => {
                self.mouse_mode = if enable {
                    MouseTrackingMode::ButtonEvent
                } else {
                    MouseTrackingMode::None
                };
            }
            1003 => {
                self.mouse_mode = if enable {
                    MouseTrackingMode::AnyEvent
                } else {
                    MouseTrackingMode::None
                };
            }
            1004 => self.focus_events = enable,
            1006 => self.sgr_mouse = enable,
            2004 => self.bracketed_paste = enable,
            2026 => {
                if enable && !self.sync_output {
                    self.sync_snapshot = Some(self.build_live_snapshot());
                    self.sync_output = true;
                } else if !enable {
                    self.sync_output = false;
                    self.sync_snapshot = None;
                }
            }
            2027 => self.grapheme_cluster_mode = enable,
            2048 => self.in_band_resize = enable,
            _ => {}
        }
    }

    /// DECRPM status code: `1` = set, `2` = reset, `0` = not recognized.
    fn query_dec_private_mode(&self, mode: u16) -> u8 {
        let on = |flag: bool| if flag { 1 } else { 2 };
        match mode {
            1 => on(self.app_cursor_keys),
            6 => on(self.active_screen().origin_mode),
            7 => on(self.active_screen().autowrap),
            25 => on(self.cursor_visible),
            47 | 1047 | 1049 => on(self.use_alt_screen),
            1000 => on(self.mouse_mode == MouseTrackingMode::X10),
            1002 => on(self.mouse_mode == MouseTrackingMode::ButtonEvent),
            1003 => on(self.mouse_mode == MouseTrackingMode::AnyEvent),
            1004 => on(self.focus_events),
            1006 => on(self.sgr_mouse),
            2004 => on(self.bracketed_paste),
            2026 => on(self.sync_output),
            2027 => on(self.grapheme_cluster_mode),
            2048 => on(self.in_band_resize),
            _ => 0,
        }
    }

    fn dispatch_osc(&mut self, payload: &str) {
        let Some((code_str, rest)) = payload.split_once(';') else {
            return;
        };
        match code_str.trim() {
            "0" | "2" => {
                let cleaned = rest.trim();
                self.title = (!cleaned.is_empty()).then(|| cleaned.to_owned());
            }
            "8" => {
                // `OSC 8 ; params ; uri` — empty URI closes the hyperlink.
                let Some((_, uri)) = rest.split_once(';') else {
                    self.active_hyperlink_id = 0;
                    return;
                };
                let uri = uri.trim();
                if uri.is_empty() {
                    self.active_hyperlink_id = 0;
                } else {
                    if let Some(pos) = self.hyperlinks.iter().position(|u| u == uri) {
                        self.active_hyperlink_id = (pos + 1) as u32;
                    } else if self.hyperlinks.len() < 4096 {
                        self.hyperlinks.push(uri.to_owned());
                        self.active_hyperlink_id = self.hyperlinks.len() as u32;
                    }
                }
            }
            "52" => {
                // `OSC 52 ; selection ; base64-payload`
                let Some((_, data)) = rest.split_once(';') else {
                    return;
                };
                if data != "?"
                    && !data.is_empty()
                    && let Some(decoded) = decode_base64_utf8(data.trim())
                {
                    self.pending_clipboard = Some(decoded);
                }
            }
            _ => {}
        }
    }

    /// Snapshot visible rows (respecting `DEC 2026` synchronized output double-buffering).
    #[must_use]
    pub fn snapshot(&self) -> TerminalRenderSnapshot {
        if self.sync_output
            && let Some(frozen) = &self.sync_snapshot
        {
            return frozen.clone();
        }
        self.build_live_snapshot()
    }

    fn build_live_snapshot(&self) -> TerminalRenderSnapshot {
        let scr = self.active_screen();
        let scrollback_len = if self.use_alt_screen {
            0
        } else {
            scr.scrollback.len()
        };
        let offset = self.viewport_offset.min(scrollback_len);

        let mut lines = Vec::with_capacity(scr.rows);
        if self.use_alt_screen || offset == 0 {
            for row in &scr.grid {
                lines.push(row.to_styled(&self.hyperlinks));
            }
        } else {
            let total = scrollback_len + scr.rows;
            let start = total.saturating_sub(scr.rows + offset);
            for abs_idx in start..(start + scr.rows) {
                let row = if abs_idx < scrollback_len {
                    &scr.scrollback[abs_idx]
                } else {
                    &scr.grid[abs_idx - scrollback_len]
                };
                lines.push(row.to_styled(&self.hyperlinks));
            }
        }

        let cursor =
            (self.cursor_visible && offset == 0).then_some((scr.cursor_row, scr.cursor_col));

        TerminalRenderSnapshot {
            lines,
            cursor,
            title: self.title.clone(),
            alt_screen: self.use_alt_screen,
            scrollback_len,
            viewport_offset: offset,
            cols: scr.cols,
            rows: scr.rows,
        }
    }

    /// Plain-text view of all active lines (scrollback + primary grid, or alt screen),
    /// trimmed of trailing empty rows for compatibility and copy operations.
    #[must_use]
    pub fn plain_lines(&self) -> Vec<String> {
        let scr = self.active_screen();
        let mut out: Vec<String> = Vec::with_capacity(scr.scrollback.len() + scr.rows);
        if !self.use_alt_screen {
            for row in &scr.scrollback {
                out.push(row.plain_text());
            }
        }
        for row in &scr.grid {
            out.push(row.plain_text());
        }
        while out.len() > 1 && out.last().is_some_and(String::is_empty) {
            out.pop();
        }
        out
    }

    /// Active `(row, col)` cursor position within the current screen.
    #[must_use]
    #[allow(dead_code)]
    pub fn cursor_position(&self) -> (usize, usize) {
        let scr = self.active_screen();
        (scr.cursor_row, scr.cursor_col)
    }

    /// Copy the currently visible viewport as clean newline-joined plain text.
    #[must_use]
    pub fn copy_visible_text(&self) -> String {
        let snap = self.snapshot();
        let mut rows: Vec<&str> = snap.lines.iter().map(|l| l.text.trim_end()).collect();
        while rows.len() > 1 && rows.last().is_some_and(|s| s.is_empty()) {
            rows.pop();
        }
        rows.join("\n")
    }

    /// Case-insensitive search across currently visible lines, returning
    /// `(visible_row_idx, byte_range)` matches.
    #[must_use]
    pub fn search_visible(&self, query: &str) -> Vec<(usize, Range<usize>)> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let snap = self.snapshot();
        let mut matches = Vec::new();
        for (row_idx, line) in snap.lines.iter().enumerate() {
            let hay = line.text.to_ascii_lowercase();
            let mut start = 0usize;
            while let Some(pos) = hay[start..].find(&needle) {
                let abs_start = start + pos;
                let abs_end = abs_start + needle.len();
                if line.text.is_char_boundary(abs_start) && line.text.is_char_boundary(abs_end) {
                    matches.push((row_idx, abs_start..abs_end));
                }
                start = abs_end;
            }
        }
        matches
    }

    /// Encode clipboard paste text, wrapping in `DEC 2004` bracketed paste markers
    /// when enabled and stripping embedded `\x1b[201~` so pasted text cannot escape.
    #[must_use]
    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        let sanitized = text.replace("\x1b[201~", "");
        if self.bracketed_paste {
            let mut out = Vec::with_capacity(sanitized.len() + 12);
            out.extend_from_slice(b"\x1b[200~");
            out.extend_from_slice(sanitized.as_bytes());
            out.extend_from_slice(b"\x1b[201~");
            out
        } else {
            sanitized.into_bytes()
        }
    }

    /// Encode `DEC 1004` focus in/out sequences if enabled.
    #[must_use]
    pub fn encode_focus(&self, focused: bool) -> Option<Vec<u8>> {
        self.focus_events.then(|| {
            if focused {
                b"\x1b[I".to_vec()
            } else {
                b"\x1b[O".to_vec()
            }
        })
    }

    /// Encode `DEC 1006` SGR mouse press/release/wheel events when mouse tracking is active.
    #[must_use]
    pub fn encode_sgr_mouse(
        &self,
        button_code: u8,
        col_1: usize,
        row_1: usize,
        pressed: bool,
    ) -> Option<Vec<u8>> {
        if self.mouse_mode == MouseTrackingMode::None || !self.sgr_mouse {
            return None;
        }
        let col = col_1.max(1);
        let row = row_1.max(1);
        let suffix = if pressed { 'M' } else { 'm' };
        Some(format!("\x1b[<{button_code};{col};{row}{suffix}").into_bytes())
    }

    /// Encode a GPUI `KeyDownEvent` honoring `DECCKM` app cursor mode and the
    /// Kitty keyboard protocol stack (`CSI key ; mod u`).
    #[must_use]
    pub fn encode_key_event(&self, event: &KeyDownEvent) -> Option<Vec<u8>> {
        let ks = &event.keystroke;
        if ks.modifiers.platform {
            return None;
        }

        let kitty_flags = self.kitty_keyboard_flags();
        let shift = ks.modifiers.shift;
        let alt = ks.modifiers.alt;
        let ctrl = ks.modifiers.control;
        let xterm_mod = 1 + u8::from(shift) + (u8::from(alt) * 2) + (u8::from(ctrl) * 4);

        match ks.key.as_str() {
            "enter" => {
                if shift || ctrl {
                    if kitty_flags != 0 {
                        return Some(format!("\x1b[13;{xterm_mod}u").into_bytes());
                    }
                    if shift {
                        return Some(b"\x1b[13;2u".to_vec());
                    }
                }
                if alt {
                    return Some(b"\x1b\r".to_vec());
                }
                return Some(b"\r".to_vec());
            }
            "escape" => return Some(vec![0x1b]),
            "backspace" => {
                if alt {
                    return Some(vec![0x1b, 0x7f]);
                }
                if ctrl {
                    return Some(vec![0x08]);
                }
                return Some(vec![0x7f]);
            }
            "tab" => {
                if shift {
                    return Some(b"\x1b[Z".to_vec());
                }
                return Some(b"\t".to_vec());
            }
            "up" | "down" | "right" | "left" => {
                let code = match ks.key.as_str() {
                    "up" => 'A',
                    "down" => 'B',
                    "right" => 'C',
                    _ => 'D',
                };
                if xterm_mod > 1 {
                    return Some(format!("\x1b[1;{xterm_mod}{code}").into_bytes());
                }
                if self.app_cursor_keys {
                    return Some(format!("\x1bO{code}").into_bytes());
                }
                return Some(format!("\x1b[{code}").into_bytes());
            }
            "home" | "end" => {
                let code = if ks.key == "home" { 'H' } else { 'F' };
                if xterm_mod > 1 {
                    return Some(format!("\x1b[1;{xterm_mod}{code}").into_bytes());
                }
                if self.app_cursor_keys {
                    return Some(format!("\x1bO{code}").into_bytes());
                }
                return Some(format!("\x1b[{code}").into_bytes());
            }
            "insert" => return Some(encode_tilde_key(2, xterm_mod)),
            "delete" => return Some(encode_tilde_key(3, xterm_mod)),
            "pageup" => return Some(encode_tilde_key(5, xterm_mod)),
            "pagedown" => return Some(encode_tilde_key(6, xterm_mod)),
            "f1" => return Some(encode_ss3_or_mod('P', xterm_mod)),
            "f2" => return Some(encode_ss3_or_mod('Q', xterm_mod)),
            "f3" => return Some(encode_ss3_or_mod('R', xterm_mod)),
            "f4" => return Some(encode_ss3_or_mod('S', xterm_mod)),
            "f5" => return Some(encode_tilde_key(15, xterm_mod)),
            "f6" => return Some(encode_tilde_key(17, xterm_mod)),
            "f7" => return Some(encode_tilde_key(18, xterm_mod)),
            "f8" => return Some(encode_tilde_key(19, xterm_mod)),
            "f9" => return Some(encode_tilde_key(20, xterm_mod)),
            "f10" => return Some(encode_tilde_key(21, xterm_mod)),
            "f11" => return Some(encode_tilde_key(23, xterm_mod)),
            "f12" => return Some(encode_tilde_key(24, xterm_mod)),
            _ => {}
        }

        if ctrl && !alt {
            let key = ks.key.to_ascii_lowercase();
            if key.len() == 1 {
                let b = key.as_bytes()[0];
                if kitty_flags != 0 && shift {
                    return Some(format!("\x1b[{};{xterm_mod}u", u32::from(b)).into_bytes());
                }
                if !shift {
                    let ctrl_byte = match b {
                        b'a'..=b'z' => Some(b - b'a' + 1),
                        b'[' => Some(0x1b),
                        b'\\' => Some(0x1c),
                        b']' => Some(0x1d),
                        b'^' | b'6' => Some(0x1e),
                        b'_' | b'-' => Some(0x1f),
                        b' ' => Some(0x00),
                        _ => None,
                    };
                    if let Some(cb) = ctrl_byte {
                        return Some(vec![cb]);
                    }
                }
            }
            return None;
        }

        if alt && !ctrl {
            if let Some(text) = ks.key_char.as_deref().filter(|s| !s.is_empty()) {
                let mut out = Vec::with_capacity(1 + text.len());
                out.push(0x1b);
                out.extend_from_slice(text.as_bytes());
                return Some(out);
            }
            if ks.key.len() == 1 {
                let ch = ks.key.as_bytes()[0];
                return Some(vec![0x1b, ch]);
            }
            return None;
        }

        ks.key_char
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.as_bytes().to_vec())
    }
}

fn encode_tilde_key(num: u8, xterm_mod: u8) -> Vec<u8> {
    if xterm_mod > 1 {
        format!("\x1b[{num};{xterm_mod}~").into_bytes()
    } else {
        format!("\x1b[{num}~").into_bytes()
    }
}

fn encode_ss3_or_mod(code: char, xterm_mod: u8) -> Vec<u8> {
    if xterm_mod > 1 {
        format!("\x1b[1;{xterm_mod}{code}").into_bytes()
    } else {
        format!("\x1bO{code}").into_bytes()
    }
}

fn decode_base64_utf8(encoded: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity((encoded.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in encoded.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((buf >> bits) & 0xff) as u8);
        }
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alt_screen_1049_preserves_primary_grid_and_cursor() {
        let mut vt = TerminalEmulator::new(40, 5);
        vt.push_bytes(b"shell prompt\r\nready>");
        assert_eq!(vt.cursor_position(), (1, 6));
        assert!(!vt.is_alt_screen());

        // Enter alternate screen (like vim / Claude Code / htop).
        vt.push_bytes(b"\x1b[?1049h\x1b[2;5HALT TUI");
        assert!(vt.is_alt_screen());
        assert_eq!(vt.snapshot().lines[1].text, "    ALT TUI");

        // Exit alternate screen restores primary screen + cursor.
        vt.push_bytes(b"\x1b[?1049l");
        assert!(!vt.is_alt_screen());
        assert_eq!(vt.cursor_position(), (1, 6));
        assert_eq!(vt.snapshot().lines[0].text, "shell prompt");
        assert_eq!(vt.snapshot().lines[1].text, "ready>");
    }

    #[test]
    fn decstbm_scroll_region_scrolls_only_interior_rows() {
        let mut vt = TerminalEmulator::new(20, 5);
        vt.push_bytes(b"HEADER\r\nrow1\r\nrow2\r\nrow3\r\nFOOTER");
        // Set scroll region to rows 2..4 (1-indexed).
        vt.push_bytes(b"\x1b[2;4r\x1b[4;1H\nNEW_ROW");
        let snap = vt.snapshot();
        assert_eq!(snap.lines[0].text, "HEADER");
        assert_eq!(snap.lines[1].text, "row2");
        assert_eq!(snap.lines[2].text, "row3");
        assert_eq!(snap.lines[3].text, "NEW_ROW");
        assert_eq!(snap.lines[4].text, "FOOTER");
    }

    #[test]
    fn synchronized_output_2026_freezes_snapshot_until_flush() {
        let mut vt = TerminalEmulator::new(30, 3);
        vt.push_bytes(b"frame 1");
        vt.push_bytes(b"\x1b[?2026h\x1b[2J\x1b[1;1Hhalf-drawn");
        assert!(vt.is_sync_output());
        assert_eq!(vt.snapshot().lines[0].text, "frame 1");

        vt.push_bytes(b" complete\x1b[?2026l");
        assert!(!vt.is_sync_output());
        assert_eq!(vt.snapshot().lines[0].text, "half-drawn complete");
    }

    #[test]
    fn sgr_truecolor_colon_and_semicolon_plus_osc_title_links_and_clipboard() {
        let mut vt = TerminalEmulator::new(60, 4);
        vt.push_bytes(
            b"\x1b]2;Omasium Agent\x07\x1b[1;3;9;38:2::12:34:56mStyled\x1b[0m \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\x1b]52;c;aGVsbG8=\x07",
        );
        assert_eq!(vt.title(), Some("Omasium Agent"));
        assert_eq!(vt.take_pending_clipboard().as_deref(), Some("hello"));
        let snap = vt.snapshot();
        assert_eq!(snap.lines[0].text, "Styled link");
        let style = snap.lines[0].spans[0].1;
        assert!(style.bold && style.italic && style.strikethrough);
        assert_eq!(style.fg, Some(AnsiColor::Rgb((12 << 16) | (34 << 8) | 56)));
        assert_eq!(snap.lines[0].hyperlinks.len(), 1);
        assert_eq!(snap.lines[0].hyperlinks[0].1, "https://example.com");
        assert_eq!(
            &snap.lines[0].text[snap.lines[0].hyperlinks[0].0.clone()],
            "link"
        );
    }

    #[test]
    fn wide_chars_split_utf8_and_grapheme_clusters_render_cleanly() {
        let mut vt = TerminalEmulator::new(10, 3);
        vt.push_bytes(b"\x1b[?2027h");
        // Split a 3-byte CJK character '界' (E7 95 8C) across two PTY chunks + combining accent.
        vt.push_bytes(b"e\xcc\x81");
        vt.push_bytes(&[0xe7, 0x95]);
        vt.push_bytes(&[0x8c]);
        let snap = vt.snapshot();
        assert_eq!(snap.lines[0].text, "e\u{0301}界");
        assert_eq!(vt.cursor_position(), (0, 3));
    }

    #[test]
    fn device_queries_kitty_stack_bracketed_paste_and_resize_2048() {
        let mut vt = TerminalEmulator::new(80, 24);
        vt.push_bytes(b"\x1b[3;7H\x1b[6n\x1b[?2026$p\x1b[>1u\x1b[?u\x1b[?2004h\x1b[?2048h\x1b[?1004h\x1b[?1000h\x1b[?1006h");
        let replies = vt.drain_responses();
        assert_eq!(replies[0], b"\x1b[3;7R");
        assert_eq!(replies[1], b"\x1b[?2026;2$y");
        assert_eq!(replies[2], b"\x1b[?1u");
        assert_eq!(vt.kitty_keyboard_flags(), 1);

        // Bracketed paste sanitizes escape breakouts.
        assert_eq!(
            vt.encode_paste("hi\x1b[201~there"),
            b"\x1b[200~hithere\x1b[201~"
        );
        assert_eq!(vt.encode_focus(true), Some(b"\x1b[I".to_vec()));
        assert_eq!(
            vt.encode_sgr_mouse(0, 5, 3, true),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        assert_eq!(
            vt.resize(100, 30, 800, 600),
            Some(b"\x1b[48;30;100;600;800t".to_vec())
        );
    }

    #[test]
    fn scrollback_viewport_and_search_work() {
        let mut vt = TerminalEmulator::new(20, 3);
        vt.push_bytes(b"alpha\r\nbeta\r\ngamma\r\ndelta\r\nepsilon");
        let bottom = vt.snapshot();
        assert_eq!(bottom.scrollback_len, 2);
        assert_eq!(bottom.lines[0].text, "gamma");
        assert_eq!(bottom.lines[2].text, "epsilon");

        vt.scroll_viewport(2);
        let top = vt.snapshot();
        assert_eq!(top.viewport_offset, 2);
        assert!(top.cursor.is_none());
        assert_eq!(top.lines[0].text, "alpha");
        let hits = vt.search_visible("BETA");
        assert_eq!(hits, vec![(1, 0..4)]);
    }
}
