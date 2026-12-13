//! VT100 terminal screen buffer & `stream.open` `socketpair` PTY I/O pane
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§3, 9).
//!
//! Connects directly to a local `AF_UNIX` `socketpair` FD handed off by `owod` `stream.open`
//! (`0%` hub CPU on the data path, strictly zero IP networking for Zone B1 compliance).

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use owo_ctl::LayoutRect;

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneQuad, SceneText, TextAlign, Z_PANEL,
};
use crate::text_editor::{TextEditor, WrappedLayout};
use crate::DisplayMode;

/// Exact height of the standalone `.v16-telemetry.v16-frame` strip in logical points.
pub const TELEMETRY_STRIP_HEIGHT: f64 = 30.0;

/// Exact backdrop-visible vertical gap between `.v16-main.v16-frame` and `.v16-telemetry.v16-frame`.
pub const TELEMETRY_STRIP_GAP: f64 = 8.0;

/// Maximum retained composer history entries per terminal pane.
const MAX_COMPOSER_HISTORY: usize = 256;

/// Built-in core v2 `/slash` command hints offered by the multi-line composer.
const COMPOSER_SLASH_COMMANDS: [&str; 5] = ["/clear", "/help", "/reconnect", "/reset", "/status"];

fn finite_or_zero(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

fn sanitize_pane(pane: Rect) -> Rect {
    Rect::new(
        finite_or_zero(pane.x),
        finite_or_zero(pane.y),
        finite_or_zero(pane.width).max(0.0),
        finite_or_zero(pane.height).max(0.0),
    )
}

/// Computes the flush `.v16-main.v16-frame` rectangle inside the center terminal column.
///
/// Exposed for Wave 3 biome ornament mounting (corner vines, snow caps, brass screws) with
/// pixel accuracy. Layout is identical across Boring and Fun modes (`CHARTER.md` §3.4).
#[must_use]
pub fn main_frame_rect(pane: Rect) -> Rect {
    let p = sanitize_pane(pane);
    let tele_h = TELEMETRY_STRIP_HEIGHT.min(p.height);
    let gap = if p.height > tele_h {
        TELEMETRY_STRIP_GAP.min(p.height - tele_h)
    } else {
        0.0
    };
    Rect::new(p.x, p.y, p.width, (p.height - tele_h - gap).max(0.0))
}

/// Computes the flush `.v16-telemetry.v16-frame` rectangle (`height: 30px`) positioned
/// `8px` below [`main_frame_rect`] and flush with the bottom of the center column.
#[must_use]
pub fn telemetry_frame_rect(pane: Rect) -> Rect {
    let p = sanitize_pane(pane);
    let tele_h = TELEMETRY_STRIP_HEIGHT.min(p.height);
    Rect::new(p.x, p.y + p.height - tele_h, p.width, tele_h)
}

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

const BRACKETED_PASTE_START: &str = "\x1b[200~";
const BRACKETED_PASTE_END: &str = "\x1b[201~";

fn strip_bracketed_paste_markers(text: &str) -> String {
    let mut out = text.to_owned();
    loop {
        let next = out
            .replace(BRACKETED_PASTE_START, "")
            .replace(BRACKETED_PASTE_END, "");
        if next.len() == out.len() {
            return next;
        }
        out = next;
    }
}

/// Formats clipboard or prompt text for delivery to a PTY.
///
/// When `bracketed` (`CSI ? 2004 h`) is enabled, strips embedded `\x1b[200~` and `\x1b[201~`
/// markers (including nested/smuggled forms) and frames the payload in `\x1b[200~...\x1b[201~`.
#[must_use]
pub fn format_pty_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if !bracketed {
        return text.as_bytes().to_vec();
    }
    let sanitized = strip_bracketed_paste_markers(text);
    let mut framed = Vec::with_capacity(
        BRACKETED_PASTE_START.len() + sanitized.len() + BRACKETED_PASTE_END.len(),
    );
    framed.extend_from_slice(BRACKETED_PASTE_START.as_bytes());
    framed.extend_from_slice(sanitized.as_bytes());
    framed.extend_from_slice(BRACKETED_PASTE_END.as_bytes());
    framed
}

/// Inclusive cell-coordinate selection inside the VT100 terminal buffer.
///
/// Row indices are absolute (`0..scrollback_len + rows`) on the primary screen,
/// or `0..rows` while the alternate screen buffer is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSelection {
    pub anchor: (usize, u16),
    pub focus: (usize, u16),
}

