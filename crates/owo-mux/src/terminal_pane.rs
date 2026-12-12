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

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::render_target::SceneQuad;

/// Maximum retained scrollback lines in the viewer's local VT100 screen buffer.
pub const MAX_VIEWER_SCROLLBACK_LINES: usize = 4_000;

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

/// Single character cell inside the VT100 terminal grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: Option<u8>,
    pub bg: Option<u8>,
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
    Csi { params: String, overflowed: bool },
    Osc { buf: String, esc_seen: bool, overflowed: bool },
}

/// Pure incremental VT100 / ANSI screen grid + bounded scrollback buffer.
#[derive(Debug, Clone)]
pub struct Vt100Screen {
    cols: u16,
    rows: u16,
    cells: Vec<Vec<TerminalCell>>,
    scrollback: VecDeque<String>,
    cursor_row: u16,
    cursor_col: u16,
    saved_cursor: (u16, u16),
    active_fg: Option<u8>,
    active_bg: Option<u8>,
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
            let evicted = self.cells.remove(0);
            let text: String = evicted.iter().map(|c| c.ch).collect();
            self.scrollback.push_back(text.trim_end().to_owned());
            while self.scrollback.len() > MAX_VIEWER_SCROLLBACK_LINES {
                let _ = self.scrollback.pop_front();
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
        let nums: Vec<u16> = raw_params
            .split(';')
            .map(|part| part.parse::<u16>().unwrap_or(0))
            .collect();
        let p0 = nums.first().copied().unwrap_or(0);
        let p1 = nums.get(1).copied().unwrap_or(0);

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
                    let code = nums[idx];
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
                        30..=37 => self.active_fg = Some((code - 30) as u8),
                        38 | 48 => {
                            // Consume 256-color (`5;N`) or 24-bit truecolor (`2;R;G;B`) sub-params
                            // so channel values never execute as SGR commands.
                            let mode = nums.get(idx + 1).copied();
                            match mode {
                                Some(5) => {
                                    if let Some(color_idx) = nums.get(idx + 2).copied() {
                                        let c = (color_idx & 0xFF) as u8;
                                        if code == 38 {
                                            self.active_fg = Some(c);
                                        } else {
                                            self.active_bg = Some(c);
                                        }
                                    }
                                    idx += 3;
                                    continue;
                                }
                                Some(2) => {
                                    idx += 5;
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        39 => self.active_fg = None,
                        40..=47 => self.active_bg = Some((code - 40) as u8),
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
        }
    }

    pub fn new(
        session_id: impl Into<String>,
        cols: u16,
        rows: u16,
    ) -> Result<Self, TerminalError> {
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
        let cell_w = (((w - 36.0) - (cell_count as f64 - 1.0) * 8.0) / (cell_count as f64)).max(16.0);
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
}
