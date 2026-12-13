//! VT100 terminal screen buffer & `stream.open` `socketpair` PTY I/O pane
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§3, 9).
//!
//! Connects directly to a local `AF_UNIX` `socketpair` FD handed off by `owod` `stream.open`
//! (`0%` hub CPU on the data path, strictly zero IP networking for Zone B1 compliance).

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;

use owo_ctl::LayoutRect;

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::render_target::{ColorRgba, RenderScene, SceneQuad, SceneText, TextAlign};
use crate::DisplayMode;

/// Maximum retained scrollback lines in the viewer's local VT100 screen buffer.
pub const MAX_VIEWER_SCROLLBACK_LINES: usize = 4_000;

/// Maximum retained scrollback bytes per terminal session (`CHARTER.md` §10 item 6: `4 MiB`).
pub const MAX_VIEWER_SCROLLBACK_BYTES: usize = 4 * 1024 * 1024;

/// Errors returned by VT100 terminal screen or `socketpair` stream operations.
#[derive(Debug)]
pub enum TerminalError {
    Io(io::Error),
    NotAttached,
    InvalidDimensions { cols: u16, rows: u16 },
}

impl fmt::Display for TerminalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "terminal stream i/o error: {err}"),
            Self::NotAttached => write!(f, "no stream.open socketpair attached to terminal"),
            Self::InvalidDimensions { cols, rows } => {
                write!(f, "invalid terminal grid dimensions {cols}x{rows}")
            }
        }
    }
}

impl Error for TerminalError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for TerminalError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// ANSI 16-color, xterm 256-color, or 24-bit truecolor terminal color specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalColor {
    /// Standard 16-color (`0..=15`) or xterm 256-color palette index (`0..=255`).
    Indexed(u8),
    /// 24-bit truecolor RGB (`38;2;R;G;B` / `48;2;R;G;B`).
    Rgb(u8, u8, u8),
}

/// Telemetry values displayed in the Variant `#16` `#v16Telemetry` strip.
///
/// Missing `ctx_pct`, `five_h_pct`, and `seven_d_pct` are silently omitted per Pillar 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TelemetryStripData {
    pub ctx_pct: Option<u8>,
    pub five_h_pct: Option<u8>,
    pub seven_d_pct: Option<u8>,
    pub cpu_pct: u8,
    pub ram_pct: u8,
    pub ssd_pct: u8,
    pub link_offline: bool,
}

/// Single character cell inside the VT100 terminal grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: Option<TerminalColor>,
    pub bg: Option<TerminalColor>,
    pub bold: bool,
    pub inverse: bool,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: None,
            bg: None,
            bold: false,
            inverse: false,
        }
    }
}

/// Structured PTY resize request ready for `service.call("ptyd", "session_resize", ...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeRequest {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParserState {
    Ground,
    Escape,
    Csi {
        params: String,
        overflowed: bool,
    },
    Osc {
        buf: String,
        esc_seen: bool,
        overflowed: bool,
    },
}

/// Pure incremental VT100 / ANSI screen grid + bounded scrollback buffer.
#[derive(Debug, Clone)]
pub struct Vt100Screen {
    cols: u16,
    rows: u16,
    cells: Vec<Vec<TerminalCell>>,
    scrollback: VecDeque<String>,
    scrollback_cells: VecDeque<Vec<TerminalCell>>,
    scrollback_bytes: usize,
    scroll_offset: usize,
    cursor_row: u16,
    cursor_col: u16,
    saved_cursor: (u16, u16),
    active_fg: Option<TerminalColor>,
    active_bg: Option<TerminalColor>,
    active_bold: bool,
    active_inverse: bool,
    title: Option<String>,
    bell_count: u64,
    parser: ParserState,
    utf8_pending: Vec<u8>,
}

impl Vt100Screen {
    /// Creates an infallible default `80x24` VT100 screen grid.
    #[must_use]
    pub fn default_80x24() -> Self {
        Self {
            cols: 80,
            rows: 24,
            cells: vec![vec![TerminalCell::default(); 80]; 24],
            scrollback: VecDeque::new(),
            scrollback_cells: VecDeque::new(),
            scrollback_bytes: 0,
            scroll_offset: 0,
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            active_fg: None,
            active_bg: None,
            active_bold: false,
            active_inverse: false,
            title: None,
            bell_count: 0,
            parser: ParserState::Ground,
            utf8_pending: Vec::new(),
        }
    }

    /// Creates a blank VT100 screen grid (`cols >= 1`, `rows >= 1`).
    pub fn new(cols: u16, rows: u16) -> Result<Self, TerminalError> {
        if cols == 0 || rows == 0 {
            return Err(TerminalError::InvalidDimensions { cols, rows });
        }
        Ok(Self {
            cols,
            rows,
            cells: vec![vec![TerminalCell::default(); usize::from(cols)]; usize::from(rows)],
            scrollback: VecDeque::new(),
            scrollback_cells: VecDeque::new(),
            scrollback_bytes: 0,
            scroll_offset: 0,
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            active_fg: None,
            active_bg: None,
            active_bold: false,
            active_inverse: false,
            title: None,
            bell_count: 0,
            parser: ParserState::Ground,
            utf8_pending: Vec::new(),
        })
    }

    #[must_use]
    pub const fn cols(&self) -> u16 {
        self.cols
    }

    #[must_use]
    pub const fn rows(&self) -> u16 {
        self.rows
    }

    #[must_use]
    pub const fn cursor(&self) -> (u16, u16) {
        (self.cursor_row, self.cursor_col)
    }

    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    #[must_use]
    pub const fn bell_count(&self) -> u64 {
        self.bell_count
    }

    #[must_use]
    pub fn scrollback(&self) -> &VecDeque<String> {
        &self.scrollback
    }

    /// Approximate retained scrollback memory footprint in bytes (capped at `MAX_VIEWER_SCROLLBACK_BYTES`).
    #[must_use]
    pub const fn scrollback_bytes(&self) -> usize {
        self.scrollback_bytes
    }