impl TerminalSelection {
    /// Returns `(start, end)` ordered lexicographically by `(row, col)`.
    #[must_use]
    pub const fn normalized(self) -> ((usize, u16), (usize, u16)) {
        if self.anchor.0 < self.focus.0
            || (self.anchor.0 == self.focus.0 && self.anchor.1 <= self.focus.1)
        {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

#[derive(Debug, Clone)]
struct AlternateBufferSnapshot {
    cells: Vec<Vec<TerminalCell>>,
    cursor_row: u16,
    cursor_col: u16,
    saved_cursor: (u16, u16),
    active_fg: Option<TerminalColor>,
    active_bg: Option<TerminalColor>,
    active_bold: bool,
    active_inverse: bool,
    scroll_offset: usize,
}

fn resize_cell_grid(cells: &[Vec<TerminalCell>], cols: u16, rows: u16) -> Vec<Vec<TerminalCell>> {
    let new_cols = usize::from(cols);
    let new_rows = usize::from(rows);
    let mut next = vec![vec![TerminalCell::default(); new_cols]; new_rows];
    for (r, old_row) in cells.iter().take(new_rows).enumerate() {
        for (c, cell) in old_row.iter().take(new_cols).enumerate() {
            next[r][c] = *cell;
        }
    }
    next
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
    alt_saved: Option<AlternateBufferSnapshot>,
    cursor_visible: bool,
    bracketed_paste: bool,
    selection: Option<TerminalSelection>,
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
            alt_saved: None,
            cursor_visible: true,
            bracketed_paste: false,
            selection: None,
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
            alt_saved: None,
            cursor_visible: true,
            bracketed_paste: false,
            selection: None,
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

    /// Returns `true` while the VT100 alternate screen buffer (`?1049h`/`?1047h`/`?47h`) is active.
    #[must_use]
    pub const fn in_alternate_screen(&self) -> bool {
        self.alt_saved.is_some()
    }

    /// Returns `true` when DEC private cursor visibility (`?25h`) is enabled.
    #[must_use]
    pub const fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// Returns `true` when DEC bracketed paste mode (`?2004h`) is enabled.
    #[must_use]
    pub const fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// Returns the active viewport cell selection, if any.
    #[must_use]
    pub const fn selection(&self) -> Option<TerminalSelection> {
        self.selection
    }

    /// Sets the active viewport cell selection, clamping endpoints to valid coordinates.
    pub fn set_selection(&mut self, selection: TerminalSelection) {
        let max_row = self.total_row_count().saturating_sub(1);
        let max_col = self.cols.saturating_sub(1);
        self.selection = Some(TerminalSelection {
            anchor: (
                selection.anchor.0.min(max_row),
                selection.anchor.1.min(max_col),
            ),
            focus: (
                selection.focus.0.min(max_row),
                selection.focus.1.min(max_col),
            ),
        });
    }

    /// Clears the active viewport cell selection.
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    fn total_row_count(&self) -> usize {
        if self.in_alternate_screen() {
            self.cells.len()
        } else {
            self.scrollback_cells.len().saturating_add(self.cells.len())
        }
    }

    /// Maps a visible viewport row (`0..self.rows`) to its absolute buffer row index.
    #[must_use]
    pub fn visible_row_to_abs(&self, row_idx: usize) -> Option<usize> {
        if row_idx >= usize::from(self.rows) {
            return None;
        }
        if self.in_alternate_screen() {
            Some(row_idx)
        } else {
            let total_sb = self.scrollback_cells.len();
            let offset = self.scroll_offset.min(total_sb);
            Some((total_sb - offset) + row_idx)
        }
    }

    fn row_cells_at_abs(&self, abs_row: usize) -> Option<&[TerminalCell]> {
        if self.in_alternate_screen() {
            self.cells.get(abs_row).map(Vec::as_slice)
        } else {
            let total_sb = self.scrollback_cells.len();
            if abs_row < total_sb {
                self.scrollback_cells.get(abs_row).map(Vec::as_slice)
            } else {
                self.cells.get(abs_row - total_sb).map(Vec::as_slice)
            }
        }
    }

    /// Extracts trimmed lines for the active viewport selection, joined by `\n`.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let ((start_row, start_col), (end_row, end_col)) = sel.normalized();
        let max_row = self.total_row_count().saturating_sub(1);
        let first_row = start_row.min(max_row);
        let last_row = end_row.min(max_row);
        let cols = usize::from(self.cols);
        let mut lines = Vec::with_capacity(last_row.saturating_sub(first_row) + 1);

        for abs_row in first_row..=last_row {
            let c0 = if abs_row == first_row {
                usize::from(start_col)
            } else {
                0
            };
            let c1 = if abs_row == last_row {
                usize::from(end_col)
            } else {
                cols.saturating_sub(1)
            };
            let line = self
                .row_cells_at_abs(abs_row)
                .map_or_else(String::new, |row| {
                    if c0 >= row.len() || c0 > c1 {
                        String::new()
                    } else {
                        let end_excl = (c1 + 1).min(row.len());
                        let raw: String = row[c0..end_excl].iter().map(|c| c.ch).collect();
                        raw.trim_end().to_owned()
                    }
                });
            lines.push(line);
        }

        if lines.iter().all(String::is_empty) {
            None
        } else {
            Some(lines.join("\n"))
        }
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
        if self.in_alternate_screen() {
            self.scroll_offset = 0;
            return;
        }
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
        let abs_idx = self.visible_row_to_abs(row_idx)?;
        self.row_cells_at_abs(abs_idx)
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
        self.cells = resize_cell_grid(&self.cells, cols, rows);
        self.cols = cols;
        self.rows = rows;
        self.cursor_row = self.cursor_row.min(rows.saturating_sub(1));
        self.cursor_col = self.cursor_col.min(cols.saturating_sub(1));
        self.saved_cursor = (
            self.saved_cursor.0.min(rows.saturating_sub(1)),
            self.saved_cursor.1.min(cols.saturating_sub(1)),
        );
        self.scroll_offset = if self.in_alternate_screen() {
            0
        } else {
            self.scroll_offset.min(self.scrollback_cells.len())
        };
        if let Some(sel) = self.selection {
            self.set_selection(sel);
        }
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

    fn shift_selection_on_top_evict(&mut self) {
        if let Some(sel) = self.selection {
            if sel.anchor.0 == 0 || sel.focus.0 == 0 {
                self.selection = None;
            } else {
                self.selection = Some(TerminalSelection {
                    anchor: (sel.anchor.0 - 1, sel.anchor.1),
                    focus: (sel.focus.0 - 1, sel.focus.1),
                });
            }
        }
    }

    fn enter_alternate_screen(&mut self) {
        if self.alt_saved.is_some() {
            return;
        }
        self.selection = None;
        let blank =
            vec![vec![TerminalCell::default(); usize::from(self.cols)]; usize::from(self.rows)];
        let primary_cells = std::mem::replace(&mut self.cells, blank);
        self.alt_saved = Some(AlternateBufferSnapshot {
            cells: primary_cells,
            cursor_row: self.cursor_row,
            cursor_col: self.cursor_col,
            saved_cursor: self.saved_cursor,
            active_fg: self.active_fg,
            active_bg: self.active_bg,
            active_bold: self.active_bold,
            active_inverse: self.active_inverse,
            scroll_offset: self.scroll_offset,
        });
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.saved_cursor = (0, 0);
        self.scroll_offset = 0;
        self.active_fg = None;
        self.active_bg = None;
        self.active_bold = false;
        self.active_inverse = false;
    }

    fn leave_alternate_screen(&mut self) {
        let Some(snapshot) = self.alt_saved.take() else {
            return;
        };
        self.selection = None;
        self.cells = resize_cell_grid(&snapshot.cells, self.cols, self.rows);
        self.cursor_row = snapshot.cursor_row.min(self.rows.saturating_sub(1));
        self.cursor_col = snapshot.cursor_col.min(self.cols.saturating_sub(1));
        self.saved_cursor = (
            snapshot.saved_cursor.0.min(self.rows.saturating_sub(1)),
            snapshot.saved_cursor.1.min(self.cols.saturating_sub(1)),
        );
        self.active_fg = snapshot.active_fg;
        self.active_bg = snapshot.active_bg;
        self.active_bold = snapshot.active_bold;
        self.active_inverse = snapshot.active_inverse;
        self.scroll_offset = snapshot.scroll_offset.min(self.scrollback_cells.len());
    }

    fn execute_dec_private_mode(&mut self, dec_params: &str, enable: bool) {
        for part in dec_params.split(';') {
            let Ok(mode) = part.parse::<u16>() else {
                continue;
            };
            match mode {
                25 => self.cursor_visible = enable,
                47 | 1047 | 1049 => {
                    if enable {
                        self.enter_alternate_screen();
                    } else {
                        self.leave_alternate_screen();
                    }
                }
                2004 => self.bracketed_paste = enable,
                _ => {}
            }
        }
    }

    fn line_feed(&mut self) {
        if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        } else if self.in_alternate_screen() {
            // Alternate screen suppresses primary scrollback eviction.
            let _ = self.cells.remove(0);
            self.shift_selection_on_top_evict();
            self.cells
                .push(vec![TerminalCell::default(); usize::from(self.cols)]);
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
                self.shift_selection_on_top_evict();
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
        if let Some(dec_params) = raw_params.strip_prefix('?') {
            if matches!(cmd, 'h' | 'l') {
                self.execute_dec_private_mode(dec_params, cmd == 'h');
            }
            return;
        }
        // Ignore secondary DA / non-DEC private prefixes (`>`, `<`, `=`) in standard CSI.
        if raw_params.starts_with(['>', '<', '=']) {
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
                    self.selection = None;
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
    session_name: String,
    screen: Vt100Screen,
    stream: Option<UnixStream>,
    link_state: SessionLinkState,
    composer: TextEditor,
    composer_focused: bool,
    composer_history: Vec<String>,
    composer_history_idx: Option<usize>,
    composer_stashed_draft: Option<String>,
    last_resize: Option<ResizeRequest>,
    telemetry: TelemetryStripData,
    show_agent_gauges: bool,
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
            session_name: session_id.clone(),
            session_id,
            screen,
            stream: None,
            link_state: SessionLinkState::Connected,
            composer: TextEditor::new(),
            composer_focused: false,
            composer_history: Vec::new(),
            composer_history_idx: None,
            composer_stashed_draft: None,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            show_agent_gauges: false,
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
            session_name: session_id.clone(),
            session_id,
            screen,
            stream: None,
            link_state: SessionLinkState::Connected,
            composer: TextEditor::new(),
            composer_focused: false,
            composer_history: Vec::new(),
            composer_history_idx: None,
            composer_stashed_draft: None,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            show_agent_gauges: false,
        })
    }

    /// Creates a completely blank `80x24` terminal pane for live mode (`OwO-Workshop/owo-core-v2#95`)
    /// with zero seeded demo lines, streaming 100% real `owo-ptyd` bytes once attached.
    #[must_use]
    pub fn default_empty_80x24(session_id: impl Into<String>) -> Self {
        let session_id = session_id.into();
        Self {
            session_name: session_id.clone(),
            session_id,
            screen: Vt100Screen::default_80x24(),
            stream: None,
            link_state: SessionLinkState::Connected,
            composer: TextEditor::new(),
            composer_focused: false,
            composer_history: Vec::new(),
            composer_history_idx: None,
            composer_stashed_draft: None,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            show_agent_gauges: false,
        }
    }

    /// Creates a completely blank `cols x rows` terminal pane for live mode with zero seeded lines.
    pub fn new_empty(
        session_id: impl Into<String>,
        cols: u16,
        rows: u16,
    ) -> Result<Self, TerminalError> {
        let session_id = session_id.into();
        Ok(Self {
            session_name: session_id.clone(),
            session_id,
            screen: Vt100Screen::new(cols, rows)?,
            stream: None,
            link_state: SessionLinkState::Connected,
            composer: TextEditor::new(),
            composer_focused: false,
            composer_history: Vec::new(),
            composer_history_idx: None,
            composer_stashed_draft: None,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            show_agent_gauges: false,
        })
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        let next = session_id.into();
        if self.session_name == self.session_id {
            self.session_name.clone_from(&next);
        }
        self.session_id = next;
    }

    /// Display name of the active session used in the composer placeholder.
    #[must_use]
    pub fn session_name(&self) -> &str {
        if self.session_name.trim().is_empty() {
            &self.session_id
        } else {
            &self.session_name
        }
    }

    /// Sets the active session display name shown in the multi-line composer placeholder.
    pub fn set_session_name(&mut self, name: impl Into<String>) {
        self.session_name = name.into();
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
        self.screen.clear_selection();
    }

    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.stream.is_some()
    }

    /// Returns the raw Unix file descriptor of the attached PTY `socketpair`, if any.
    #[must_use]
    pub fn attached_fd(&self) -> Option<i32> {
        self.stream.as_ref().map(AsRawFd::as_raw_fd)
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
    pub const fn composer(&self) -> &TextEditor {
        &self.composer
    }

    pub fn composer_mut(&mut self) -> &mut TextEditor {
        &mut self.composer
    }

    #[must_use]
    pub fn composer_draft(&self) -> &str {
        self.composer.text()
    }

    /// Replaces the composer draft buffer, placing the cursor at the end and clearing history nav.
    pub fn set_composer_draft(&mut self, draft: impl Into<String>) {
        self.composer.set_text(draft);
        self.composer_clear_history_nav();
    }

    #[must_use]
    pub const fn composer_cursor(&self) -> usize {
        self.composer.cursor()
    }

    pub fn set_composer_cursor(&mut self, byte_offset: usize) {
        self.composer.set_cursor(byte_offset);
    }

    pub fn composer_move_left(&mut self) {
        self.composer.move_left(false);
    }

    pub fn composer_move_right(&mut self) {
        self.composer.move_right(false);
    }

    #[must_use]
    pub const fn composer_focused(&self) -> bool {
        self.composer_focused
    }

    pub fn set_composer_focused(&mut self, focused: bool) {
        self.composer_focused = focused;
    }

    #[must_use]
    pub fn composer_history(&self) -> &[String] {
        &self.composer_history
    }

    /// Inserts a single character at the composer cursor, replacing any active selection.
    pub fn composer_insert_char(&mut self, ch: char) {
        self.composer.insert_char(ch);
        self.composer_clear_history_nav();
    }

    /// Inserts a newline (`\n`) at the composer cursor (`Shift+Enter`).
    pub fn composer_newline(&mut self) {
        self.composer_insert_char('\n');
    }

    /// Inserts a 2-space indent at the composer cursor (`Tab`).
    pub fn composer_insert_tab(&mut self) {
        self.push_composer_text("  ");
    }

    /// Deletes the active selection or the UTF-8 character immediately before the cursor (`Backspace`).
    pub fn composer_backspace(&mut self) {
        if self.composer.backspace() {
            self.composer_clear_history_nav();
        }
    }

    /// Deletes the active selection or the UTF-8 character immediately after the cursor (`Delete`).
    pub fn composer_delete_forward(&mut self) {
        if self.composer.delete_forward() {
            self.composer_clear_history_nav();
        }
    }

    /// Deletes the active selection or the previous word (`Option+Backspace`).
    pub fn composer_delete_word_backward(&mut self) {
        if self.composer.delete_word_backward() {
            self.composer_clear_history_nav();
        }
    }

    /// Deletes the active selection or back to visual line start (`Cmd+Backspace`).
    pub fn composer_delete_to_line_start(&mut self, max_cols: usize) {
        if self.composer.delete_to_line_start(max_cols) {
            self.composer_clear_history_nav();
        }
    }

    /// Returns the currently selected composer text, if any (`Cmd+C`).
    #[must_use]
    pub fn composer_copy_selection(&self) -> Option<String> {
        self.composer.selected_text().map(str::to_owned)
    }

    /// Cuts and returns the currently selected composer text, if any (`Cmd+X`).
    pub fn composer_cut_selection(&mut self) -> Option<String> {
        let cut = self.composer.cut_selection()?;
        self.composer_clear_history_nav();
        Some(cut)
    }

    /// Maps a logical viewport point inside the terminal pane to `(visual_row, visual_col, max_cols)`.
    #[must_use]
    pub fn composer_point_to_visual(&self, pane: Rect, pt: (f64, f64)) -> (usize, usize, usize) {
        let (geom, layout) = composer_geometry_for_pane(pane, &self.composer);
        let rel_row = if pt.1 <= geom.text_y {
            0
        } else {
            ((pt.1 - geom.text_y) / COMPOSER_LINE_HEIGHT).floor() as usize
        };
        let vis_row = (geom.start_row + rel_row).min(layout.line_count().saturating_sub(1));
        let vis_col = if pt.0 <= geom.text_x {
            0
        } else {
            ((pt.0 - geom.text_x) / COMPOSER_CELL_WIDTH).round() as usize
        };
        (vis_row, vis_col, geom.max_cols)
    }

    /// Submits the current non-blank composer draft (`Enter`), pushing it into `composer_history`.
    /// Returns `None` without modifying history when the draft is empty or whitespace-only.
    pub fn composer_submit(&mut self) -> Option<String> {
        if self.composer.text().trim().is_empty() {
            return None;
        }
        let submitted = self.composer.take_text();
        self.composer_clear_history_nav();
        if self.composer_history.len() >= MAX_COMPOSER_HISTORY {
            self.composer_history.remove(0);
        }
        self.composer_history.push(submitted.clone());
        Some(submitted)
    }

    /// Recalls the previous entry in `composer_history` (`Up`), stashing any live draft first.
    pub fn composer_history_prev(&mut self) -> bool {
        if self.composer_history.is_empty() {
            return false;
        }
        let next_idx = match self.composer_history_idx {
            None => {
                self.composer_stashed_draft = Some(self.composer.text().to_owned());
                self.composer_history.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        if let Some(entry) = self.composer_history.get(next_idx).cloned() {
            self.composer_history_idx = Some(next_idx);
            self.composer.set_text(entry);
            return true;
        }
        false
    }

    /// Moves forward in `composer_history` (`Down`), restoring the stashed live draft past the end.
    pub fn composer_history_next(&mut self) -> bool {
        let Some(idx) = self.composer_history_idx else {
            return false;
        };
        let next_idx = idx + 1;
        if let Some(entry) = self.composer_history.get(next_idx).cloned() {
            self.composer_history_idx = Some(next_idx);
            self.composer.set_text(entry);
        } else {
            self.composer_history_idx = None;
            let restored = self.composer_stashed_draft.take().unwrap_or_default();
            self.composer.set_text(restored);
        }
        true
    }

    /// Returns matching built-in `/slash` command hints when the composer starts with `/`.
    #[must_use]
    pub fn composer_slash_hints(&self) -> Vec<&'static str> {
        let trimmed = self.composer.text().trim_start();
        if !trimmed.starts_with('/') || trimmed.contains(['\n', '\r', ' ']) {
            return Vec::new();
        }
        let lower = trimmed.to_ascii_lowercase();
        COMPOSER_SLASH_COMMANDS
            .iter()
            .copied()
            .filter(|cmd| cmd.starts_with(lower.as_str()))
            .collect()
    }

    pub fn push_composer_text(&mut self, text: &str) {
        if text.is_empty() && !self.composer.has_selection() {
            return;
        }
        self.composer.insert_str(text);
        self.composer_clear_history_nav();
    }

    pub fn pop_composer_char(&mut self) {
        self.composer_backspace();
    }

    pub fn take_composer_draft(&mut self) -> String {
        self.composer_clear_history_nav();
        self.composer.take_text()
    }

    fn composer_clear_history_nav(&mut self) {
        self.composer_history_idx = None;
        self.composer_stashed_draft = None;
    }

    #[must_use]
    pub fn last_resize(&self) -> Option<&ResizeRequest> {
        self.last_resize.as_ref()
    }

    #[must_use]
    pub const fn telemetry(&self) -> &TelemetryStripData {
        &self.telemetry
    }

    /// Updates bottom `#v16Telemetry` values (`None` for `CTX`/`5H`/`7D` silently omits the bar
    /// unless `show_agent_gauges` is enabled).
    pub fn set_telemetry(&mut self, snapshot: TelemetryStripData) {
        self.telemetry = snapshot;
    }

    /// Whether the telemetry strip displays all 6 agent gauges (`CTX`/`5H`/`7D`/`CPU`/`RAM`/`SSD`).
    #[must_use]
    pub const fn show_agent_gauges(&self) -> bool {
        self.show_agent_gauges
    }

    /// Enables or disables 6-gauge agent telemetry mode (plain shell sessions keep 3 gauges).
    pub fn set_show_agent_gauges(&mut self, show: bool) {
        self.show_agent_gauges = show;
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

    /// Returns `true` when DEC bracketed paste mode (`?2004h`) is enabled on this PTY.
    #[must_use]
    pub const fn bracketed_paste(&self) -> bool {
        self.screen.bracketed_paste()
    }

    /// Writes clipboard/pasted text to the attached PTY, framing with `\x1b[200~...\x1b[201~`
    /// (with embedded markers stripped) when bracketed paste mode (`?2004h`) is enabled.
    pub fn send_paste(&mut self, text: &str) -> Result<usize, TerminalError> {
        if text.is_empty() {
            return Ok(0);
        }
        let payload = format_pty_paste(text, self.screen.bracketed_paste());
        self.send_input(&payload)
    }

    #[must_use]
    pub const fn selection(&self) -> Option<TerminalSelection> {
        self.screen.selection()
    }

    pub fn set_selection(&mut self, selection: TerminalSelection) {
        self.screen.set_selection(selection);
    }

    pub fn clear_selection(&mut self) {
        self.screen.clear_selection();
    }

    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        self.screen.selected_text()
    }

    /// Maps a logical viewport point inside `pane` to `(abs_row, col)` using the exact
    /// grid geometry of [`append_vt100_grid`].
    #[must_use]
    pub fn viewport_point_to_cell(&self, pane: Rect, pt: (f64, f64)) -> Option<(usize, u16)> {
        if !pt.0.is_finite() || !pt.1.is_finite() {
            return None;
        }
        let pane = sanitize_pane(pane);
        let (comp_geom, _) = composer_geometry_for_pane(pane, &self.composer);
        let vp = terminal_viewport_layout(
            pane,
            comp_geom.composer_rect,
            self.is_offline_banner_visible(),
        );
        let content = vp.grid_content_rect;
        let grid_x = content.x + TERM_PAD_X;
        let grid_y = content.y + TERM_PAD_Y;
        let grid_w = (content.width - TERM_PAD_X * 2.0).max(0.0);
        let grid_bottom = content.y + content.height - TERM_PAD_Y;
        let grid_h = (grid_bottom - grid_y).max(0.0);
        if grid_w < TERM_CELL_WIDTH || grid_h < TERM_LINE_HEIGHT {
            return None;
        }

        let vis_cols =
            ((grid_w / TERM_CELL_WIDTH).floor() as usize).min(usize::from(self.screen.cols()));
        let vis_rows =
            ((grid_h / TERM_LINE_HEIGHT).floor() as usize).min(usize::from(self.screen.rows()));
        if vis_cols == 0 || vis_rows == 0 {
            return None;
        }

        let vis_row = if pt.1 <= grid_y {
            0
        } else {
            (((pt.1 - grid_y) / TERM_LINE_HEIGHT).floor() as usize).min(vis_rows - 1)
        };
        let col = if pt.0 <= grid_x {
            0
        } else {
            (((pt.0 - grid_x) / TERM_CELL_WIDTH).floor() as usize).min(vis_cols - 1) as u16
        };
        let abs_row = self.screen.visible_row_to_abs(vis_row)?;
        Some((abs_row, col))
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

    /// Builds canonical center column quads by delegating to [`Self::append_terminal_scene`],
    /// preserving backwards compatibility with zero layout drift.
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
        let mut scene = RenderScene::new(
            (x + w).max(1.0).ceil() as u32,
            (y + h).max(1.0).ceil() as u32,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.mode,
        );
        let mut hits = Vec::new();
        self.append_terminal_scene(x, y, w, h, theme, &mut scene, &mut hits);
        if monitor_open {
            for quad in &mut scene.quads {
                if quad.id == "telemetry_bar" {
                    quad.color = theme.tokens.panel_2;
                    quad.border_color = Some(theme.tokens.accent);
                }
            }
        }
        scene.quads
    }

    /// Appends the full Variant `#16` Center Terminal, Multi-Line Composer, and `#v16Telemetry`
    /// Strip scene: flush `.v16-main.v16-frame`, `8px` backdrop-visible gap, and flush `30px`
    /// `.v16-telemetry.v16-frame` with 6 agent gauges or 3 shell gauges.
    // Pre-existing 8-parameter public signature locked for shell.rs compatibility.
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
        self.append_terminal_scene_with_focus(
            Rect::new(x, y, width, height),
            theme,
            !self.composer_focused,
            scene,
            hit_rects,
        );
    }

    /// Returns `true` when the offline/reconnecting link banner is shown above the VT100 grid.
    #[must_use]
    pub fn is_offline_banner_visible(&self) -> bool {
        self.telemetry.link_offline || self.link_state != SessionLinkState::Connected
    }

    /// Computes the exact VT100 `(cols, rows)` fitting `pane_rect` for this terminal's current
    /// composer height and offline banner visibility.
    #[must_use]
    pub fn grid_for_pane(&self, pane_rect: Rect) -> (u16, u16) {
        terminal_grid_for_pane(pane_rect, &self.composer, self.is_offline_banner_visible())
    }

    /// Appends the center terminal scene with explicit viewport focus state so callers can
    /// render a solid cursor + subtle active viewport border when driving the PTY directly,
    /// or a hollow outline cursor when composer, sidebars, or overlays hold keyboard focus.
    pub fn append_terminal_scene_with_focus(
        &self,
        pane_rect: Rect,
        theme: &ResolvedTheme,
        viewport_focused: bool,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_fun = theme.mode == DisplayMode::Fun;
        let pane = sanitize_pane(pane_rect);
        if pane.width <= 0.0 || pane.height <= 0.0 {
            return;
        }
        let viewport_focused = viewport_focused && !self.composer_focused;
        let main_rect = main_frame_rect(pane);
        let tele_rect = telemetry_frame_rect(pane);

        // Export full center-column hit_rect without painting an opaque quad over the 8px gap.
        hit_rects.push(LayoutRect {
            id: "terminal_pane".into(),
            x: pane.x,
            y: pane.y,
            width: pane.width,
            height: pane.height,
            kind: Some("terminal".into()),
            extra: serde_json::Map::new(),
        });

        if main_rect.height > 0.0 {
            let main_frame = SceneQuad::v16_frame(
                "terminal_main_frame",
                main_rect,
                t.term_bg,
                t.border,
                is_fun,
            )
            .with_z_layer(Z_PANEL);
            scene.push_quad(main_frame);

            let (comp_geom, comp_layout) = composer_geometry_for_pane(pane, &self.composer);
            let show_offline = self.is_offline_banner_visible();
            let vp = terminal_viewport_layout(pane, comp_geom.composer_rect, show_offline);
            let viewport_rect = vp.viewport_rect;

            hit_rects.push(LayoutRect {
                id: "terminal_viewport".into(),
                x: viewport_rect.x,
                y: viewport_rect.y,
                width: viewport_rect.width,
                height: viewport_rect.height,
                kind: Some("terminal_viewport".into()),
                extra: serde_json::Map::new(),
            });

            if viewport_focused && vp.banner_rect.width > 0.0 && vp.banner_rect.height > 0.0 {
                let focus_accent = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 140);
                scene.push_quad(
                    SceneQuad::new(
                        "terminal_viewport_focus_border",
                        "decoration",
                        vp.banner_rect.x,
                        vp.banner_rect.y,
                        vp.banner_rect.width,
                        vp.banner_rect.height,
                        ColorRgba::rgba(0, 0, 0, 0),
                    )
                    .with_border(focus_accent, 1.5)
                    .with_z_layer(Z_PANEL),
                );
            }
            if vp.banner_h > 0.0 {
                append_offline_banner(
                    vp.banner_rect,
                    vp.banner_h,
                    self.link_state,
                    theme,
                    scene,
                    hit_rects,
                );
            }

            if vp.grid_content_rect.width > 0.0 {
                append_vt100_grid(
                    &self.screen,
                    vp.grid_content_rect,
                    viewport_focused,
                    theme,
                    scene,
                );
            }

            append_composer(
                self,
                &comp_geom,
                &comp_layout,
                main_rect,
                theme,
                scene,
                hit_rects,
            );
        }

        append_telemetry_strip(
            &self.telemetry,
            self.show_agent_gauges,
            tele_rect,
            is_fun,
            theme,
            scene,
            hit_rects,
        );
    }
}

const TERM_FONT_SIZE: f64 = 13.0;
const TERM_LINE_HEIGHT: f64 = 21.0;
// Exact `0xProto` monospace advance (`620 / 1000` em * `13.0px`) so cell bg quads and cursor align with CoreText glyphs.
const TERM_CELL_WIDTH: f64 = 8.06;
const TERM_PAD_X: f64 = 16.0;
const TERM_PAD_Y: f64 = 14.0;
// Fixed 2px inset keeps `terminal_reconnect` hit rect identical across Boring & Fun (§3.4).
const FRAME_CONTENT_INSET: f64 = 2.0;
const OFFLINE_BANNER_HEIGHT: f64 = 28.0;
const OFFLINE_BANNER_MIN_HEIGHT: f64 = 18.0;
const MAX_TERMINAL_COLS: u32 = 320;
const MAX_TERMINAL_ROWS: u32 = 200;

#[derive(Debug, Clone, Copy, PartialEq)]
struct TerminalViewportLayout {
    viewport_rect: Rect,
    banner_rect: Rect,
    banner_h: f64,
    grid_content_rect: Rect,
}

fn offline_banner_height(show_offline: bool, content_w: f64, viewport_inner_h: f64) -> f64 {
    if !show_offline || content_w <= 0.0 {
        return 0.0;
    }
    let h = OFFLINE_BANNER_HEIGHT.min(viewport_inner_h);
    if h < OFFLINE_BANNER_MIN_HEIGHT {
        0.0
    } else {
        h
    }
}

fn terminal_viewport_layout(
    pane: Rect,
    composer_rect: Rect,
    show_offline: bool,
) -> TerminalViewportLayout {
    let main_rect = main_frame_rect(pane);
    let viewport_rect = Rect::new(
        main_rect.x,
        main_rect.y,
        main_rect.width,
        (composer_rect.y - main_rect.y).max(0.0),
    );
    let content_w = (viewport_rect.width - FRAME_CONTENT_INSET * 2.0).max(0.0);
    let viewport_inner_h = (viewport_rect.height - FRAME_CONTENT_INSET).max(0.0);
    let banner_rect = Rect::new(
        viewport_rect.x + FRAME_CONTENT_INSET,
        viewport_rect.y + FRAME_CONTENT_INSET,
        content_w,
        viewport_inner_h,
    );
    let banner_h = offline_banner_height(show_offline, content_w, viewport_inner_h);
    let grid_content_rect = Rect::new(
        viewport_rect.x + FRAME_CONTENT_INSET,
        viewport_rect.y + FRAME_CONTENT_INSET + banner_h,
        content_w,
        (viewport_inner_h - banner_h).max(0.0),
    );
    TerminalViewportLayout {
        viewport_rect,
        banner_rect,
        banner_h,
        grid_content_rect,
    }
}

/// Computes the exact VT100 `(cols, rows)` that fit inside `pane` without clipping
/// at the renderer's `21.0px` line height (`TERM_LINE_HEIGHT`), accounting for the
/// telemetry strip, dynamic multi-line composer height, frame inset, offline banner,
/// and terminal grid padding.
#[must_use]
pub fn terminal_grid_for_pane(pane: Rect, composer: &TextEditor, show_offline: bool) -> (u16, u16) {
    let pane = sanitize_pane(pane);
    let (comp_geom, _) = composer_geometry_for_pane(pane, composer);
    let vp = terminal_viewport_layout(pane, comp_geom.composer_rect, show_offline);
    let content = vp.grid_content_rect;
    let grid_x = content.x + TERM_PAD_X;
    let grid_y = content.y + TERM_PAD_Y;
    let grid_w = (content.width - TERM_PAD_X * 2.0).max(0.0);
    let grid_right = grid_x + grid_w;
    let grid_bottom = content.y + content.height - TERM_PAD_Y;
    let grid_h = (grid_bottom - grid_y).max(0.0);

    let mut cols = ((grid_w / TERM_CELL_WIDTH).floor().max(0.0) as u32).min(MAX_TERMINAL_COLS);
    while cols > 1 && grid_x + f64::from(cols - 1) * TERM_CELL_WIDTH + TERM_CELL_WIDTH > grid_right
    {
        cols -= 1;
    }

    let mut rows = ((grid_h / TERM_LINE_HEIGHT).floor().max(0.0) as u32).min(MAX_TERMINAL_ROWS);
    while rows > 1
        && grid_y + f64::from(rows - 1) * TERM_LINE_HEIGHT + TERM_LINE_HEIGHT > grid_bottom
    {
        rows -= 1;
    }

    (cols.max(1) as u16, rows.max(1) as u16)
}

const COMPOSER_FONT_SIZE: f64 = 12.0;
pub const COMPOSER_LINE_HEIGHT: f64 = 18.0;
// Exact `0xProto` monospace advance (`620 / 1000` em * `12.0px`) for live caret & hit-test placement.
pub const COMPOSER_CELL_WIDTH: f64 = 7.44;
const COMPOSER_MIN_LINES: usize = 2;
const COMPOSER_MAX_LINES: usize = 4;
const COMPOSER_DIVIDER_H: f64 = 2.0;
const COMPOSER_PAD_X: f64 = 10.0;
const COMPOSER_PAD_Y: f64 = 8.0;
const TEXTAREA_BORDER: f64 = 2.0;
const TEXTAREA_PAD_X: f64 = 10.0;
const TEXTAREA_PAD_Y: f64 = 8.0;

/// Single source of truth for composer textarea coordinates, column budget, and visible scroll slice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComposerTextGeometry {
    pub composer_rect: Rect,
    pub textarea_rect: Rect,
    pub text_x: f64,
    pub text_y: f64,
    pub text_w: f64,
    pub text_bottom: f64,
    pub max_cols: usize,
    pub start_row: usize,
    pub end_row: usize,
}

/// Computes the exact monospace column budget of the composer textarea for a given `main_width`.
#[must_use]
pub fn composer_max_cols_for_width(main_width: f64) -> usize {
    let ta_w = (main_width - 4.0 - COMPOSER_PAD_X * 2.0).max(0.0);
    let text_w = (ta_w - (TEXTAREA_BORDER + TEXTAREA_PAD_X) * 2.0).max(0.0);
    ((text_w / COMPOSER_CELL_WIDTH).floor() as usize).max(1)
}

fn composer_height_for_lines(is_empty: bool, wrapped_lines: usize, main_height: f64) -> f64 {
    let line_count = if is_empty {
        COMPOSER_MIN_LINES
    } else {
        wrapped_lines.clamp(COMPOSER_MIN_LINES, COMPOSER_MAX_LINES)
    };
    let desired = COMPOSER_DIVIDER_H
        + COMPOSER_PAD_Y * 2.0
        + TEXTAREA_BORDER * 2.0
        + TEXTAREA_PAD_Y * 2.0
        + (line_count as f64) * COMPOSER_LINE_HEIGHT
        + 2.0;
    let available = (main_height - 4.0).max(0.0);
    let max_h = (available * 0.45).max(36.0).min(available);
    desired.min(max_h)
}

/// Computes shared composer geometry and wrapped layout for both rendering and pointer hit-testing.
#[must_use]
pub fn composer_geometry_for_pane(
    pane: Rect,
    composer: &TextEditor,
) -> (ComposerTextGeometry, WrappedLayout) {
    let main_rect = main_frame_rect(pane);
    let max_cols = composer_max_cols_for_width(main_rect.width);
    let layout = composer.layout(max_cols);
    let composer_h =
        composer_height_for_lines(composer.is_empty(), layout.line_count(), main_rect.height);
    let composer_top = (main_rect.bottom() - composer_h).max(main_rect.y);
    let composer_rect = Rect::new(
        main_rect.x,
        composer_top,
        main_rect.width,
        (main_rect.bottom() - composer_top).max(0.0),
    );
    let comp_fill_y = composer_rect.y + COMPOSER_DIVIDER_H;
    let ta_x = main_rect.x + 2.0 + COMPOSER_PAD_X;
    let ta_y = comp_fill_y + COMPOSER_PAD_Y;
    let ta_w = (main_rect.width - 4.0 - COMPOSER_PAD_X * 2.0).max(0.0);
    let ta_h = (main_rect.bottom() - 2.0 - COMPOSER_PAD_Y - ta_y).max(0.0);
    let text_x = ta_x + TEXTAREA_BORDER + TEXTAREA_PAD_X;
    let text_y = ta_y + TEXTAREA_BORDER + TEXTAREA_PAD_Y;
    let text_w = (ta_w - (TEXTAREA_BORDER + TEXTAREA_PAD_X) * 2.0).max(0.0);
    let text_bottom = ta_y + ta_h - TEXTAREA_BORDER;

    let total_lines = layout.line_count();
    let (caret_row, _) = layout.byte_to_visual(composer.cursor());
    let end_row = if total_lines <= COMPOSER_MAX_LINES {
        total_lines
    } else {
        (caret_row + 1).max(COMPOSER_MAX_LINES).min(total_lines)
    };
    let start_row = end_row.saturating_sub(COMPOSER_MAX_LINES);

    (
        ComposerTextGeometry {
            composer_rect,
            textarea_rect: Rect::new(ta_x, ta_y, ta_w, ta_h),
            text_x,
            text_y,
            text_w,
            text_bottom,
            max_cols,
            start_row,
            end_row,
        },
        layout,
    )
}