    /// Current scrollback viewport offset (`0` = pinned to live bottom, `> 0` = scrolled up).
    #[must_use]
    pub const fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    /// Scrolls the viewport up (`delta > 0`) into scrollback or down (`delta < 0`) toward live bottom.
    pub fn scroll_lines(&mut self, delta: isize) {
        let max_offset = self.scrollback_cells.len();
        if delta >= 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(delta as usize)
                .min(max_offset);
        } else {
            self.scroll_offset = self.scroll_offset.saturating_sub(delta.unsigned_abs());
        }
    }

    /// Pins the terminal viewport back to the live bottom (`scroll_offset = 0`).
    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
    }

    /// Zero-allocation slice lookup for visible row `row_idx` (`0..self.rows`) at the current `scroll_offset`.
    #[must_use]
    pub fn viewport_row(&self, row_idx: usize) -> Option<&[TerminalCell]> {
        if row_idx >= usize::from(self.rows) {
            return None;
        }
        let total_sb = self.scrollback_cells.len();
        let offset = self.scroll_offset.min(total_sb);
        let abs_idx = (total_sb - offset) + row_idx;
        if abs_idx < total_sb {
            self.scrollback_cells.get(abs_idx).map(Vec::as_slice)
        } else {
            self.cells.get(abs_idx - total_sb).map(Vec::as_slice)
        }
    }

    /// Returns the `rows` visible grid rows accounting for `scroll_offset`, normalized to `cols`.
    #[must_use]
    pub fn visible_viewport_rows(&self) -> Vec<Vec<TerminalCell>> {
        let cols = usize::from(self.cols);
        let rows = usize::from(self.rows);
        let mut out = Vec::with_capacity(rows);

        for i in 0..rows {
            let mut row = vec![TerminalCell::default(); cols];
            if let Some(cells) = self.viewport_row(i) {
                for (c, cell) in cells.iter().take(cols).enumerate() {
                    row[c] = *cell;
                }
            }
            out.push(row);
        }

        out
    }

    #[must_use]
    pub fn line_text(&self, row: u16) -> Option<String> {
        let cells = self.cells.get(usize::from(row))?;
        let raw: String = cells.iter().map(|c| c.ch).collect();
        Some(raw.trim_end().to_owned())
    }

    /// Returns visible screen lines with trailing spaces preserved up to the cursor on the active line.
    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        self.cells
            .iter()
            .enumerate()
            .map(|(row_idx, row)| {
                let raw: String = row.iter().map(|c| c.ch).collect();
                if row_idx == usize::from(self.cursor_row) {
                    let trimmed = raw.trim_end();
                    let min_len = usize::from(self.cursor_col).min(row.len());
                    if trimmed.chars().count() >= min_len {
                        trimmed.to_owned()
                    } else {
                        row.iter().take(min_len).map(|c| c.ch).collect()
                    }
                } else {
                    raw.trim_end().to_owned()
                }
            })
            .collect()
    }

    /// Resizes the VT100 grid, preserving existing cell contents and clamping the cursor.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
        if cols == 0 || rows == 0 {
            return Err(TerminalError::InvalidDimensions { cols, rows });
        }
        let new_cols = usize::from(cols);
        let new_rows = usize::from(rows);
        let mut next = vec![vec![TerminalCell::default(); new_cols]; new_rows];
        for (r, old_row) in self.cells.iter().take(new_rows).enumerate() {
            for (c, cell) in old_row.iter().take(new_cols).enumerate() {
                next[r][c] = *cell;
            }
        }
        self.cols = cols;
        self.rows = rows;
        self.cells = next;
        self.cursor_row = self.cursor_row.min(rows.saturating_sub(1));
        self.cursor_col = self.cursor_col.min(cols.saturating_sub(1));
        self.saved_cursor = (
            self.saved_cursor.0.min(rows.saturating_sub(1)),
            self.saved_cursor.1.min(cols.saturating_sub(1)),
        );
        self.scroll_offset = self.scroll_offset.min(self.scrollback_cells.len());
        Ok(())
    }

    /// Feeds raw VT100/UTF-8 bytes from a PTY `socketpair` into the screen grid.
    pub fn feed_bytes(&mut self, data: &[u8]) {
        self.utf8_pending.extend_from_slice(data);
        let pending = std::mem::take(&mut self.utf8_pending);
        let mut cursor = 0usize;
        while cursor < pending.len() {
            match std::str::from_utf8(&pending[cursor..]) {
                Ok(valid) => {
                    for ch in valid.chars() {
                        self.process_char(ch);
                    }
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(valid) = std::str::from_utf8(&pending[cursor..cursor + valid_len])
                        {
                            for ch in valid.chars() {
                                self.process_char(ch);
                            }
                        }
                        cursor += valid_len;
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.process_char('\u{FFFD}');
                            cursor += invalid_len;
                        }
                        None => {
                            // Incomplete trailing UTF-8 sequence: keep for the next read chunk.
                            self.utf8_pending.extend_from_slice(&pending[cursor..]);
                            break;
                        }
                    }
                }
            }
        }
    }

    fn process_char(&mut self, ch: char) {
        let state = std::mem::replace(&mut self.parser, ParserState::Ground);
        match state {
            ParserState::Ground => match ch {
                '\x1b' => self.parser = ParserState::Escape,
                '\r' => self.cursor_col = 0,
                '\n' => self.line_feed(),
                '\x08' => self.cursor_col = self.cursor_col.saturating_sub(1),
                '\t' => {
                    let next_stop = (self.cursor_col / 8).saturating_add(1).saturating_mul(8);
                    self.cursor_col = next_stop.min(self.cols.saturating_sub(1));
                }
                '\x07' => self.bell_count = self.bell_count.saturating_add(1),
                c if !c.is_control() => self.put_char(c),
                _ => {}
            },
            ParserState::Escape => match ch {
                '[' => {
                    self.parser = ParserState::Csi {
                        params: String::new(),
                        overflowed: false,
                    };
                }
                ']' => {
                    self.parser = ParserState::Osc {
                        buf: String::new(),
                        esc_seen: false,
                        overflowed: false,
                    };
                }
                '7' => self.saved_cursor = (self.cursor_row, self.cursor_col),
                '8' => {
                    self.cursor_row = self.saved_cursor.0.min(self.rows.saturating_sub(1));
                    self.cursor_col = self.saved_cursor.1.min(self.cols.saturating_sub(1));
                }
                _ => {}
            },
            ParserState::Csi {
                mut params,
                mut overflowed,
            } => {
                if ch == '\x1b' {
                    self.parser = ParserState::Escape;
                } else if ('@'..='~').contains(&ch) {
                    if !overflowed {
                        self.execute_csi(&params, ch);
                    }
                } else {
                    if params.len() < 64 {
                        params.push(ch);
                    } else {
                        overflowed = true;
                    }
                    self.parser = ParserState::Csi { params, overflowed };
                }
            }
            ParserState::Osc {
                mut buf,
                esc_seen,
                mut overflowed,
            } => {
                if ch == '\x07' || (esc_seen && ch == '\\') {
                    if !overflowed {
                        self.execute_osc(&buf);
                    }
                } else if ch == '\x1b' {
                    self.parser = ParserState::Osc {
                        buf,
                        esc_seen: true,
                        overflowed,
                    };
                } else {
                    if buf.len() < 512 {
                        buf.push(ch);
                    } else {
                        overflowed = true;
                    }
                    self.parser = ParserState::Osc {
                        buf,
                        esc_seen: false,
                        overflowed,
                    };
                }
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.cursor_col >= self.cols {
            self.cursor_col = 0;
            self.line_feed();
        }
        let r = usize::from(self.cursor_row);
        let c = usize::from(self.cursor_col);
        if let Some(cell) = self.cells.get_mut(r).and_then(|row| row.get_mut(c)) {
            *cell = TerminalCell {
                ch,
                fg: self.active_fg,
                bg: self.active_bg,
                bold: self.active_bold,
                inverse: self.active_inverse,
            };
        }
        self.cursor_col = self.cursor_col.saturating_add(1);
    }

    fn line_feed(&mut self) {
        if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        } else {
            let mut evicted = self.cells.remove(0);
            let raw_text: String = evicted.iter().map(|c| c.ch).collect();
            let text = raw_text.trim_end().to_owned();
            let trimmed_len = evicted
                .iter()
                .rposition(|c| *c != TerminalCell::default())
                .map_or(0, |idx| idx + 1);
            evicted.truncate(trimmed_len);
            let line_bytes = text.len()
                + evicted
                    .len()
                    .saturating_mul(std::mem::size_of::<TerminalCell>());
            self.scrollback.push_back(text);
            self.scrollback_cells.push_back(evicted);
            self.scrollback_bytes = self.scrollback_bytes.saturating_add(line_bytes);
            while self.scrollback.len() > MAX_VIEWER_SCROLLBACK_LINES
                || (self.scrollback_bytes > MAX_VIEWER_SCROLLBACK_BYTES
                    && self.scrollback.len() > 1)
            {
                let dropped_text = self.scrollback.pop_front();
                let dropped_cells = self.scrollback_cells.pop_front();
                let dropped_bytes = dropped_text.map_or(0, |s| s.len())
                    + dropped_cells.map_or(0, |v| {
                        v.len().saturating_mul(std::mem::size_of::<TerminalCell>())
                    });
                self.scrollback_bytes = self.scrollback_bytes.saturating_sub(dropped_bytes);
            }
            if self.scroll_offset > 0 {
                self.scroll_offset = self
                    .scroll_offset
                    .saturating_add(1)
                    .min(self.scrollback_cells.len());
            }
            self.cells
                .push(vec![TerminalCell::default(); usize::from(self.cols)]);
        }
    }

    fn execute_osc(&mut self, payload: &str) {
        if let Some(rest) = payload
            .strip_prefix("0;")
            .or_else(|| payload.strip_prefix("2;"))
        {
            self.title = Some(rest.to_owned());
        }
    }

    fn execute_csi(&mut self, raw_params: &str, cmd: char) {
        // Ignore DEC private-mode / secondary DA sequences (`?`, `>`, `<`, `=`) in standard CSI.
        if raw_params.starts_with(['?', '>', '<', '=']) {
            return;
        }
        let nums: Vec<Option<u16>> = raw_params
            .split(';')
            .map(|part| {
                if part.is_empty() {
                    Some(0)
                } else {
                    part.parse::<u16>().ok()
                }
            })
            .collect();
        let p0 = nums.first().and_then(|v| *v).unwrap_or(0);
        let p1 = nums.get(1).and_then(|v| *v).unwrap_or(0);

        match cmd {
            'A' => self.cursor_row = self.cursor_row.saturating_sub(p0.max(1)),
            'B' => {
                self.cursor_row = self
                    .cursor_row
                    .saturating_add(p0.max(1))
                    .min(self.rows.saturating_sub(1));
            }
            'C' => {
                self.cursor_col = self
                    .cursor_col
                    .saturating_add(p0.max(1))
                    .min(self.cols.saturating_sub(1));
            }
            'D' => self.cursor_col = self.cursor_col.saturating_sub(p0.max(1)),
            'G' => {
                self.cursor_col = p0.saturating_sub(1).min(self.cols.saturating_sub(1));
            }
            'H' | 'f' => {
                self.cursor_row = p0.saturating_sub(1).min(self.rows.saturating_sub(1));
                self.cursor_col = p1.saturating_sub(1).min(self.cols.saturating_sub(1));
            }
            'J' => match p0 {
                2 => {
                    for row in &mut self.cells {
                        for cell in row {
                            *cell = TerminalCell::default();
                        }
                    }
                }
                0 => {
                    let r0 = usize::from(self.cursor_row);
                    let c0 = usize::from(self.cursor_col);
                    if let Some(row) = self.cells.get_mut(r0) {
                        for cell in row.iter_mut().skip(c0) {
                            *cell = TerminalCell::default();
                        }
                    }
                    for row in self.cells.iter_mut().skip(r0 + 1) {
                        for cell in row {
                            *cell = TerminalCell::default();
                        }
                    }
                }
                _ => {}
            },
            'K' => {
                let r0 = usize::from(self.cursor_row);
                let c0 = usize::from(self.cursor_col);
                if let Some(row) = self.cells.get_mut(r0) {
                    match p0 {
                        0 => {
                            for cell in row.iter_mut().skip(c0) {
                                *cell = TerminalCell::default();
                            }
                        }
                        1 => {
                            for cell in row.iter_mut().take(c0 + 1) {
                                *cell = TerminalCell::default();
                            }
                        }
                        2 => {
                            for cell in row.iter_mut() {
                                *cell = TerminalCell::default();
                            }
                        }
                        _ => {}
                    }
                }
            }
            's' => self.saved_cursor = (self.cursor_row, self.cursor_col),
            'u' => {
                self.cursor_row = self.saved_cursor.0.min(self.rows.saturating_sub(1));
                self.cursor_col = self.saved_cursor.1.min(self.cols.saturating_sub(1));
            }
            'm' => {
                let mut idx = 0usize;
                while idx < nums.len() {
                    let Some(code) = nums[idx] else {
                        idx += 1;
                        continue;
                    };
                    match code {
                        0 => {
                            self.active_fg = None;
                            self.active_bg = None;
                            self.active_bold = false;
                            self.active_inverse = false;
                        }
                        1 => self.active_bold = true,
                        7 => self.active_inverse = true,
                        22 => self.active_bold = false,
                        27 => self.active_inverse = false,
                        30..=37 => {
                            self.active_fg = Some(TerminalColor::Indexed((code - 30) as u8));
                        }
                        90..=97 => {
                            self.active_fg = Some(TerminalColor::Indexed((code - 90 + 8) as u8));
                        }
                        38 | 48 => {
                            // Consume 256-color (`5;N`) or 24-bit truecolor (`2;R;G;B`) sub-params
                            // so channel values (or unsupported sub-modes) never execute as SGR commands.
                            let mode = nums.get(idx + 1).copied().flatten();
                            match mode {
                                Some(5) => {
                                    if let Some(color_idx) = nums.get(idx + 2).copied().flatten() {
                                        let color =
                                            TerminalColor::Indexed(color_idx.min(255) as u8);
                                        if code == 38 {
                                            self.active_fg = Some(color);
                                        } else {
                                            self.active_bg = Some(color);
                                        }
                                    }
                                    idx += 3;
                                    continue;
                                }
                                Some(2) => {
                                    if let (Some(r), Some(g), Some(b)) = (
                                        nums.get(idx + 2).copied().flatten(),
                                        nums.get(idx + 3).copied().flatten(),
                                        nums.get(idx + 4).copied().flatten(),
                                    ) {
                                        let color = TerminalColor::Rgb(
                                            r.min(255) as u8,
                                            g.min(255) as u8,
                                            b.min(255) as u8,
                                        );
                                        if code == 38 {
                                            self.active_fg = Some(color);
                                        } else {
                                            self.active_bg = Some(color);
                                        }
                                    }
                                    idx += 5;
                                    continue;
                                }
                                _ => break,
                            }
                        }
                        39 => self.active_fg = None,
                        40..=47 => {
                            self.active_bg = Some(TerminalColor::Indexed((code - 40) as u8));
                        }
                        100..=107 => {
                            self.active_bg = Some(TerminalColor::Indexed((code - 100 + 8) as u8));
                        }
                        49 => self.active_bg = None,
                        _ => {}
                    }
                    idx += 1;
                }
            }
            _ => {}
        }
    }
}