fn append_offline_banner(
    rect: Rect,
    banner_h: f64,
    link_state: SessionLinkState,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let Rect {
        x,
        y,
        width: w,
        height: _,
    } = rect;
    if banner_h < OFFLINE_BANNER_MIN_HEIGHT {
        return;
    }
    let t = &theme.tokens;
    let (bg_color, accent_color) = if link_state == SessionLinkState::Reconnecting {
        (ColorRgba::rgba(56, 189, 248, 31), t.accent)
    } else {
        (ColorRgba::rgba(245, 158, 11, 31), t.warn)
    };
    scene.push_quad(
        SceneQuad::new(
            "terminal_link_banner",
            "decoration",
            x,
            y,
            w,
            banner_h,
            bg_color,
        )
        .with_z_layer(Z_PANEL),
    );
    scene.push_quad(
        SceneQuad::new(
            "terminal_link_banner_border",
            "decoration",
            x,
            y + banner_h - 2.0,
            w,
            2.0,
            accent_color,
        )
        .with_z_layer(Z_PANEL),
    );

    if w < 64.0 {
        return;
    }

    let btn_w = 88.0_f64.min((w * 0.3).max(48.0)).min((w - 16.0).max(0.0));
    let btn_h = (banner_h - 8.0).max(16.0);
    let btn_x = (x + w - btn_w - 8.0).max(x + 8.0);
    let btn_y = y + (banner_h - 2.0 - btn_h) * 0.5;
    let btn_quad = SceneQuad::new(
        "terminal_reconnect",
        "button",
        btn_x,
        btn_y,
        btn_w,
        btn_h,
        t.panel,
    )
    .with_border(accent_color, 1.0)
    .with_z_layer(Z_PANEL);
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
            color: accent_color,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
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
        z_layer: Z_PANEL,
    });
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
    solid: bool,
) {
    if cursor_x + TERM_CELL_WIDTH <= grid_right && cursor_y + TERM_LINE_HEIGHT <= grid_bottom {
        let quad = if solid {
            SceneQuad::new(
                "terminal_cursor",
                "decoration",
                cursor_x,
                cursor_y,
                TERM_CELL_WIDTH,
                TERM_LINE_HEIGHT,
                accent,
            )
            .with_z_layer(Z_PANEL)
        } else {
            SceneQuad::new(
                "terminal_cursor",
                "decoration",
                cursor_x,
                cursor_y,
                TERM_CELL_WIDTH,
                TERM_LINE_HEIGHT,
                ColorRgba::rgba(0, 0, 0, 0),
            )
            .with_border(accent, 1.5)
            .with_z_layer(Z_PANEL)
        };
        scene.push_quad(quad);
    }
}

fn append_vt100_grid(
    screen: &Vt100Screen,
    rect: Rect,
    viewport_focused: bool,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
) {
    let Rect {
        x: inner_x,
        y: content_y,
        width: inner_w,
        height: content_h,
    } = rect;
    let t = &theme.tokens;
    let grid_x = inner_x + TERM_PAD_X;
    let grid_y = content_y + TERM_PAD_Y;
    let grid_w = inner_w - TERM_PAD_X * 2.0;
    let grid_right = grid_x + grid_w;
    let grid_bottom = content_y + content_h - TERM_PAD_Y;
    if grid_w < TERM_CELL_WIDTH || grid_y + TERM_LINE_HEIGHT > grid_bottom {
        return;
    }

    let row_count = usize::from(screen.rows());
    let (raw_row, raw_col) = screen.cursor();
    let cur_row = raw_row.min(screen.rows().saturating_sub(1));
    let cur_col = raw_col.min(screen.cols().saturating_sub(1));
    let live_cursor = screen.scroll_offset() == 0;
    let show_cursor = live_cursor && screen.cursor_visible();

    let is_empty_buffer = live_cursor
        && !screen.in_alternate_screen()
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
            z_layer: Z_PANEL,
        });
        if show_cursor {
            // Place the empty-state cursor on row 1 so it never collides with muted `$` on row 0.
            push_cursor_quad(
                scene,
                grid_x,
                grid_y + TERM_LINE_HEIGHT,
                grid_right,
                grid_bottom,
                t.accent,
                viewport_focused,
            );
        }
        return;
    }

    let normalized_sel = screen.selection().map(TerminalSelection::normalized);
    let sel_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 96);

    for row_idx in 0..row_count {
        let row_y = grid_y + (row_idx as f64) * TERM_LINE_HEIGHT;
        if row_y + TERM_LINE_HEIGHT > grid_bottom {
            break;
        }
        let Some(row_cells) = screen.viewport_row(row_idx) else {
            continue;
        };

        let is_cursor_row = show_cursor && row_idx == usize::from(cur_row);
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
            let first_cursor = viewport_focused && is_cursor_row && col == cursor_col_idx;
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
                let next_cursor = viewport_focused && is_cursor_row && col == cursor_col_idx;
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
                    scene.push_quad(
                        SceneQuad::new(
                            format!("term_bg_{row_idx}_{start_col}"),
                            "decoration",
                            run_x,
                            row_y,
                            clipped_w,
                            TERM_LINE_HEIGHT,
                            bg_color,
                        )
                        .with_z_layer(Z_PANEL),
                    );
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
                    z_layer: Z_PANEL,
                });
            }
        }

        if let Some(((s_row, s_col), (e_row, e_col))) = normalized_sel {
            if let Some(abs_row) = screen.visible_row_to_abs(row_idx) {
                if abs_row >= s_row && abs_row <= e_row {
                    let c0 = if abs_row == s_row {
                        usize::from(s_col)
                    } else {
                        0
                    };
                    let c1 = if abs_row == e_row {
                        usize::from(e_col)
                    } else {
                        usize::from(screen.cols()).saturating_sub(1)
                    };
                    if c0 <= c1 {
                        let sel_x = grid_x + (c0 as f64) * TERM_CELL_WIDTH;
                        let sel_w = (((c1 - c0 + 1) as f64) * TERM_CELL_WIDTH)
                            .min((grid_right - sel_x).max(0.0));
                        if sel_x < grid_right && sel_w > 0.0 {
                            scene.push_quad(
                                SceneQuad::new(
                                    format!("terminal_sel_{row_idx}"),
                                    "decoration",
                                    sel_x,
                                    row_y,
                                    sel_w,
                                    TERM_LINE_HEIGHT,
                                    sel_color,
                                )
                                .with_z_layer(Z_PANEL),
                            );
                        }
                    }
                }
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
                viewport_focused,
            );
        }
    }
}