/// Interactive VT100 terminal pane backed by an `owod` `stream.open` `AF_UNIX` `socketpair`.
#[derive(Debug)]
pub struct PtyStreamTerminal {
    session_id: String,
    screen: Vt100Screen,
    stream: Option<UnixStream>,
    link_state: SessionLinkState,
    composer_draft: String,
    last_resize: Option<ResizeRequest>,
    telemetry: TelemetryStripData,
}

impl PtyStreamTerminal {
    /// Creates an infallible default `80x24` terminal pane for initial shell boot.
    #[must_use]
    pub fn default_80x24(session_id: impl Into<String>) -> Self {
        let mut screen = Vt100Screen::default_80x24();
        let session_id = session_id.into();
        screen.feed_bytes(
            format!(
                "$ owo session attach {session_id}\r\n[OK] attached via stream.open socketpair (0% hub CPU)\r\n$ "
            )
            .as_bytes(),
        );
        Self {
            session_id,
            screen,
            stream: None,
            link_state: SessionLinkState::Connected,
            composer_draft: String::new(),
            last_resize: None,
            telemetry: TelemetryStripData::default(),
        }
    }

    pub fn new(session_id: impl Into<String>, cols: u16, rows: u16) -> Result<Self, TerminalError> {
        let mut screen = Vt100Screen::new(cols, rows)?;
        let session_id = session_id.into();
        screen.feed_bytes(
            format!(
                "$ owo session attach {session_id}\r\n[OK] attached via stream.open socketpair (0% hub CPU)\r\n$ "
            )
            .as_bytes(),
        );
        Ok(Self {
            session_id,
            screen,
            stream: None,
            link_state: SessionLinkState::Connected,
            composer_draft: String::new(),
            last_resize: None,
            telemetry: TelemetryStripData::default(),
        })
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.session_id = session_id.into();
    }