fn append_composer(
    term: &PtyStreamTerminal,
    geom: &ComposerTextGeometry,
    layout: &WrappedLayout,
    main_rect: Rect,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let t = &theme.tokens;
    let is_fun = theme.mode == DisplayMode::Fun;
    let composer_rect = geom.composer_rect;
    let frame_inset = if is_fun { 2.0 } else { 1.0 };
    let inner_x = main_rect.x + frame_inset;
    let inner_w = (main_rect.width - frame_inset * 2.0).max(0.0);

    // Export layout-invariant hit_rect covering the entire composer region inside .v16-main (§3.4).
    if composer_rect.height > 0.0 {
        hit_rects.push(LayoutRect {
            id: "terminal_composer".into(),
            x: composer_rect.x,
            y: composer_rect.y,
            width: composer_rect.width,
            height: composer_rect.height,
            kind: Some("composer".into()),
            extra: serde_json::Map::new(),
        });
    }

    if composer_rect.height < COMPOSER_DIVIDER_H + frame_inset || inner_w <= 0.0 {
        return;
    }

    // Flush 2px solid theme.tokens.border horizontal divider.
    scene.push_quad(
        SceneQuad::new(
            "terminal_composer_divider",
            "decoration",
            inner_x,
            composer_rect.y,
            inner_w,
            COMPOSER_DIVIDER_H,
            t.border,
        )
        .with_z_layer(Z_PANEL),
    );

    // Multi-line composer container (`panel_2`, flush inside .v16-main outer border).
    let comp_fill_y = composer_rect.y + COMPOSER_DIVIDER_H;
    let comp_fill_h = (main_rect.bottom() - frame_inset - comp_fill_y).max(0.0);
    if comp_fill_h <= 0.0 {
        return;
    }
    scene.push_quad(
        SceneQuad::new(
            "terminal_composer",
            "composer",
            inner_x,
            comp_fill_y,
            inner_w,
            comp_fill_h,
            t.panel_2,
        )
        .with_z_layer(Z_PANEL),
    );

    // Inner recessed textarea frame (`8px 10px` padding, `2px solid` border, `theme.tokens.bg` fill).
    let Rect {
        x: ta_x,
        y: ta_y,
        width: ta_w,
        height: ta_h,
    } = geom.textarea_rect;
    if ta_w < 16.0 || ta_h < 16.0 {
        return;
    }
    let ta_border = if term.composer_focused {
        t.accent
    } else {
        t.border
    };
    scene.push_quad(
        SceneQuad::new(
            "terminal_composer_input",
            "decoration",
            ta_x,
            ta_y,
            ta_w,
            ta_h,
            t.bg,
        )
        .with_border(ta_border, TEXTAREA_BORDER)
        .with_z_layer(Z_PANEL),
    );

    let text_x = geom.text_x;
    let text_y = geom.text_y;
    let text_w = geom.text_w;
    let text_bottom = geom.text_bottom;
    if text_w < 8.0 || text_y + 10.0 > text_bottom {
        return;
    }
    let text_right = text_x + text_w;

    if term.composer.is_empty() {
        scene.push_text(SceneText {
            id: "terminal_composer_text".into(),
            x: text_x,
            y: text_y,
            width: text_w,
            height: COMPOSER_LINE_HEIGHT,
            text: format!(
                "Type command or multi-line prompt for {}...",
                term.session_name()
            ),
            font_size: COMPOSER_FONT_SIZE,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        });
        if term.composer_focused {
            scene.push_quad(
                SceneQuad::new(
                    "terminal_composer_caret",
                    "decoration",
                    text_x,
                    text_y + 1.5,
                    2.0,
                    15.0,
                    t.accent,
                )
                .with_z_layer(Z_PANEL),
            );
        }
        return;
    }

    let start_row = geom.start_row;
    let end_row = geom.end_row;

    // Crisp selection highlight quads behind selected visual spans.
    if let Some(sel_range) = term.composer.selection_range() {
        let sel_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 90);
        for (vrow, start_col, end_col) in layout.selection_spans(sel_range) {
            if vrow < start_row || vrow >= end_row || end_col <= start_col {
                continue;
            }
            let vis_idx = vrow - start_row;
            let sel_y = text_y + (vis_idx as f64) * COMPOSER_LINE_HEIGHT + 1.0;
            if sel_y + 10.0 > text_bottom {
                break;
            }
            let sel_x = text_x + (start_col as f64) * COMPOSER_CELL_WIDTH;
            let sel_w = (((end_col - start_col) as f64) * COMPOSER_CELL_WIDTH)
                .min((text_right - sel_x).max(0.0));
            let sel_h = (COMPOSER_LINE_HEIGHT - 2.0).min((text_bottom - sel_y).max(0.0));
            if sel_w > 0.0 && sel_h > 0.0 {
                scene.push_quad(
                    SceneQuad::new(
                        format!("terminal_composer_sel_{vis_idx}"),
                        "decoration",
                        sel_x,
                        sel_y,
                        sel_w,
                        sel_h,
                        sel_color,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }
        }
    }

    let visible = layout.lines().get(start_row..end_row).unwrap_or_default();
    for (idx, line) in visible.iter().enumerate() {
        let line_y = text_y + (idx as f64) * COMPOSER_LINE_HEIGHT;
        if line_y + 10.0 > text_bottom {
            break;
        }
        scene.push_text(SceneText {
            id: if idx == 0 {
                "terminal_composer_text".into()
            } else {
                format!("terminal_composer_text_{idx}")
            },
            x: text_x,
            y: line_y,
            width: text_w,
            height: COMPOSER_LINE_HEIGHT,
            text: line.display.clone(),
            font_size: COMPOSER_FONT_SIZE,
            bold: false,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        });
    }

    // Live caret placed at exact wrapped `(visual_row, visual_col)` only while composer has focus.
    if term.composer_focused {
        let (caret_row, caret_col) = layout.byte_to_visual(term.composer.cursor());
        let visible_caret_row = caret_row
            .saturating_sub(start_row)
            .min(COMPOSER_MAX_LINES - 1);
        let caret_x =
            (text_x + (caret_col as f64) * COMPOSER_CELL_WIDTH).min((text_right - 2.0).max(text_x));
        let caret_y = text_y + (visible_caret_row as f64) * COMPOSER_LINE_HEIGHT + 1.5;
        if caret_y + 12.0 <= text_bottom {
            scene.push_quad(
                SceneQuad::new(
                    "terminal_composer_caret",
                    "decoration",
                    caret_x,
                    caret_y,
                    2.0,
                    15.0,
                    t.accent,
                )
                .with_z_layer(Z_PANEL),
            );
        }
    }
}

#[derive(Clone, Copy)]
enum TelemetryTone {
    Accent,
    Ok,
}

fn append_telemetry_strip(
    telemetry: &TelemetryStripData,
    show_agent_gauges: bool,
    rect: Rect,
    is_fun: bool,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let Rect {
        x,
        y,
        width: w,
        height: h,
    } = rect;
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let t = &theme.tokens;
    let mut bar_quad = SceneQuad::v16_frame("telemetry_bar", rect, t.panel, t.border, is_fun)
        .with_z_layer(Z_PANEL);
    bar_quad.kind = "telemetry_bar".into();
    hit_rects.push(bar_quad.to_layout_rect());
    scene.push_quad(bar_quad);
    if is_fun {
        crate::biome_art::append_biome_frame_texture(scene, &theme.palette_id, rect, Z_PANEL);
    }

    let mut items: Vec<(&'static str, u8, TelemetryTone)> = Vec::with_capacity(6);
    if show_agent_gauges {
        items.push(("CTX", telemetry.ctx_pct.unwrap_or(0), TelemetryTone::Accent));
        items.push(("5H", telemetry.five_h_pct.unwrap_or(0), TelemetryTone::Ok));
        items.push(("7D", telemetry.seven_d_pct.unwrap_or(0), TelemetryTone::Ok));
    } else {
        if let Some(v) = telemetry.ctx_pct {
            items.push(("CTX", v, TelemetryTone::Accent));
        }
        if let Some(v) = telemetry.five_h_pct {
            items.push(("5H", v, TelemetryTone::Ok));
        }
        if let Some(v) = telemetry.seven_d_pct {
            items.push(("7D", v, TelemetryTone::Ok));
        }
    }
    items.push(("CPU", telemetry.cpu_pct, TelemetryTone::Ok));
    items.push(("RAM", telemetry.ram_pct, TelemetryTone::Accent));
    items.push(("SSD", telemetry.ssd_pct, TelemetryTone::Accent));

    let pad_x = 12.0;
    let gap = 10.0;
    let count = items.len() as f64;
    let usable_w = w - pad_x * 2.0 - gap * (count - 1.0);
    let col_w = usable_w / count;
    if h < 20.0 || col_w < 8.0 {
        return;
    }

    let track_bg = if contrast_on(t.panel) == ColorRgba::rgb(0x10, 0x14, 0x1c) {
        ColorRgba::rgba(16, 24, 40, 28)
    } else {
        ColorRgba::rgba(255, 255, 255, 26)
    };

    for (idx, (label, raw_pct, base_tone)) in items.iter().enumerate() {
        let pct = (*raw_pct).min(100);
        let col_x = x + pad_x + (idx as f64) * (col_w + gap);
        let slug = label.to_ascii_lowercase();
        let text_y = y + 5.0;

        scene.push_text(SceneText {
            id: format!("telemetry_label_{slug}"),
            x: col_x,
            y: text_y,
            width: col_w,
            height: 12.0,
            text: (*label).to_owned(),
            font_size: 10.0,
            bold: true,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        });
        scene.push_text(SceneText {
            id: format!("telemetry_value_{slug}"),
            x: col_x,
            y: text_y,
            width: col_w,
            height: 12.0,
            text: format!("{pct}%"),
            font_size: 10.0,
            bold: true,
            color: t.text,
            align: TextAlign::Right,
            z_layer: Z_PANEL,
        });

        let track_y = (y + h - 10.0).max(text_y + 12.0);
        let track_h = 3.0;
        scene.push_quad(
            SceneQuad::new(
                format!("telemetry_track_{slug}"),
                "decoration",
                col_x,
                track_y,
                col_w,
                track_h,
                track_bg,
            )
            .with_z_layer(Z_PANEL),
        );

        let frac = f64::from(pct) / 100.0;
        let fill_w = if pct == 0 {
            0.0
        } else {
            (col_w * frac).max(2.0).min(col_w)
        };
        if fill_w > 0.0 {
            scene.push_quad(
                SceneQuad::new(
                    format!("telemetry_fill_{slug}"),
                    "decoration",
                    col_x,
                    track_y,
                    fill_w,
                    track_h,
                    telemetry_gauge_color(pct, *base_tone, theme),
                )
                .with_z_layer(Z_PANEL),
            );
        }
    }
}

fn telemetry_gauge_color(pct: u8, base_tone: TelemetryTone, theme: &ResolvedTheme) -> ColorRgba {
    if pct > 85 {
        theme.tokens.err
    } else if pct > 70 {
        theme.tokens.warn
    } else {
        match base_tone {
            TelemetryTone::Accent => theme.tokens.accent,
            TelemetryTone::Ok => theme.tokens.ok,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME};

    #[test]
    fn terminal_grid_for_pane_matches_rendered_rows_without_clipping() -> Result<(), TerminalError>
    {
        let registry = PaletteRegistry::new();
        let theme = registry.resolve(
            DisplayMode::Boring,
            DEFAULT_BORING_PALETTE,
            DEFAULT_FUN_BIOME,
            false,
        );
        let panes = [
            Rect::new(304.0, 68.0, 784.0, 820.0), // 1440x900 right panel open
            Rect::new(304.0, 68.0, 1112.0, 820.0), // 1440x900 right panel closed
            Rect::new(304.0, 68.0, 624.0, 720.0), // 1280x800 right panel open
            Rect::new(304.0, 68.0, 952.0, 720.0), // 1280x800 right panel closed
            Rect::new(304.0, 68.0, 624.0, 640.0), // 1280x720 right panel open
        ];
        let composer_samples = [
            "",
            "line1\nline2",
            "line1\nline2\nline3",
            "line1\nline2\nline3\nline4",
            "line1\nline2\nline3\nline4\nline5",
        ];

        for pane in panes {
            for draft in composer_samples {
                for show_offline in [false, true] {
                    let mut term = PtyStreamTerminal::default_empty_80x24("grid-check");
                    if !draft.is_empty() {
                        term.push_composer_text(draft);
                    }
                    let mut tele = *term.telemetry();
                    tele.link_offline = show_offline;
                    term.set_telemetry(tele);

                    let (cols, rows) = term.grid_for_pane(pane);
                    assert_eq!(
                        (cols, rows),
                        terminal_grid_for_pane(pane, term.composer(), show_offline)
                    );
                    let _ = term.resize(cols, rows)?;

                    let last_row = rows.saturating_sub(1);
                    let marker = "ROW_END";
                    let seq = format!("\x1b[2J\x1b[{rows};1H{marker}\x1b[{rows};{cols}H");
                    term.screen_mut().feed_bytes(seq.as_bytes());

                    let mut scene = RenderScene::new(
                        1_440,
                        900,
                        1.0,
                        theme.tokens.bg,
                        theme.skin.clone(),
                        theme.mode,
                    );
                    let mut hit_rects = Vec::new();
                    term.append_terminal_scene_with_focus(
                        pane,
                        &theme,
                        true,
                        &mut scene,
                        &mut hit_rects,
                    );

                    let vp = hit_rects.iter().find(|r| r.id == "terminal_viewport");
                    assert!(vp.is_some(), "missing terminal_viewport hit rect");
                    let expected_id = format!("term_run_{last_row}_0");
                    let row_node = scene
                        .texts
                        .iter()
                        .find(|t| t.id == expected_id && t.text.contains(marker));
                    assert!(
                        row_node.is_some(),
                        "row {last_row} clipped for pane={pane:?} draft={draft:?} offline={show_offline} grid={cols}x{rows}"
                    );
                    if let (Some(node), Some(vp)) = (row_node, vp) {
                        assert!(
                            node.y >= vp.y && node.y + node.height <= vp.y + vp.height,
                            "row {last_row} outside terminal_viewport for pane={pane:?}"
                        );
                    }
                    let cursor = scene.quads.iter().find(|q| q.id == "terminal_cursor");
                    assert!(
                        cursor.is_some(),
                        "cursor at ({last_row}, {}) clipped for pane={pane:?} draft={draft:?} offline={show_offline}",
                        cols.saturating_sub(1)
                    );

                    // Verify `rows` is the exact maximum: row index `rows` must NOT render.
                    let _ = term.resize(cols, rows + 1)?;
                    let extra_seq = format!("\x1b[2J\x1b[{};1HEXTRA_ROW", rows + 1);
                    term.screen_mut().feed_bytes(extra_seq.as_bytes());
                    let mut extra_scene = RenderScene::new(
                        1_440,
                        900,
                        1.0,
                        theme.tokens.bg,
                        theme.skin.clone(),
                        theme.mode,
                    );
                    let mut extra_hits = Vec::new();
                    term.append_terminal_scene_with_focus(
                        pane,
                        &theme,
                        true,
                        &mut extra_scene,
                        &mut extra_hits,
                    );
                    assert!(
                        !extra_scene
                            .texts
                            .iter()
                            .any(|t| t.text.contains("EXTRA_ROW")),
                        "row {rows} unexpectedly fit for pane={pane:?} draft={draft:?} offline={show_offline}"
                    );
                }
            }
        }
        Ok(())
    }
}