    /// Attaches a `stream.open` `socketpair` `UnixStream` in non-blocking mode for raw VT100 I/O.
    pub fn attach_stream(&mut self, stream: UnixStream) -> Result<(), TerminalError> {
        stream.set_nonblocking(true)?;
        self.stream = Some(stream);
        self.link_state = SessionLinkState::Connected;
        self.screen = Vt100Screen::new(self.screen.cols(), self.screen.rows())?;
        Ok(())
    }

    pub fn detach_stream(&mut self) {
        self.stream = None;
        self.link_state = SessionLinkState::Disconnected;
    }

    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.stream.is_some()
    }

    #[must_use]
    pub const fn link_state(&self) -> SessionLinkState {
        self.link_state
    }

    pub fn set_link_state(&mut self, state: SessionLinkState) {
        self.link_state = state;
    }

    #[must_use]
    pub const fn screen(&self) -> &Vt100Screen {
        &self.screen
    }

    pub fn screen_mut(&mut self) -> &mut Vt100Screen {
        &mut self.screen
    }

    #[must_use]
    pub fn composer_draft(&self) -> &str {
        &self.composer_draft
    }

    pub fn push_composer_text(&mut self, text: &str) {
        self.composer_draft.push_str(text);
    }

    pub fn pop_composer_char(&mut self) {
        self.composer_draft.pop();
    }

    pub fn take_composer_draft(&mut self) -> String {
        std::mem::take(&mut self.composer_draft)
    }

    #[must_use]
    pub fn last_resize(&self) -> Option<&ResizeRequest> {
        self.last_resize.as_ref()
    }

    #[must_use]
    pub const fn telemetry(&self) -> &TelemetryStripData {
        &self.telemetry
    }

    /// Updates bottom `#v16Telemetry` values (`None` for `CTX`/`5H`/`7D` silently omits the bar).
    pub fn set_telemetry(&mut self, snapshot: TelemetryStripData) {
        self.telemetry = snapshot;
    }

    #[must_use]
    pub const fn scroll_offset(&self) -> usize {
        self.screen.scroll_offset()
    }

    pub fn scroll_lines(&mut self, delta: isize) {
        self.screen.scroll_lines(delta);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.screen.scroll_to_bottom();
    }

    #[must_use]
    pub fn visible_viewport_rows(&self) -> Vec<Vec<TerminalCell>> {
        self.screen.visible_viewport_rows()
    }

    /// Writes interactive user keystrokes directly to the attached non-blocking `stream.open` `socketpair`.
    pub fn send_input(&mut self, bytes: &[u8]) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            return Err(TerminalError::NotAttached);
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let mut written = 0usize;
        let mut disconnect = false;
        let mut write_err = None;
        if let Some(ref mut stream) = self.stream {
            while written < bytes.len() {
                match stream.write(&bytes[written..]) {
                    Ok(0) => {
                        disconnect = true;
                        write_err = Some(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "PTY stream closed during write",
                        ));
                        break;
                    }
                    Ok(n) => written += n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        ) {
                            disconnect = true;
                        }
                        write_err = Some(err);
                        break;
                    }
                }
            }
        }
        if disconnect {
            self.stream = None;
            self.link_state = SessionLinkState::Disconnected;
        }
        if let Some(err) = write_err {
            return Err(TerminalError::Io(err));
        }
        Ok(written)
    }

    /// Drains all currently readable bytes from the non-blocking `socketpair` into the VT100 grid.
    pub fn poll_output(&mut self) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            return Ok(0);
        }
        let mut total = 0usize;
        let mut eof = false;
        let mut read_err = None;
        let mut buf = [0u8; 4_096];
        if let Some(ref mut stream) = self.stream {
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        self.screen.feed_bytes(&buf[..n]);
                        total = total.saturating_add(n);
                        if total >= 256 * 1024 {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        read_err = Some(err);
                        break;
                    }
                }
            }
        }
        if eof {
            self.stream = None;
            self.link_state = SessionLinkState::Disconnected;
        }
        if let Some(err) = read_err {
            return Err(TerminalError::Io(err));
        }
        Ok(total)
    }

    /// Resizes the VT100 screen grid and records a [`ResizeRequest`] for `owo-ptyd`.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<ResizeRequest, TerminalError> {
        self.screen.resize(cols, rows)?;
        let req = ResizeRequest {
            session_id: self.session_id.clone(),
            cols,
            rows,
        };
        self.last_resize = Some(req.clone());
        Ok(req)
    }

    /// Builds canonical center column quads: terminal viewport, optional link banner,
    /// visual VT100 text lines + cursor, composer box, and bottom telemetry strip.
    #[must_use]
    pub fn build_quads(
        &self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        theme: &ResolvedTheme,
        monitor_open: bool,
    ) -> Vec<SceneQuad> {
        let t = &theme.tokens;
        let tele_h = 40.0_f64.min(h * 0.15);
        let composer_h = 56.0_f64.min((h - tele_h) * 0.25);
        let term_h = (h - tele_h - composer_h - 16.0).max(32.0);
        let banner_h = if self.link_state == SessionLinkState::Connected {
            0.0
        } else {
            28.0
        };

        let mut quads = vec![
            SceneQuad::new("terminal_pane", "terminal", x, y, w, h, t.bg),
            SceneQuad::new(
                "terminal_viewport",
                "terminal_viewport",
                x + 10.0,
                y + 10.0,
                (w - 20.0).max(16.0),
                term_h,
                t.term_bg,
            ),
        ];

        if banner_h > 0.0 {
            let banner_color = if self.link_state == SessionLinkState::Reconnecting {
                t.accent
            } else {
                t.warn
            };
            quads.push(SceneQuad::new(
                "terminal_link_banner",
                "decoration",
                x + 10.0,
                y + 10.0,
                (w - 20.0).max(16.0),
                banner_h,
                banner_color,
            ));
        }

        // Visual representation of non-empty VT100 lines inside the viewport for offscreen captures.
        let line_top = y + 20.0 + banner_h;
        let max_line_w = (w - 44.0).max(20.0);
        let lines = self.screen.visible_lines();
        for (idx, line) in lines.iter().take(24).enumerate() {
            if line.is_empty() {
                continue;
            }
            let ly = line_top + (idx as f64) * 16.0;
            if ly + 8.0 >= y + 10.0 + term_h {
                break;
            }
            let bar_w = ((line.chars().count() as f64) * 7.2)
                .min(max_line_w)
                .max(14.0);
            let color = if line.starts_with("$ ") || line.starts_with("> ") {
                t.accent
            } else if line.starts_with("[OK]") || line.starts_with("PASS") {
                t.ok
            } else {
                t.text
            };
            quads.push(SceneQuad::new(
                format!("term_line_{idx}"),
                "decoration",
                x + 22.0,
                ly,
                bar_w,
                7.0,
                color,
            ));
        }

        // Terminal cursor block
        let (cur_r, cur_c) = self.screen.cursor();
        let cx = (x + 22.0 + f64::from(cur_c) * 7.2).min(x + w - 24.0);
        let cy = (line_top + f64::from(cur_r) * 16.0).min(y + term_h - 4.0);
        quads.push(SceneQuad::new(
            "terminal_cursor",
            "decoration",
            cx,
            cy,
            7.0,
            12.0,
            t.accent,
        ));

        // Multi-line composer box
        let comp_y = y + 10.0 + term_h + 6.0;
        quads.push(SceneQuad::new(
            "terminal_composer",
            "composer",
            x + 10.0,
            comp_y,
            (w - 20.0).max(16.0),
            composer_h,
            t.panel,
        ));
        quads.push(SceneQuad::new(
            "terminal_composer_input",
            "decoration",
            x + 18.0,
            comp_y + 8.0,
            (w - 36.0).max(16.0),
            (composer_h - 16.0).max(12.0),
            t.bg,
        ));

        // Standalone bottom telemetry strip (`Cmd+M` / `Cmd+M x2` trigger)
        let tele_y = y + h - tele_h;
        quads.push(SceneQuad::new(
            "telemetry_bar",
            "telemetry_bar",
            x + 10.0,
            tele_y,
            (w - 20.0).max(16.0),
            tele_h - 6.0,
            if monitor_open { t.panel_2 } else { t.panel },
        ));
        let cell_count = 6usize;
        let cell_w =
            (((w - 36.0) - (cell_count as f64 - 1.0) * 8.0) / (cell_count as f64)).max(16.0);
        let fill_pcts = [0.34, 0.28, 0.46, 0.18, 0.44, 0.62];
        for (idx, pct) in fill_pcts.iter().enumerate() {
            let tx = x + 18.0 + (idx as f64) * (cell_w + 8.0);
            quads.push(SceneQuad::new(
                format!("telemetry_cell_{idx}"),
                "decoration",
                tx,
                tele_y + 18.0,
                cell_w,
                5.0,
                t.surface,
            ));
            quads.push(SceneQuad::new(
                format!("telemetry_fill_{idx}"),
                "decoration",
                tx,
                tele_y + 18.0,
                (cell_w * pct).max(4.0),
                5.0,
                if idx == 1 || idx == 2 || idx == 3 {
                    t.ok
                } else {
                    t.accent
                },
            ));
        }

        quads
    }

    /// Appends the full Variant `#16` Center Terminal, Composer, and `#v16Telemetry` Strip scene
    /// (`0xProto` VT100 ANSI grid, cursor, scrollback view, offline banner, and telemetry bars).
    // Public 8-parameter signature locked for Wave C (#65) shell integration.
    #[allow(clippy::too_many_arguments)]
    pub fn append_terminal_scene(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_fun = theme.mode == DisplayMode::Fun;
        let pad_x = 10.0;
        let pad_y = 10.0;
        let inner_x = x + pad_x;
        let inner_w = (width - pad_x * 2.0).max(32.0);

        let tele_h = 28.0;
        let composer_h = 42.0;
        let gap = 8.0;
        let term_y = y + pad_y;
        let term_h = (height - pad_y * 2.0 - tele_h - composer_h - gap * 2.0).max(40.0);
        let comp_y = term_y + term_h + gap;
        let tele_y = comp_y + composer_h + gap;

        let pane_rect = SceneQuad::new("terminal_pane", "terminal", x, y, width, height, t.bg);
        hit_rects.push(pane_rect.to_layout_rect());
        scene.push_quad(pane_rect);

        let mut frame_quad = SceneQuad::new(
            "terminal_viewport",
            "terminal_viewport",
            inner_x,
            term_y,
            inner_w,
            term_h,
            t.term_bg,
        )
        .with_border(t.border, t.border_px);
        if is_fun {
            frame_quad = frame_quad.with_shadow(t.shadow_dx, t.shadow_dy, t.shadow_alpha);
        }
        hit_rects.push(frame_quad.to_layout_rect());
        scene.push_quad(frame_quad);

        // Fixed 2px banner inset keeps `terminal_reconnect` hit rect identical across Boring & Fun (§3.4).
        let banner_inset = 2.0;
        let show_offline =
            self.telemetry.link_offline || self.link_state != SessionLinkState::Connected;
        let banner_h = if show_offline {
            append_offline_banner(
                PaneRect {
                    x: inner_x + banner_inset,
                    y: term_y + banner_inset,
                    w: (inner_w - banner_inset * 2.0).max(16.0),
                    h: (term_h - banner_inset * 2.0).max(0.0),
                },
                theme,
                scene,
                hit_rects,
            )
        } else {
            0.0
        };

        let content_inset = t.border_px.max(banner_inset);
        append_vt100_grid(
            &self.screen,
            PaneRect {
                x: inner_x,
                y: term_y + content_inset + banner_h,
                w: inner_w,
                h: (term_h - content_inset * 2.0 - banner_h).max(0.0),
            },
            theme,
            scene,
        );

        append_composer(
            &self.composer_draft,
            PaneRect {
                x: inner_x,
                y: comp_y,
                w: inner_w,
                h: composer_h,
            },
            theme,
            scene,
            hit_rects,
        );

        append_telemetry_strip(
            &self.telemetry,
            PaneRect {
                x: inner_x,
                y: tele_y,
                w: inner_w,
                h: tele_h,
            },
            theme,
            scene,
            hit_rects,
        );
    }
}

const TERM_FONT_SIZE: f64 = 13.0;
const TERM_LINE_HEIGHT: f64 = 19.0;
// Exact `0xProto` monospace advance (`620 / 1000` em * `13.0px`) so cell bg quads and cursor align with CoreText glyphs.
const TERM_CELL_WIDTH: f64 = 8.06;

#[derive(Clone, Copy)]
struct PaneRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn append_offline_banner(
    rect: PaneRect,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) -> f64 {
    let PaneRect { x, y, w, h: max_h } = rect;
    let banner_h = 28.0_f64.min(max_h);
    if banner_h < 18.0 {
        return 0.0;
    }
    let t = &theme.tokens;
    scene.push_quad(SceneQuad::new(
        "terminal_link_banner",
        "decoration",
        x,
        y,
        w,
        banner_h,
        t.warn,
    ));

    if w < 64.0 {
        return banner_h;
    }

    let btn_w = 88.0_f64.min((w * 0.3).max(48.0)).min((w - 16.0).max(0.0));
    let btn_h = (banner_h - 6.0).max(16.0);
    let btn_x = (x + w - btn_w - 8.0).max(x + 8.0);
    let btn_y = y + (banner_h - btn_h) * 0.5;
    let btn_quad = SceneQuad::new(
        "terminal_reconnect",
        "button",
        btn_x,
        btn_y,
        btn_w,
        btn_h,
        t.panel,
    )
    .with_border(t.border_hi, 1.0);
    hit_rects.push(btn_quad.to_layout_rect());
    scene.push_quad(btn_quad);

    let msg_w = (btn_x - x - 16.0).max(0.0);
    if msg_w >= 16.0 {
        scene.push_text(SceneText {
            id: "terminal_link_banner_text".into(),
            x: x + 10.0,
            y: y + 4.0,
            width: msg_w,
            height: (banner_h - 8.0).max(12.0),
            text: "LINK DISCONNECTED · RECONNECTING".into(),
            font_size: 11.0,
            bold: true,
            color: contrast_on(t.warn),
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
    }
    scene.push_text(SceneText {
        id: "terminal_reconnect_label".into(),
        x: btn_x,
        y: btn_y,
        width: btn_w,
        height: btn_h,
        text: "Reconnect".into(),
        font_size: 11.0,
        bold: true,
        color: t.text,
        align: TextAlign::Center,
        z_layer: crate::render_target::Z_PANEL,
    });

    banner_h
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ResolvedCellStyle {
    fg: ColorRgba,
    bg: Option<ColorRgba>,
    bold: bool,
}

fn effective_cell_style(
    cell: &TerminalCell,
    is_cursor: bool,
    theme: &ResolvedTheme,
) -> ResolvedCellStyle {
    let t = &theme.tokens;
    if is_cursor {
        return ResolvedCellStyle {
            fg: contrast_on(t.accent),
            bg: None,
            bold: cell.bold,
        };
    }
    let base_fg = cell.fg.map_or(t.text, |c| resolve_terminal_color(c, theme));
    let base_bg = cell.bg.map(|c| resolve_terminal_color(c, theme));
    if cell.inverse {
        ResolvedCellStyle {
            fg: base_bg.unwrap_or(t.term_bg),
            bg: Some(base_fg),
            bold: cell.bold,
        }
    } else {
        ResolvedCellStyle {
            fg: base_fg,
            bg: base_bg,
            bold: cell.bold,
        }
    }
}

fn push_cursor_quad(
    scene: &mut RenderScene,
    cursor_x: f64,
    cursor_y: f64,
    grid_right: f64,
    grid_bottom: f64,
    accent: ColorRgba,
) {
    if cursor_x + TERM_CELL_WIDTH <= grid_right && cursor_y + TERM_LINE_HEIGHT <= grid_bottom {
        scene.push_quad(SceneQuad::new(
            "terminal_cursor",
            "decoration",
            cursor_x,
            cursor_y,
            TERM_CELL_WIDTH,
            TERM_LINE_HEIGHT,
            accent,
        ));
    }
}

fn append_vt100_grid(
    screen: &Vt100Screen,
    rect: PaneRect,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
) {
    let PaneRect {
        x: inner_x,
        y: content_y,
        w: inner_w,
        h: content_h,
    } = rect;
    let t = &theme.tokens;
    let grid_x = inner_x + 12.0;
    let grid_y = content_y + 8.0;
    let grid_w = (inner_w - 24.0).max(16.0);
    let grid_right = grid_x + grid_w;
    let grid_bottom = content_y + content_h - 6.0;
    if grid_y + TERM_LINE_HEIGHT > grid_bottom {
        return;
    }

    let row_count = usize::from(screen.rows());
    let (raw_row, raw_col) = screen.cursor();
    let cur_row = raw_row.min(screen.rows().saturating_sub(1));
    let cur_col = raw_col.min(screen.cols().saturating_sub(1));
    let live_cursor = screen.scroll_offset() == 0;

    let is_empty_buffer = live_cursor
        && screen.scrollback().is_empty()
        && (0..row_count).all(|idx| {
            screen.viewport_row(idx).is_none_or(|row| {
                row.iter().all(|c| {
                    c.ch == ' ' && c.fg.is_none() && c.bg.is_none() && !c.bold && !c.inverse
                })
            })
        });

    if is_empty_buffer {
        scene.push_text(SceneText {
            id: "term_welcome_line".into(),
            x: grid_x,
            y: grid_y,
            width: grid_w,
            height: TERM_LINE_HEIGHT,
            text: "$ waiting for owo-ptyd shell...".into(),
            font_size: TERM_FONT_SIZE,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
        // Place the empty-state cursor on row 1 so it never collides with muted `$` on row 0.
        push_cursor_quad(
            scene,
            grid_x,
            grid_y + TERM_LINE_HEIGHT,
            grid_right,
            grid_bottom,
            t.accent,
        );
        return;
    }

    for row_idx in 0..row_count {
        let row_y = grid_y + (row_idx as f64) * TERM_LINE_HEIGHT;
        if row_y + TERM_LINE_HEIGHT > grid_bottom {
            break;
        }
        let Some(row_cells) = screen.viewport_row(row_idx) else {
            continue;
        };

        let is_cursor_row = live_cursor && row_idx == usize::from(cur_row);
        let cursor_col_idx = usize::from(cur_col);
        let last_non_trivial = row_cells
            .iter()
            .rposition(|c| c.ch != ' ' || c.bg.is_some() || c.inverse)
            .map_or(0, |idx| idx + 1);

        let mut col = 0usize;
        while col < last_non_trivial {
            let run_x = grid_x + (col as f64) * TERM_CELL_WIDTH;
            if run_x >= grid_right {
                break;
            }
            let first_cursor = is_cursor_row && col == cursor_col_idx;
            let style = effective_cell_style(&row_cells[col], first_cursor, theme);
            let mut text = String::new();
            text.push(row_cells[col].ch);
            let start_col = col;
            col += 1;

            while col < last_non_trivial {
                let next_x = grid_x + (col as f64) * TERM_CELL_WIDTH;
                if next_x >= grid_right {
                    break;
                }
                let next_cursor = is_cursor_row && col == cursor_col_idx;
                let next_style = effective_cell_style(&row_cells[col], next_cursor, theme);
                if next_style != style {
                    break;
                }
                text.push(row_cells[col].ch);
                col += 1;
            }

            if let Some(bg_color) = style.bg {
                let raw_w = ((col - start_col) as f64) * TERM_CELL_WIDTH;
                let clipped_w = raw_w.min(grid_right - run_x);
                if clipped_w > 0.0 {
                    scene.push_quad(SceneQuad::new(
                        format!("term_bg_{row_idx}_{start_col}"),
                        "decoration",
                        run_x,
                        row_y,
                        clipped_w,
                        TERM_LINE_HEIGHT,
                        bg_color,
                    ));
                }
            }

            if text.chars().any(|c| c != ' ') {
                scene.push_text(SceneText {
                    id: format!("term_run_{row_idx}_{start_col}"),
                    x: run_x,
                    y: row_y,
                    width: (grid_right - run_x).max(1.0),
                    height: TERM_LINE_HEIGHT,
                    text,
                    font_size: TERM_FONT_SIZE,
                    bold: style.bold,
                    color: style.fg,
                    align: TextAlign::Left,
                    z_layer: crate::render_target::Z_PANEL,
                });
            }
        }

        if is_cursor_row {
            push_cursor_quad(
                scene,
                grid_x + (cursor_col_idx as f64) * TERM_CELL_WIDTH,
                row_y,
                grid_right,
                grid_bottom,
                t.accent,
            );
        }
    }
}

fn append_composer(
    draft: &str,
    rect: PaneRect,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let PaneRect { x, y, w, h } = rect;
    let t = &theme.tokens;
    let comp_quad = SceneQuad::new("terminal_composer", "composer", x, y, w, h, t.panel_2)
        .with_border(t.border, 1.0);
    hit_rects.push(comp_quad.to_layout_rect());
    scene.push_quad(comp_quad);

    scene.push_quad(SceneQuad::new(
        "terminal_composer_divider",
        "decoration",
        x,
        y,
        w,
        2.0,
        t.border_hi,
    ));

    let text_y = y + ((h - 18.0) * 0.5).max(2.0);
    scene.push_text(SceneText {
        id: "terminal_composer_prompt".into(),
        x: x + 12.0,
        y: text_y,
        width: 18.0,
        height: 18.0,
        text: "> ".into(),
        font_size: 12.0,
        bold: true,
        color: t.accent,
        align: TextAlign::Left,
        z_layer: crate::render_target::Z_PANEL,
    });

    if draft.is_empty() {
        scene.push_text(SceneText {
            id: "terminal_composer_text".into(),
            x: x + 28.0,
            y: text_y,
            width: (w - 40.0).max(16.0),
            height: 18.0,
            text: "Type command or message · Enter to send · Tab to indent".into(),
            font_size: 12.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
        return;
    }

    let normalized = draft
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "  ");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let visible: &[&str] = if lines.len() > 2 {
        &lines[lines.len() - 2..]
    } else {
        &lines
    };
    let start_y = if visible.len() == 1 { text_y } else { y + 6.0 };
    for (idx, line) in visible.iter().enumerate() {
        scene.push_text(SceneText {
            id: if idx == 0 {
                "terminal_composer_text".into()
            } else {
                format!("terminal_composer_text_{idx}")
            },
            x: x + 28.0,
            y: start_y + (idx as f64) * 15.0,
            width: (w - 40.0).max(16.0),
            height: 16.0,
            text: (*line).to_owned(),
            font_size: 12.0,
            bold: false,
            color: t.text,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
    }
}

fn append_telemetry_strip(
    telemetry: &TelemetryStripData,
    rect: PaneRect,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let PaneRect { x, y, w, h } = rect;
    let t = &theme.tokens;
    let bar_quad = SceneQuad::new("telemetry_bar", "telemetry_bar", x, y, w, h, t.panel)
        .with_border(t.border, 1.0);
    hit_rects.push(bar_quad.to_layout_rect());
    scene.push_quad(bar_quad);

    let mut items: Vec<(&'static str, u8)> = Vec::with_capacity(6);
    if let Some(v) = telemetry.ctx_pct {
        items.push(("CTX", v));
    }
    if let Some(v) = telemetry.five_h_pct {
        items.push(("5H", v));
    }
    if let Some(v) = telemetry.seven_d_pct {
        items.push(("7D", v));
    }
    items.push(("CPU", telemetry.cpu_pct));
    items.push(("RAM", telemetry.ram_pct));
    items.push(("SSD", telemetry.ssd_pct));

    let pad_x = 10.0;
    let gap = 8.0;
    let count = items.len() as f64;
    let usable_w = (w - pad_x * 2.0 - gap * (count - 1.0)).max(24.0);
    let col_w = (usable_w / count).max(16.0);

    for (idx, (label, raw_pct)) in items.iter().enumerate() {
        let pct = (*raw_pct).min(100);
        let col_x = x + pad_x + (idx as f64) * (col_w + gap);
        let slug = label.to_ascii_lowercase();
        scene.push_text(SceneText {
            id: format!("telemetry_label_{slug}"),
            x: col_x,
            y: y + 3.0,
            width: col_w,
            height: 12.0,
            text: format!("{label} {pct}%"),
            font_size: 9.0,
            bold: true,
            color: t.text,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });

        let track_y = y + 18.0;
        let track_h = 5.0;
        scene.push_quad(
            SceneQuad::new(
                format!("telemetry_track_{slug}"),
                "decoration",
                col_x,
                track_y,
                col_w,
                track_h,
                t.surface,
            )
            .with_border(t.border, 1.0),
        );

        let inner_w = (col_w - 2.0).max(0.0);
        let frac = f64::from(pct) / 100.0;
        let fill_w = if pct == 0 {
            0.0
        } else {
            (inner_w * frac).max(2.0).min(inner_w)
        };
        if fill_w > 0.0 {
            scene.push_quad(SceneQuad::new(
                format!("telemetry_fill_{slug}"),
                "decoration",
                col_x + 1.0,
                track_y + 1.0,
                fill_w,
                3.0,
                telemetry_threshold_color(pct, theme),
            ));
        }
    }
}

fn telemetry_threshold_color(pct: u8, theme: &ResolvedTheme) -> ColorRgba {
    if pct >= 90 {
        theme.tokens.err
    } else if pct >= 70 {
        theme.tokens.warn
    } else {
        theme.tokens.ok
    }
}

fn contrast_on(bg: ColorRgba) -> ColorRgba {
    let luma = 0.299 * f64::from(bg.r) + 0.587 * f64::from(bg.g) + 0.114 * f64::from(bg.b);
    if luma > 140.0 {
        ColorRgba::rgb(0x10, 0x14, 0x1c)
    } else {
        ColorRgba::rgb(0xff, 0xff, 0xff)
    }
}

fn resolve_terminal_color(color: TerminalColor, theme: &ResolvedTheme) -> ColorRgba {
    let t = &theme.tokens;
    match color {
        TerminalColor::Rgb(r, g, b) => ColorRgba::rgb(r, g, b),
        TerminalColor::Indexed(idx) => match idx {
            0 => ColorRgba::rgb(0x18, 0x1c, 0x24),
            1 => t.err,
            2 => t.ok,
            3 => t.warn,
            4 => t.accent,
            5 => ColorRgba::rgb(0xc0, 0x84, 0xfc),
            6 => t.accent_2,
            7 => t.text,
            8 => t.muted,
            9 => ColorRgba::rgb(0xff, 0x8a, 0x8a),
            10 => ColorRgba::rgb(0x6e, 0xe7, 0xb7),
            11 => ColorRgba::rgb(0xfd, 0xe0, 0x47),
            12 => ColorRgba::rgb(0x7d, 0xa8, 0xf8),
            13 => ColorRgba::rgb(0xd8, 0xb4, 0xfe),
            14 => ColorRgba::rgb(0x67, 0xe8, 0xf9),
            15 => ColorRgba::rgb(0xff, 0xff, 0xff),
            16..=231 => {
                let n = idx - 16;
                let cube = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                ColorRgba::rgb(cube(n / 36), cube((n % 36) / 6), cube(n % 6))
            }
            232..=255 => {
                let v = 8 + (idx - 232) * 10;
                ColorRgba::rgb(v, v, v)
            }
        },
    }
}
