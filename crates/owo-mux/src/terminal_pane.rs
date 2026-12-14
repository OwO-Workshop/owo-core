//! VT100 terminal screen buffer & `stream.open` `socketpair` PTY I/O pane
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§3, 9).
//!
//! Connects directly to a local `AF_UNIX` `socketpair` FD handed off by `owod` `stream.open`
//! (`0%` hub CPU on the data path, strictly zero IP networking for Zone B1 compliance).

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use owo_ctl::agent_profile::{parse_osc_agent_payload, AgentActivitySignal};
use owo_ctl::LayoutRect;

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::render_target::{
    classify_glyph_fallback, push_pixel_scrollbar, render_glyph_fallback, ColorRgba, GlyphFallback,
    PixelScrollbarParams, Rect, RenderScene, SceneQuad, SceneText, TextAlign, Z_PANEL, Z_POPOVER,
    PIXEL_SCROLLBAR_WIDTH,
};
use crate::text_editor::{TextEditor, WrappedLayout};
use crate::DisplayMode;

/// Exact height of the standalone `.v16-telemetry.v16-frame` strip in logical points.
pub const TELEMETRY_STRIP_HEIGHT: f64 = 30.0;

/// Exact backdrop-visible vertical gap between `.v16-main.v16-frame` and `.v16-telemetry.v16-frame`.
pub const TELEMETRY_STRIP_GAP: f64 = 8.0;

/// Maximum retained composer history entries per terminal pane.
const MAX_COMPOSER_HISTORY: usize = 256;

/// Maximum retained OSC-8 hyperlink table entries per terminal screen.
const MAX_HYPERLINKS: usize = 1_024;

/// Maximum OSC payload byte length accepted by the incremental VT100 parser.
const MAX_OSC_PAYLOAD_LEN: usize = 2_048;

/// Built-in core v2 `/slash` command hints offered by the multi-line composer.
const COMPOSER_SLASH_COMMANDS: [&str; 5] = ["/clear", "/help", "/reconnect", "/reset", "/status"];

/// Short descriptions shown beside `/slash` popup candidates.
fn slash_command_hint_desc(cmd: &str) -> &'static str {
    match cmd {
        "/clear" => "clear screen",
        "/help" => "show shortcuts",
        "/reconnect" => "reattach PTY",
        "/reset" => "reset terminal",
        "/status" => "session status",
        _ => "",
    }
}

/// Mouse button kinds encoded into VT100 (`?1000` / `?1006` SGR) mouse reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

/// Mouse press/release transitions encoded into VT100 mouse reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMouseAction {
    Press,
    Release,
}

/// Fail-closed OSC-8 hyperlink URI validator.
///
/// Permits only `http://`, `https://`, and `file://` URIs with safe RFC 3986 characters
/// (zero control characters, whitespace, quotes, backticks, or shell metacharacters).
#[must_use]
pub fn validate_hyperlink_uri(uri: &str) -> Option<String> {
    if uri.is_empty() || uri.len() > MAX_OSC_PAYLOAD_LEN {
        return None;
    }
    if uri.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '`' | '<' | '>' | '"' | '\\' | '{' | '}' | '|' | '^')
    }) {
        return None;
    }
    let lower = uri.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            return None;
        }
        return Some(uri.to_owned());
    }
    if let Some(rest) = lower.strip_prefix("file://") {
        // Must contain a leading path separator after the (possibly empty) hostname and no NUL escape.
        if !rest.contains('/') || rest.contains("%00") {
            return None;
        }
        return Some(uri.to_owned());
    }
    None
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            i += 3;
            (hi << 4) | lo
        } else {
            i += 1;
            bytes[i - 1]
        };
        if b < 0x20 || b == 0x7f {
            return None;
        }
        out.push(b);
    }
    String::from_utf8(out).ok()
}

/// Parses an OSC-7 `file://host/path` working-directory URI into a decoded local path.
#[must_use]
pub fn parse_osc7_cwd(uri: &str) -> Option<String> {
    if uri.len() < 8 || !uri.get(..7)?.eq_ignore_ascii_case("file://") {
        return None;
    }
    let after_scheme = uri.get(7..)?;
    let slash_idx = after_scheme.find('/')?;
    let raw_path = after_scheme.get(slash_idx..)?;
    percent_decode_path(raw_path)
}

/// Returns the terminal grid column width (`0`, `1`, or `2`) for a Unicode scalar value
/// without requiring external crate dependencies.
#[must_use]
pub const fn char_display_width(ch: char) -> u16 {
    let cp = ch as u32;
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x000E_0100..=0x000E_01EF
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23F3
            | 0x23F8..=0x23FA
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x0001_F004
            | 0x0001_F0CF
            | 0x0001_F18E
            | 0x0001_F191..=0x0001_F19A
            | 0x0001_F200..=0x0001_F2FF
            | 0x0001_F300..=0x0001_F64F
            | 0x0001_F680..=0x0001_F6FF
            | 0x0001_F900..=0x0001_F9FF
            | 0x0001_FA70..=0x0001_FAFF
            | 0x0002_0000..=0x0002_FFFD
            | 0x0003_0000..=0x0003_FFFD
    ) {
        return 2;
    }
    1
}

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
/// Missing `ctx_pct`, `five_h_pct`, `seven_d_pct`, and `pace_delta_pct` are silently omitted
/// per Pillar 6 (never fabricated as `0%`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TelemetryStripData {
    pub ctx_pct: Option<u8>,
    pub five_h_pct: Option<u8>,
    pub seven_d_pct: Option<u8>,
    pub pace_delta_pct: Option<i16>,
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
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub wide_continuation: bool,
    /// Last cell before VT automatic wrapping.
    pub soft_wrap: bool,
    pub hyperlink_id: Option<NonZeroU32>,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: None,
            bg: None,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
            wide_continuation: false,
            soft_wrap: false,
            hyperlink_id: None,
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
    scroll_top: u16,
    scroll_bottom: u16,
    active_fg: Option<TerminalColor>,
    active_bg: Option<TerminalColor>,
    active_bold: bool,
    active_italic: bool,
    active_underline: bool,
    active_inverse: bool,
    active_hyperlink: Option<NonZeroU32>,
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
    scroll_top: u16,
    scroll_bottom: u16,
    active_fg: Option<TerminalColor>,
    active_bg: Option<TerminalColor>,
    active_bold: bool,
    active_italic: bool,
    active_underline: bool,
    active_inverse: bool,
    active_hyperlink: Option<NonZeroU32>,
    hyperlinks: Vec<String>,
    alt_saved: Option<AlternateBufferSnapshot>,
    cursor_visible: bool,
    bracketed_paste: bool,
    mouse_x10: bool,
    mouse_sgr: bool,
    selection: Option<TerminalSelection>,
    title: Option<String>,
    cwd: Option<String>,
    cwd_host: String,
    osc_agent_signal: Option<AgentActivitySignal>,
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
            scroll_top: 0,
            scroll_bottom: 23,
            active_fg: None,
            active_bg: None,
            active_bold: false,
            active_italic: false,
            active_underline: false,
            active_inverse: false,
            active_hyperlink: None,
            hyperlinks: Vec::new(),
            alt_saved: None,
            cursor_visible: true,
            bracketed_paste: false,
            mouse_x10: false,
            mouse_sgr: false,
            selection: None,
            title: None,
            cwd: None,
            cwd_host: String::new(),
            osc_agent_signal: None,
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
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            active_fg: None,
            active_bg: None,
            active_bold: false,
            active_italic: false,
            active_underline: false,
            active_inverse: false,
            active_hyperlink: None,
            hyperlinks: Vec::new(),
            alt_saved: None,
            cursor_visible: true,
            bracketed_paste: false,
            mouse_x10: false,
            mouse_sgr: false,
            selection: None,
            title: None,
            cwd: None,
            cwd_host: String::new(),
            osc_agent_signal: None,
            bell_count: 0,
            parser: ParserState::Ground,
            utf8_pending: Vec::new(),
        })
    }

    #[must_use]
    pub const fn cols(&self) -> u16 {
        self.cols
    }

    /// Returns the latest native OSC `21337`/`7501` agent status notification observed on this PTY.
    #[must_use]
    pub const fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
        self.osc_agent_signal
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

    pub(crate) fn cwd_host(&self) -> &str {
        &self.cwd_host
    }

    /// Current working directory reported via `OSC 7;file://host/path`.
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Resolves an interned OSC-8 hyperlink ID to its validated URI.
    #[must_use]
    pub fn hyperlink_uri(&self, id: NonZeroU32) -> Option<&str> {
        let idx = usize::try_from(id.get().checked_sub(1)?).ok()?;
        self.hyperlinks.get(idx).map(String::as_str)
    }

    /// Returns the validated OSC-8 hyperlink URI attached to active grid cell `(row, col)`.
    #[must_use]
    pub fn cell_hyperlink(&self, row: u16, col: u16) -> Option<&str> {
        let id = self
            .cells
            .get(usize::from(row))?
            .get(usize::from(col))?
            .hyperlink_id?;
        self.hyperlink_uri(id)
    }

    /// Returns the validated OSC-8 hyperlink URI attached to visible viewport cell `(vis_row, col)`.
    #[must_use]
    pub fn viewport_cell_hyperlink(&self, vis_row: usize, col: u16) -> Option<&str> {
        let id = self
            .viewport_row(vis_row)?
            .get(usize::from(col))?
            .hyperlink_id?;
        self.hyperlink_uri(id)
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

    /// Returns `true` when X10/VT200 mouse reporting (`?1000h`) is enabled.
    #[must_use]
    pub const fn mouse_x10(&self) -> bool {
        self.mouse_x10
    }

    /// Returns `true` when SGR extended mouse coordinate encoding (`?1006h`) is enabled.
    #[must_use]
    pub const fn mouse_sgr(&self) -> bool {
        self.mouse_sgr
    }

    /// Returns `true` when the active TUI application has requested mouse reporting (`?1000h`).
    #[must_use]
    pub const fn mouse_reporting_enabled(&self) -> bool {
        self.mouse_x10
    }

    /// Active 0-based inclusive DECSTBM scroll region `(top, bottom)`.
    #[must_use]
    pub const fn scroll_region(&self) -> (u16, u16) {
        (self.scroll_top, self.scroll_bottom)
    }

    /// Encodes a mouse event at 0-based grid `(col_0, row_0)` for the PTY when `?1000h` is active.
    ///
    /// Emits SGR (`\x1b[<btn;col;rowM/m`) when `?1006h` is also active, or legacy X10/VT200
    /// (`\x1b[M<cb><cx><cy>`) otherwise. Returns `None` when mouse reporting is disabled.
    #[must_use]
    pub fn encode_mouse_event(
        &self,
        button: TerminalMouseButton,
        action: TerminalMouseAction,
        col_0: u16,
        row_0: u16,
    ) -> Option<Vec<u8>> {
        if !self.mouse_x10 {
            return None;
        }
        let col_1 = col_0.min(self.cols.saturating_sub(1)).saturating_add(1);
        let row_1 = row_0.min(self.rows.saturating_sub(1)).saturating_add(1);
        let btn_code: u8 = match button {
            TerminalMouseButton::Left => 0,
            TerminalMouseButton::Middle => 1,
            TerminalMouseButton::Right => 2,
            TerminalMouseButton::WheelUp => 64,
            TerminalMouseButton::WheelDown => 65,
        };
        if self.mouse_sgr {
            let suffix = match (button, action) {
                (TerminalMouseButton::WheelUp | TerminalMouseButton::WheelDown, _) => 'M',
                (_, TerminalMouseAction::Press) => 'M',
                (_, TerminalMouseAction::Release) => 'm',
            };
            Some(format!("\x1b[<{btn_code};{col_1};{row_1}{suffix}").into_bytes())
        } else {
            if col_1 > 223 || row_1 > 223 {
                return None;
            }
            let cb = match (button, action) {
                (TerminalMouseButton::WheelUp | TerminalMouseButton::WheelDown, _) => btn_code,
                (_, TerminalMouseAction::Press) => btn_code,
                (_, TerminalMouseAction::Release) => 3,
            };
            Some(vec![
                0x1b,
                b'[',
                b'M',
                cb.saturating_add(32),
                (col_1 as u8).saturating_add(32),
                (row_1 as u8).saturating_add(32),
            ])
        }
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

    pub(crate) fn row_cells_at_abs(&self, abs_row: usize) -> Option<&[TerminalCell]> {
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
        let mut out = String::new();
        let mut content = false;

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
            if let Some(row) = self.row_cells_at_abs(abs_row) {
                let wrapped = abs_row < last_row && row.last().is_some_and(|cell| cell.soft_wrap);
                let start = if row.get(c0).is_some_and(|cell| cell.wide_continuation) {
                    c0.saturating_sub(1)
                } else {
                    c0
                };
                let end = (c1 + 1).min(row.len());
                let raw: String = row
                    .get(start..end)
                    .unwrap_or_default()
                    .iter()
                    .filter(|c| !c.wide_continuation)
                    .map(|c| c.ch)
                    .collect();
                content |= !raw.trim_end().is_empty();
                out.push_str(if wrapped { &raw } else { raw.trim_end() });
                if !wrapped && abs_row < last_row {
                    out.push('\n');
                }
            }
        }
        content.then_some(out)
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
        let raw: String = cells
            .iter()
            .filter(|c| !c.wide_continuation)
            .map(|c| c.ch)
            .collect();
        Some(raw.trim_end().to_owned())
    }

    /// Returns visible screen lines with trailing spaces preserved up to the cursor on the active line.
    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        self.cells
            .iter()
            .enumerate()
            .map(|(row_idx, row)| {
                let raw: String = row
                    .iter()
                    .filter(|c| !c.wide_continuation)
                    .map(|c| c.ch)
                    .collect();
                if row_idx == usize::from(self.cursor_row) {
                    let trimmed = raw.trim_end();
                    let min_len = usize::from(self.cursor_col).min(row.len());
                    if trimmed.chars().count() >= min_len {
                        trimmed.to_owned()
                    } else {
                        row.iter()
                            .take(min_len)
                            .filter(|c| !c.wide_continuation)
                            .map(|c| c.ch)
                            .collect()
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
        self.scroll_top = 0;
        self.scroll_bottom = rows.saturating_sub(1);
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
                'M' => self.reverse_index(),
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
                    if buf.len() < MAX_OSC_PAYLOAD_LEN {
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

    fn clear_broken_wide_pair(&mut self, r: usize, c: usize) {
        let Some(row) = self.cells.get_mut(r) else {
            return;
        };
        if let Some(cell) = row.get(c) {
            if cell.wide_continuation && c > 0 {
                if let Some(lead) = row.get_mut(c - 1) {
                    *lead = TerminalCell::default();
                }
            }
        }
        if let Some(next) = row.get_mut(c + 1) {
            if next.wide_continuation {
                *next = TerminalCell::default();
            }
        }
    }

    fn wrap_line(&mut self) {
        if let Some(last) = self
            .cells
            .get_mut(usize::from(self.cursor_row))
            .and_then(|r| r.last_mut())
        {
            last.soft_wrap = true;
        }
        self.cursor_col = 0;
        self.line_feed();
    }

    fn put_char(&mut self, ch: char) {
        let width = char_display_width(ch);
        if width == 0 {
            return;
        }
        if width == 2 && self.cols >= 2 {
            if self.cursor_col >= self.cols {
                self.wrap_line();
            } else if self.cursor_col + 1 >= self.cols {
                let r = usize::from(self.cursor_row);
                let c = usize::from(self.cursor_col);
                self.clear_broken_wide_pair(r, c);
                if let Some(cell) = self.cells.get_mut(r).and_then(|row| row.get_mut(c)) {
                    *cell = TerminalCell::default();
                }
                self.wrap_line();
            }
            let r = usize::from(self.cursor_row);
            let c = usize::from(self.cursor_col);
            self.clear_broken_wide_pair(r, c);
            self.clear_broken_wide_pair(r, c + 1);
            if let Some(row) = self.cells.get_mut(r) {
                if let Some(lead) = row.get_mut(c) {
                    *lead = TerminalCell {
                        ch,
                        fg: self.active_fg,
                        bg: self.active_bg,
                        bold: self.active_bold,
                        italic: self.active_italic,
                        underline: self.active_underline,
                        inverse: self.active_inverse,
                        wide_continuation: false,
                        soft_wrap: false,
                        hyperlink_id: self.active_hyperlink,
                    };
                }
                if let Some(cont) = row.get_mut(c + 1) {
                    *cont = TerminalCell {
                        ch: ' ',
                        fg: self.active_fg,
                        bg: self.active_bg,
                        bold: self.active_bold,
                        italic: self.active_italic,
                        underline: self.active_underline,
                        inverse: self.active_inverse,
                        wide_continuation: true,
                        soft_wrap: false,
                        hyperlink_id: self.active_hyperlink,
                    };
                }
            }
            self.cursor_col = self.cursor_col.saturating_add(2);
            return;
        }

        if self.cursor_col >= self.cols {
            self.wrap_line();
        }
        let r = usize::from(self.cursor_row);
        let c = usize::from(self.cursor_col);
        self.clear_broken_wide_pair(r, c);
        if let Some(cell) = self.cells.get_mut(r).and_then(|row| row.get_mut(c)) {
            *cell = TerminalCell {
                ch,
                fg: self.active_fg,
                bg: self.active_bg,
                bold: self.active_bold,
                italic: self.active_italic,
                underline: self.active_underline,
                inverse: self.active_inverse,
                wide_continuation: false,
                soft_wrap: false,
                hyperlink_id: self.active_hyperlink,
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
            scroll_top: self.scroll_top,
            scroll_bottom: self.scroll_bottom,
            active_fg: self.active_fg,
            active_bg: self.active_bg,
            active_bold: self.active_bold,
            active_italic: self.active_italic,
            active_underline: self.active_underline,
            active_inverse: self.active_inverse,
            active_hyperlink: self.active_hyperlink,
            scroll_offset: self.scroll_offset,
        });
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.saved_cursor = (0, 0);
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.scroll_offset = 0;
        self.active_fg = None;
        self.active_bg = None;
        self.active_bold = false;
        self.active_italic = false;
        self.active_underline = false;
        self.active_inverse = false;
        self.active_hyperlink = None;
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
        let max_row = self.rows.saturating_sub(1);
        let top = snapshot.scroll_top.min(max_row);
        let bot = snapshot.scroll_bottom.min(max_row);
        if top < bot {
            self.scroll_top = top;
            self.scroll_bottom = bot;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = max_row;
        }
        self.active_fg = snapshot.active_fg;
        self.active_bg = snapshot.active_bg;
        self.active_bold = snapshot.active_bold;
        self.active_italic = snapshot.active_italic;
        self.active_underline = snapshot.active_underline;
        self.active_inverse = snapshot.active_inverse;
        self.active_hyperlink = snapshot.active_hyperlink;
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
                1000 => self.mouse_x10 = enable,
                1006 => self.mouse_sgr = enable,
                2004 => self.bracketed_paste = enable,
                _ => {}
            }
        }
    }

    fn push_evicted_to_scrollback(&mut self, mut evicted: Vec<TerminalCell>) {
        let raw_text: String = evicted
            .iter()
            .filter(|c| !c.wide_continuation)
            .map(|c| c.ch)
            .collect();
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
            || (self.scrollback_bytes > MAX_VIEWER_SCROLLBACK_BYTES && self.scrollback.len() > 1)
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
    }

    fn scroll_region_up(&mut self, top: u16, bottom: u16, count: usize, push_scrollback: bool) {
        let max_row = self.rows.saturating_sub(1);
        let t = usize::from(top.min(max_row));
        let b = usize::from(bottom.min(max_row));
        if t > b || count == 0 || self.cells.is_empty() {
            return;
        }
        let region_h = b - t + 1;
        let steps = count.min(region_h);
        let full_screen = t == 0 && b == usize::from(max_row);
        let cols = usize::from(self.cols);
        for _ in 0..steps {
            let evicted = self.cells.remove(t);
            if full_screen {
                if self.in_alternate_screen() || !push_scrollback {
                    self.shift_selection_on_top_evict();
                } else {
                    self.push_evicted_to_scrollback(evicted);
                }
            }
            self.cells.insert(b, vec![TerminalCell::default(); cols]);
        }
    }

    fn scroll_region_down(&mut self, top: u16, bottom: u16, count: usize) {
        let max_row = self.rows.saturating_sub(1);
        let t = usize::from(top.min(max_row));
        let b = usize::from(bottom.min(max_row));
        if t > b || count == 0 || self.cells.is_empty() {
            return;
        }
        let region_h = b - t + 1;
        let steps = count.min(region_h);
        let cols = usize::from(self.cols);
        for _ in 0..steps {
            let _ = self.cells.remove(b);
            self.cells.insert(t, vec![TerminalCell::default(); cols]);
        }
    }

    fn line_feed(&mut self) {
        if self.cursor_row == self.scroll_bottom {
            self.scroll_region_up(self.scroll_top, self.scroll_bottom, 1, true);
        } else if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        if self.cursor_row == self.scroll_top {
            self.scroll_region_down(self.scroll_top, self.scroll_bottom, 1);
        } else {
            self.cursor_row = self.cursor_row.saturating_sub(1);
        }
    }

    fn intern_hyperlink(&mut self, uri: String) -> Option<NonZeroU32> {
        if let Some(pos) = self.hyperlinks.iter().position(|existing| existing == &uri) {
            return u32::try_from(pos + 1).ok().and_then(NonZeroU32::new);
        }
        if self.hyperlinks.len() >= MAX_HYPERLINKS {
            return None;
        }
        self.hyperlinks.push(uri);
        u32::try_from(self.hyperlinks.len())
            .ok()
            .and_then(NonZeroU32::new)
    }

    fn execute_osc(&mut self, payload: &str) {
        if let Some(rest) = payload
            .strip_prefix("0;")
            .or_else(|| payload.strip_prefix("2;"))
        {
            self.title = Some(rest.to_owned());
        } else if let Some(rest) = payload.strip_prefix("7;") {
            if let Some(path) = parse_osc7_cwd(rest) {
                self.cwd_host = rest[7..].split('/').next().unwrap_or_default().into();
                self.cwd = Some(path);
            }
        } else if let Some(rest) = payload.strip_prefix("8;") {
            if let Some((_params, uri)) = rest.split_once(';') {
                if uri.is_empty() {
                    self.active_hyperlink = None;
                } else if let Some(validated) = validate_hyperlink_uri(uri) {
                    self.active_hyperlink = self.intern_hyperlink(validated);
                } else {
                    // Fail closed on disallowed schemes or unsafe characters.
                    self.active_hyperlink = None;
                }
            }
        } else if let Some(sig) = parse_osc_agent_payload(payload) {
            self.osc_agent_signal = Some(sig);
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
            'r' => {
                // DECSTBM: 1-based inclusive top/bottom margins; empty params reset to full screen.
                let top_1 = if p0 == 0 { 1 } else { p0 };
                let bot_1 = if p1 == 0 { self.rows } else { p1 };
                let max_row = self.rows.saturating_sub(1);
                let top = top_1.saturating_sub(1).min(max_row);
                let bot = bot_1.saturating_sub(1).min(max_row);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                } else if p0 == 0 && p1 == 0 {
                    self.scroll_top = 0;
                    self.scroll_bottom = max_row;
                }
                self.cursor_row = 0;
                self.cursor_col = 0;
            }
            'S' => {
                // SU: Scroll Up inside active scroll region.
                self.scroll_region_up(
                    self.scroll_top,
                    self.scroll_bottom,
                    usize::from(p0.max(1)),
                    false,
                );
            }
            'T' => {
                // SD: Scroll Down inside active scroll region.
                self.scroll_region_down(
                    self.scroll_top,
                    self.scroll_bottom,
                    usize::from(p0.max(1)),
                );
            }
            'L' => {
                // IL: Insert Lines at cursor row inside active scroll region.
                if self.cursor_row >= self.scroll_top && self.cursor_row <= self.scroll_bottom {
                    self.scroll_region_down(
                        self.cursor_row,
                        self.scroll_bottom,
                        usize::from(p0.max(1)),
                    );
                }
            }
            'M' => {
                // DL: Delete Lines at cursor row inside active scroll region.
                if self.cursor_row >= self.scroll_top && self.cursor_row <= self.scroll_bottom {
                    self.scroll_region_up(
                        self.cursor_row,
                        self.scroll_bottom,
                        usize::from(p0.max(1)),
                        false,
                    );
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
                            self.active_italic = false;
                            self.active_underline = false;
                            self.active_inverse = false;
                        }
                        1 => self.active_bold = true,
                        3 => self.active_italic = true,
                        4 => self.active_underline = true,
                        7 => self.active_inverse = true,
                        22 => self.active_bold = false,
                        23 => self.active_italic = false,
                        24 => self.active_underline = false,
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
    composer_slash_selected: usize,
    composer_slash_dismissed: bool,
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
            composer_slash_selected: 0,
            composer_slash_dismissed: false,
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
            composer_slash_selected: 0,
            composer_slash_dismissed: false,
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
            composer_slash_selected: 0,
            composer_slash_dismissed: false,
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
            composer_slash_selected: 0,
            composer_slash_dismissed: false,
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

    /// Returns `true` when the `/slash` autocomplete popup should be rendered above the composer.
    #[must_use]
    pub fn composer_slash_popup_visible(&self) -> bool {
        self.composer_focused
            && !self.composer_slash_dismissed
            && !self.composer_slash_hints().is_empty()
    }

    /// Currently highlighted index inside [`Self::composer_slash_hints`].
    #[must_use]
    pub fn composer_slash_selected(&self) -> usize {
        let hints = self.composer_slash_hints();
        if hints.is_empty() {
            0
        } else {
            self.composer_slash_selected.min(hints.len() - 1)
        }
    }

    /// Steps the highlighted `/slash` popup candidate by `delta` (`-1` up, `+1` down).
    pub fn composer_slash_step(&mut self, delta: isize) -> bool {
        let hints = self.composer_slash_hints();
        if !self.composer_slash_popup_visible() || hints.is_empty() {
            return false;
        }
        let len = hints.len() as isize;
        let cur = self.composer_slash_selected.min(hints.len() - 1) as isize;
        self.composer_slash_selected = (cur + delta).rem_euclid(len) as usize;
        true
    }

    /// Dismisses the `/slash` popup until the next composer text edit.
    pub fn dismiss_composer_slash_popup(&mut self) -> bool {
        if self.composer_slash_popup_visible() {
            self.composer_slash_dismissed = true;
            true
        } else {
            false
        }
    }

    /// Completes the selected (or explicit `index`) `/slash` hint into the composer buffer.
    pub fn composer_apply_slash_hint(&mut self, index: Option<usize>) -> Option<&'static str> {
        let hints = self.composer_slash_hints();
        if hints.is_empty() {
            return None;
        }
        let idx = index
            .unwrap_or(self.composer_slash_selected)
            .min(hints.len() - 1);
        let cmd = *hints.get(idx)?;
        self.composer.set_text(cmd);
        self.composer_clear_history_nav();
        self.composer_slash_selected = 0;
        self.composer_slash_dismissed = true;
        Some(cmd)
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
        self.composer_slash_selected = 0;
        self.composer_slash_dismissed = false;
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

    /// Maps a logical viewport point inside `pane` to 0-based visible `(row, col)` grid coordinates
    /// using the exact cell geometry of [`append_vt100_grid`].
    #[must_use]
    pub fn viewport_point_to_grid_cell(&self, pane: Rect, pt: (f64, f64)) -> Option<(u16, u16)> {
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
            (((pt.1 - grid_y) / TERM_LINE_HEIGHT).floor() as usize).min(vis_rows - 1) as u16
        };
        let col = if pt.0 <= grid_x {
            0
        } else {
            (((pt.0 - grid_x) / TERM_CELL_WIDTH).floor() as usize).min(vis_cols - 1) as u16
        };
        Some((vis_row, col))
    }

    /// Maps a logical viewport point inside `pane` to `(abs_row, col)` using the exact
    /// grid geometry of [`append_vt100_grid`].
    #[must_use]
    pub fn viewport_point_to_cell(&self, pane: Rect, pt: (f64, f64)) -> Option<(usize, u16)> {
        let (vis_row, col) = self.viewport_point_to_grid_cell(pane, pt)?;
        let abs_row = self.screen.visible_row_to_abs(usize::from(vis_row))?;
        Some((abs_row, col))
    }

    /// Encodes a pointer or scroll event over `pane` into VT100 mouse bytes when `?1000h` is active.
    #[must_use]
    pub fn encode_viewport_mouse(
        &self,
        pane: Rect,
        pt: (f64, f64),
        button: TerminalMouseButton,
        action: TerminalMouseAction,
    ) -> Option<Vec<u8>> {
        if !self.screen.mouse_reporting_enabled() {
            return None;
        }
        let (vis_row, col) = self.viewport_point_to_grid_cell(pane, pt)?;
        self.screen.encode_mouse_event(button, action, col, vis_row)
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
            let main_frame = SceneQuad::v16_frame_for_biome(
                "terminal_main_frame",
                main_rect,
                t.term_bg,
                t.border,
                &theme.palette_id,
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
                    hit_rects,
                );
            }
            if !self.screen.in_alternate_screen() {
                let total_sb = self.screen.scrollback_cells.len();
                let visible_rows = self.screen.cells.len();
                if total_sb > 0 && visible_rows > 0 && viewport_rect.height > 16.0 {
                    let top_offset = total_sb.saturating_sub(self.screen.scroll_offset());
                    let track_rect = Rect::new(
                        viewport_rect.right() - PIXEL_SCROLLBAR_WIDTH - 2.0,
                        viewport_rect.y + 4.0,
                        PIXEL_SCROLLBAR_WIDTH,
                        (viewport_rect.height - 8.0).max(0.0),
                    );
                    let _ = push_pixel_scrollbar(
                        scene,
                        "terminal_scrollbar",
                        PixelScrollbarParams {
                            track_rect,
                            total: (total_sb + visible_rows) as f64,
                            visible: visible_rows as f64,
                            offset: top_offset as f64,
                            border: t.border,
                            thumb: t.border_hi,
                            is_fun,
                            z_layer: Z_PANEL,
                        },
                    );
                }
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
    italic: bool,
    underline: bool,
    hyperlink_id: Option<NonZeroU32>,
}

fn blend_rgba(base: ColorRgba, tint: ColorRgba, weight: f64) -> ColorRgba {
    let w = weight.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    ColorRgba::rgba(
        (f64::from(base.r) * inv + f64::from(tint.r) * w).round() as u8,
        (f64::from(base.g) * inv + f64::from(tint.g) * w).round() as u8,
        (f64::from(base.b) * inv + f64::from(tint.b) * w).round() as u8,
        base.a,
    )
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
            italic: cell.italic,
            underline: cell.underline,
            hyperlink_id: cell.hyperlink_id,
        };
    }
    let default_fg = if cell.hyperlink_id.is_some() {
        t.accent
    } else if cell.italic {
        blend_rgba(t.text, t.accent_2, 0.32)
    } else {
        t.text
    };
    let base_fg = cell
        .fg
        .map_or(default_fg, |c| resolve_terminal_color(c, theme));
    let base_bg = cell.bg.map(|c| resolve_terminal_color(c, theme));
    if cell.inverse {
        ResolvedCellStyle {
            fg: base_bg.unwrap_or(t.term_bg),
            bg: Some(base_fg),
            bold: cell.bold,
            italic: cell.italic,
            underline: cell.underline,
            hyperlink_id: cell.hyperlink_id,
        }
    } else {
        ResolvedCellStyle {
            fg: base_fg,
            bg: base_bg,
            bold: cell.bold,
            italic: cell.italic,
            underline: cell.underline,
            hyperlink_id: cell.hyperlink_id,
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
    hit_rects: &mut Vec<LayoutRect>,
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
                    c.ch == ' '
                        && c.fg.is_none()
                        && c.bg.is_none()
                        && !c.bold
                        && !c.italic
                        && !c.underline
                        && !c.inverse
                        && c.hyperlink_id.is_none()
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
            .rposition(|c| {
                c.ch != ' '
                    || c.bg.is_some()
                    || c.inverse
                    || c.underline
                    || c.wide_continuation
                    || c.hyperlink_id.is_some()
            })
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
            let mut fallback_quad_cols: Vec<(usize, char)> = Vec::new();
            let start_col = col;
            let mut break_after_wide = false;

            while col < last_non_trivial {
                let cell_x = grid_x + (col as f64) * TERM_CELL_WIDTH;
                if cell_x >= grid_right {
                    break;
                }
                let is_cur = viewport_focused && is_cursor_row && col == cursor_col_idx;
                let cell = &row_cells[col];
                if col > start_col && effective_cell_style(cell, is_cur, theme) != style {
                    break;
                }
                if cell.wide_continuation {
                    col += 1;
                    if break_after_wide {
                        break;
                    }
                    continue;
                }
                if break_after_wide {
                    break;
                }
                match classify_glyph_fallback(cell.ch) {
                    GlyphFallback::RenderedQuads => {
                        fallback_quad_cols.push((col, cell.ch));
                        text.push(' ');
                    }
                    GlyphFallback::Substitute(sub) => text.push(sub),
                    GlyphFallback::Native => {
                        text.push(cell.ch);
                        if char_display_width(cell.ch) == 2 {
                            break_after_wide = true;
                        }
                    }
                }
                col += 1;
            }

            let raw_w = ((col - start_col) as f64) * TERM_CELL_WIDTH;
            let clipped_w = raw_w.min((grid_right - run_x).max(0.0));

            if let Some(bg_color) = style.bg {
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

            for (fcol, fch) in fallback_quad_cols {
                let fx = grid_x + (fcol as f64) * TERM_CELL_WIDTH;
                let fw = TERM_CELL_WIDTH.min((grid_right - fx).max(0.0));
                if fw > 0.0 {
                    let _ = render_glyph_fallback(
                        fch,
                        Rect::new(fx, row_y, fw, TERM_LINE_HEIGHT),
                        style.fg,
                        &format!("term_glyph_{row_idx}_{fcol}"),
                        Z_PANEL,
                        scene,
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

            if (style.underline || style.hyperlink_id.is_some()) && clipped_w > 0.0 {
                let ul_color = if style.hyperlink_id.is_some() {
                    t.accent
                } else {
                    style.fg
                };
                scene.push_quad(
                    SceneQuad::new(
                        format!("term_ul_{row_idx}_{start_col}"),
                        "decoration",
                        run_x,
                        row_y + TERM_LINE_HEIGHT - 3.0,
                        clipped_w,
                        1.0,
                        ul_color,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }

            if let Some(link_id) = style.hyperlink_id {
                if let Some(uri) = screen.hyperlink_uri(link_id) {
                    if clipped_w > 0.0 {
                        let mut extra = serde_json::Map::new();
                        extra.insert("uri".into(), serde_json::Value::String(uri.to_owned()));
                        hit_rects.push(LayoutRect {
                            id: format!("term_link_{row_idx}_{start_col}"),
                            x: run_x,
                            y: row_y,
                            width: clipped_w,
                            height: TERM_LINE_HEIGHT,
                            kind: Some("hyperlink".into()),
                            extra,
                        });
                    }
                }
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

    // `/slash` command autocomplete popup anchored directly above the composer textarea.
    if term.composer_slash_popup_visible() {
        let hints = term.composer_slash_hints();
        if !hints.is_empty() {
            let selected = term.composer_slash_selected();
            let row_h = 22.0;
            let pad = 4.0;
            let popup_w = 248.0_f64.min(ta_w.max(120.0));
            let popup_h = pad * 2.0 + (hints.len() as f64) * row_h;
            let popup_x = ta_x;
            let popup_y = (composer_rect.y - popup_h - 4.0).max(main_rect.y + 4.0);
            scene.push_quad(
                SceneQuad::new(
                    "composer_slash_popup",
                    "popover",
                    popup_x,
                    popup_y,
                    popup_w,
                    popup_h,
                    t.panel,
                )
                .with_border(t.accent, 2.0)
                .with_z_layer(Z_POPOVER),
            );
            for (idx, cmd) in hints.iter().enumerate() {
                let ry = popup_y + pad + (idx as f64) * row_h;
                let is_sel = idx == selected;
                let mut row_quad = SceneQuad::new(
                    format!("composer_slash_opt_{idx}"),
                    "button",
                    popup_x + pad,
                    ry,
                    (popup_w - pad * 2.0).max(20.0),
                    row_h - 2.0,
                    if is_sel { t.panel_2 } else { t.bg },
                )
                .with_z_layer(Z_POPOVER);
                if is_sel {
                    row_quad = row_quad.with_border(t.accent, 1.0);
                }
                hit_rects.push(row_quad.to_layout_rect());
                scene.push_quad(row_quad);

                let label_w = (popup_w - pad * 2.0 - 16.0).max(20.0);
                scene.push_text(SceneText {
                    id: format!("composer_slash_opt_{idx}_txt"),
                    x: popup_x + pad + 8.0,
                    y: ry + 2.0,
                    width: label_w,
                    height: row_h - 4.0,
                    text: (*cmd).to_owned(),
                    font_size: 11.0,
                    bold: is_sel,
                    color: if is_sel { t.accent } else { t.text },
                    align: TextAlign::Left,
                    z_layer: Z_POPOVER,
                });
                let desc = slash_command_hint_desc(cmd);
                if !desc.is_empty() && popup_w >= 180.0 {
                    scene.push_text(SceneText {
                        id: format!("composer_slash_opt_{idx}_desc"),
                        x: popup_x + pad + 8.0,
                        y: ry + 2.0,
                        width: label_w,
                        height: row_h - 4.0,
                        text: desc.to_owned(),
                        font_size: 9.5,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Right,
                        z_layer: Z_POPOVER,
                    });
                }
            }
        }
    }
}

/// Layout parameters for rendering a reusable [`TextEditor`] inside modals or side panels.
#[derive(Debug, Clone, Copy)]
pub struct TextEditorRenderSpec<'a> {
    pub id_prefix: &'a str,
    pub placeholder: &'a str,
    pub rect: Rect,
    pub font_size: f64,
    pub line_height: f64,
    pub cell_width: f64,
    pub max_visible_lines: usize,
    pub focused: bool,
    pub z_layer: u8,
}

/// Computes `(start_row, end_row, max_cols)` for a [`TextEditor`] inside `text_w`.
#[must_use]
pub fn text_editor_visible_window(
    editor: &TextEditor,
    text_w: f64,
    cell_width: f64,
    max_visible_lines: usize,
) -> (WrappedLayout, usize, usize, usize) {
    let max_cols = ((text_w.max(0.0) / cell_width.max(1.0)).floor() as usize).max(1);
    let max_lines = max_visible_lines.max(1);
    let layout = editor.layout(max_cols);
    let total = layout.line_count();
    let (caret_row, _) = layout.byte_to_visual(editor.cursor());
    let end_row = if total <= max_lines {
        total
    } else {
        (caret_row + 1).max(max_lines).min(total)
    };
    let start_row = end_row.saturating_sub(max_lines);
    (layout, start_row, end_row, max_cols)
}

/// Maps a logical viewport point inside `text_rect` to `(visual_row, visual_col, max_cols)`.
#[must_use]
pub fn text_editor_point_to_visual(
    editor: &TextEditor,
    text_rect: Rect,
    line_height: f64,
    cell_width: f64,
    max_visible_lines: usize,
    pt: (f64, f64),
) -> (usize, usize, usize) {
    let (layout, start_row, _end_row, max_cols) =
        text_editor_visible_window(editor, text_rect.width, cell_width, max_visible_lines);
    let rel_row = if pt.1 <= text_rect.y || line_height <= 0.0 {
        0
    } else {
        ((pt.1 - text_rect.y) / line_height).floor() as usize
    };
    let vis_row = (start_row + rel_row).min(layout.line_count().saturating_sub(1));
    let vis_col = if pt.0 <= text_rect.x || cell_width <= 0.0 {
        0
    } else {
        ((pt.0 - text_rect.x) / cell_width).round() as usize
    };
    (vis_row, vis_col, max_cols)
}

/// Renders wrapped multi-line text, selection highlights, placeholder, and caret for any
/// [`TextEditor`] (shared by Helper modal and Contextual Agent inputs).
pub fn append_text_editor_visuals(
    editor: &TextEditor,
    spec: &TextEditorRenderSpec<'_>,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
) {
    let t = &theme.tokens;
    let text_x = spec.rect.x;
    let text_y = spec.rect.y;
    let text_w = spec.rect.width;
    let text_bottom = spec.rect.bottom();
    let text_right = spec.rect.right();
    if text_w < 8.0 || spec.rect.height < 8.0 {
        return;
    }

    if editor.is_empty() {
        scene.push_text(SceneText {
            id: spec.id_prefix.to_owned(),
            x: text_x,
            y: text_y,
            width: text_w,
            height: spec.line_height.min(spec.rect.height),
            text: spec.placeholder.to_owned(),
            font_size: spec.font_size,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: spec.z_layer,
        });
        if spec.focused {
            let caret_h = (spec.line_height - 3.0).clamp(8.0, spec.rect.height);
            scene.push_quad(
                SceneQuad::new(
                    format!("{}_caret", spec.id_prefix),
                    "decoration",
                    text_x,
                    text_y + 1.5,
                    2.0,
                    caret_h,
                    t.accent,
                )
                .with_z_layer(spec.z_layer),
            );
        }
        return;
    }

    let (layout, start_row, end_row, _max_cols) =
        text_editor_visible_window(editor, text_w, spec.cell_width, spec.max_visible_lines);

    if let Some(sel_range) = editor.selection_range() {
        let sel_color = ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 90);
        for (vrow, start_col, end_col) in layout.selection_spans(sel_range) {
            if vrow < start_row || vrow >= end_row || end_col <= start_col {
                continue;
            }
            let vis_idx = vrow - start_row;
            let sel_y = text_y + (vis_idx as f64) * spec.line_height + 1.0;
            if sel_y + 6.0 > text_bottom {
                break;
            }
            let sel_x = text_x + (start_col as f64) * spec.cell_width;
            let sel_w = (((end_col - start_col) as f64) * spec.cell_width)
                .min((text_right - sel_x).max(0.0));
            let sel_h = (spec.line_height - 2.0).min((text_bottom - sel_y).max(0.0));
            if sel_w > 0.0 && sel_h > 0.0 {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_sel_{vis_idx}", spec.id_prefix),
                        "decoration",
                        sel_x,
                        sel_y,
                        sel_w,
                        sel_h,
                        sel_color,
                    )
                    .with_z_layer(spec.z_layer),
                );
            }
        }
    }

    let visible = layout.lines().get(start_row..end_row).unwrap_or_default();
    for (idx, line) in visible.iter().enumerate() {
        let line_y = text_y + (idx as f64) * spec.line_height;
        if line_y + 6.0 > text_bottom {
            break;
        }
        scene.push_text(SceneText {
            id: if idx == 0 {
                spec.id_prefix.to_owned()
            } else {
                format!("{}_{idx}", spec.id_prefix)
            },
            x: text_x,
            y: line_y,
            width: text_w,
            height: spec.line_height,
            text: line.display.clone(),
            font_size: spec.font_size,
            bold: false,
            color: t.text,
            align: TextAlign::Left,
            z_layer: spec.z_layer,
        });
    }

    if spec.focused {
        let (caret_row, caret_col) = layout.byte_to_visual(editor.cursor());
        let max_vis_idx = spec.max_visible_lines.saturating_sub(1);
        let vis_row = caret_row.saturating_sub(start_row).min(max_vis_idx);
        let caret_x =
            (text_x + (caret_col as f64) * spec.cell_width).min((text_right - 2.0).max(text_x));
        let caret_y = text_y + (vis_row as f64) * spec.line_height + 1.5;
        let caret_h = (spec.line_height - 3.0).clamp(8.0, (text_bottom - caret_y).max(0.0));
        if caret_y + 6.0 <= text_bottom && caret_h > 0.0 {
            scene.push_quad(
                SceneQuad::new(
                    format!("{}_caret", spec.id_prefix),
                    "decoration",
                    caret_x,
                    caret_y,
                    2.0,
                    caret_h,
                    t.accent,
                )
                .with_z_layer(spec.z_layer),
            );
        }
    }
}

#[derive(Clone, Copy)]
enum TelemetryTone {
    Accent,
    Ok,
}

#[derive(Clone, Copy)]
enum TelemetryGaugeItem {
    Percent {
        label: &'static str,
        pct: u8,
        base_tone: TelemetryTone,
        is_agent: bool,
    },
    PaceDelta {
        delta: i16,
    },
}

fn append_telemetry_strip(
    telemetry: &TelemetryStripData,
    _show_agent_gauges: bool,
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
    let mut bar_quad = SceneQuad::v16_frame_for_biome(
        "telemetry_bar",
        rect,
        t.panel,
        t.border,
        &theme.palette_id,
        is_fun,
    )
    .with_z_layer(Z_PANEL);
    bar_quad.kind = "telemetry_bar".into();
    hit_rects.push(bar_quad.to_layout_rect());
    scene.push_quad(bar_quad);
    if is_fun {
        crate::biome_art::append_biome_frame_texture(scene, &theme.palette_id, rect, Z_PANEL);
    }

    // Pillar 6 truthful omission: NEVER fabricate `0%` for `None` agent gauges.
    let mut items: Vec<TelemetryGaugeItem> = Vec::with_capacity(7);
    if let Some(v) = telemetry.ctx_pct {
        items.push(TelemetryGaugeItem::Percent {
            label: "CTX",
            pct: v,
            base_tone: TelemetryTone::Accent,
            is_agent: true,
        });
    }
    if let Some(v) = telemetry.five_h_pct {
        items.push(TelemetryGaugeItem::Percent {
            label: "5H",
            pct: v,
            base_tone: TelemetryTone::Ok,
            is_agent: true,
        });
    }
    if let Some(v) = telemetry.seven_d_pct {
        items.push(TelemetryGaugeItem::Percent {
            label: "7D",
            pct: v,
            base_tone: TelemetryTone::Ok,
            is_agent: true,
        });
    }
    if let Some(delta) = telemetry.pace_delta_pct {
        items.push(TelemetryGaugeItem::PaceDelta { delta });
    }
    items.push(TelemetryGaugeItem::Percent {
        label: "CPU",
        pct: telemetry.cpu_pct,
        base_tone: TelemetryTone::Ok,
        is_agent: false,
    });
    items.push(TelemetryGaugeItem::Percent {
        label: "RAM",
        pct: telemetry.ram_pct,
        base_tone: TelemetryTone::Accent,
        is_agent: false,
    });
    items.push(TelemetryGaugeItem::Percent {
        label: "SSD",
        pct: telemetry.ssd_pct,
        base_tone: TelemetryTone::Accent,
        is_agent: false,
    });

    let pad_x = 12.0;
    let gap = 10.0;
    // Narrow viewport guard: drop optional `PACE` first if 7 columns would become unreadable.
    let col_width_for = |n: usize| -> f64 {
        let nf = n.max(1) as f64;
        (w - pad_x * 2.0 - gap * (nf - 1.0)) / nf
    };
    if items.len() > 6 && col_width_for(items.len()) < 54.0 {
        items.retain(|it| !matches!(it, TelemetryGaugeItem::PaceDelta { .. }));
    }

    let col_w = col_width_for(items.len());
    if h < 20.0 || col_w < 8.0 {
        return;
    }

    let track_bg = if contrast_on(t.panel) == ColorRgba::rgb(0x10, 0x14, 0x1c) {
        ColorRgba::rgba(16, 24, 40, 28)
    } else {
        ColorRgba::rgba(255, 255, 255, 26)
    };

    for (idx, item) in items.iter().enumerate() {
        let col_x = x + pad_x + (idx as f64) * (col_w + gap);
        let text_y = y + 5.0;
        let track_y = (y + h - 10.0).max(text_y + 12.0);
        let track_h = 3.0;

        let (label, slug, value_text, value_color, fill_frac, fill_color) = match *item {
            TelemetryGaugeItem::Percent {
                label,
                pct: raw_pct,
                base_tone,
                is_agent,
            } => {
                let pct = raw_pct.min(100);
                let slug = label.to_ascii_lowercase();
                let col = if is_agent {
                    agent_gauge_color(pct, base_tone, theme)
                } else {
                    telemetry_gauge_color(pct, base_tone, theme)
                };
                (
                    label,
                    slug,
                    format!("{pct}%"),
                    t.text,
                    if pct == 0 {
                        0.0
                    } else {
                        f64::from(pct) / 100.0
                    },
                    col,
                )
            }
            TelemetryGaugeItem::PaceDelta { delta } => {
                let clamped = delta.clamp(-100, 100);
                let val_str = if clamped > 0 {
                    format!("+{clamped}%")
                } else {
                    format!("{clamped}%")
                };
                let col = pace_delta_color(clamped, theme);
                let frac = f64::from((50 + clamped).clamp(0, 100)) / 100.0;
                ("PACE", "pace".to_owned(), val_str, col, frac, col)
            }
        };

        scene.push_text(SceneText {
            id: format!("telemetry_label_{slug}"),
            x: col_x,
            y: text_y,
            width: col_w,
            height: 12.0,
            text: label.to_owned(),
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
            text: value_text,
            font_size: 10.0,
            bold: true,
            color: value_color,
            align: TextAlign::Right,
            z_layer: Z_PANEL,
        });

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

        let fill_w = if fill_frac <= 0.0 {
            0.0
        } else {
            (col_w * fill_frac).max(2.0).min(col_w)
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
                    fill_color,
                )
                .with_z_layer(Z_PANEL),
            );
        }
    }
}

fn agent_gauge_color(pct: u8, base_tone: TelemetryTone, theme: &ResolvedTheme) -> ColorRgba {
    if pct > 85 {
        theme.tokens.err
    } else if pct >= 75 {
        theme.tokens.warn
    } else {
        match base_tone {
            TelemetryTone::Accent => theme.tokens.accent,
            TelemetryTone::Ok => theme.tokens.ok,
        }
    }
}

fn pace_delta_color(delta: i16, theme: &ResolvedTheme) -> ColorRgba {
    if delta >= 0 {
        theme.tokens.ok
    } else if delta <= -15 {
        theme.tokens.err
    } else {
        theme.tokens.warn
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

    #[test]
    fn vt100_dec_private_mouse_modes_and_sgr_encoding() -> Result<(), TerminalError> {
        let mut screen = Vt100Screen::new(80, 24)?;
        assert!(!screen.mouse_x10());
        assert!(!screen.mouse_sgr());
        assert!(!screen.mouse_reporting_enabled());
        assert!(screen
            .encode_mouse_event(TerminalMouseButton::Left, TerminalMouseAction::Press, 4, 2)
            .is_none());

        // Enable ?1000 (VT200 mouse) and ?1006 (SGR extended format).
        screen.feed_bytes(b"\x1b[?1000;1006h");
        assert!(screen.mouse_x10());
        assert!(screen.mouse_sgr());
        assert!(screen.mouse_reporting_enabled());
        assert_eq!(
            screen.encode_mouse_event(TerminalMouseButton::Left, TerminalMouseAction::Press, 4, 2),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        assert_eq!(
            screen.encode_mouse_event(
                TerminalMouseButton::Left,
                TerminalMouseAction::Release,
                4,
                2
            ),
            Some(b"\x1b[<0;5;3m".to_vec())
        );
        assert_eq!(
            screen.encode_mouse_event(
                TerminalMouseButton::WheelUp,
                TerminalMouseAction::Press,
                0,
                0
            ),
            Some(b"\x1b[<64;1;1M".to_vec())
        );
        assert_eq!(
            screen.encode_mouse_event(
                TerminalMouseButton::WheelDown,
                TerminalMouseAction::Press,
                10,
                5
            ),
            Some(b"\x1b[<65;11;6M".to_vec())
        );

        // Disable ?1006 -> falls back to legacy X10 encoding while ?1000 remains active.
        screen.feed_bytes(b"\x1b[?1006l");
        assert!(screen.mouse_x10());
        assert!(!screen.mouse_sgr());
        assert_eq!(
            screen.encode_mouse_event(TerminalMouseButton::Left, TerminalMouseAction::Press, 0, 0),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );

        // Disable ?1000 -> stops mouse reporting completely.
        screen.feed_bytes(b"\x1b[?1000l");
        assert!(!screen.mouse_reporting_enabled());
        assert!(screen
            .encode_mouse_event(TerminalMouseButton::Left, TerminalMouseAction::Press, 0, 0)
            .is_none());
        Ok(())
    }

    #[test]
    fn vt100_osc7_cwd_and_osc8_hyperlinks_fail_closed() -> Result<(), TerminalError> {
        let mut screen = Vt100Screen::new(40, 6)?;
        assert_eq!(screen.cwd(), None);

        // OSC-7 CWD tracking (BEL and ST terminators + percent decoding).
        screen.feed_bytes(b"\x1b]7;file://host/tmp/work\x07");
        assert_eq!(screen.cwd(), Some("/tmp/work"));
        screen.feed_bytes(b"\x1b]7;file://localhost/tmp/my%20dir\x1b\\");
        assert_eq!(screen.cwd(), Some("/tmp/my dir"));
        // Invalid schemes or control characters in OSC-7 are ignored.
        screen.feed_bytes(b"\x1b]7;https://evil.example/tmp\x07");
        assert_eq!(screen.cwd(), Some("/tmp/my dir"));
        screen.feed_bytes(b"\x1b]7;file://host/tmp/%00bad\x07");
        assert_eq!(screen.cwd(), Some("/tmp/my dir"));

        // OSC-8 valid hyperlink attaches ONLY to cells inside the link span.
        screen.feed_bytes(b"go \x1b]8;;https://example.com\x07link\x1b]8;;\x07 end");
        assert_eq!(screen.cell_hyperlink(0, 0), None);
        assert_eq!(screen.cell_hyperlink(0, 2), None);
        for col in 3..7 {
            assert_eq!(
                screen.cell_hyperlink(0, col),
                Some("https://example.com"),
                "col {col} must carry OSC-8 URI"
            );
        }
        assert_eq!(screen.cell_hyperlink(0, 7), None);
        assert_eq!(screen.cell_hyperlink(0, 8), None);

        // Fail-closed validation: disallowed schemes & unsafe characters never attach.
        let unsafe_uris = [
            "javascript:alert(1)",
            "data:text/html,<script>",
            "ssh://host/cmd",
            "https://example.com/`whoami`",
            "https://example.com/a b",
            "http://",
            "file://no-slash",
            "file:///tmp/%00nul",
        ];
        for bad in unsafe_uris {
            assert_eq!(
                validate_hyperlink_uri(bad),
                None,
                "unsafe URI must be rejected: {bad}"
            );
        }
        screen.feed_bytes(b"\r\n\x1b]8;;javascript:alert(1)\x07bad\x1b]8;;\x07");
        assert_eq!(screen.cell_hyperlink(1, 0), None);
        assert_eq!(screen.cell_hyperlink(1, 1), None);
        assert_eq!(screen.cell_hyperlink(1, 2), None);
        Ok(())
    }

    #[test]
    fn vt100_decstbm_scroll_regions_su_sd_il_dl() -> Result<(), TerminalError> {
        let mut screen = Vt100Screen::new(20, 6)?;
        screen.feed_bytes(b"ROW1\r\nROW2\r\nROW3\r\nROW4\r\nROW5\r\nROW6");
        assert_eq!(screen.line_text(0).as_deref(), Some("ROW1"));
        assert_eq!(screen.line_text(5).as_deref(), Some("ROW6"));

        // Set 1-based scroll region rows 2..=5 (0-based 1..=4).
        screen.feed_bytes(b"\x1b[2;5r");
        assert_eq!(screen.scroll_region(), (1, 4));
        assert_eq!(screen.cursor(), (0, 0));

        // Move to row 5 (bottom of scroll region) and line-feed -> scrolls rows 2..=5 ONLY.
        screen.feed_bytes(b"\x1b[5;1H\nNEW5");
        assert_eq!(screen.line_text(0).as_deref(), Some("ROW1"));
        assert_eq!(screen.line_text(1).as_deref(), Some("ROW3"));
        assert_eq!(screen.line_text(2).as_deref(), Some("ROW4"));
        assert_eq!(screen.line_text(3).as_deref(), Some("ROW5"));
        assert_eq!(screen.line_text(4).as_deref(), Some("NEW5"));
        assert_eq!(screen.line_text(5).as_deref(), Some("ROW6"));

        // SD (CSI 1 T): scroll down inside region.
        screen.feed_bytes(b"\x1b[1T");
        assert_eq!(screen.line_text(0).as_deref(), Some("ROW1"));
        assert_eq!(screen.line_text(1).as_deref(), Some(""));
        assert_eq!(screen.line_text(2).as_deref(), Some("ROW3"));
        assert_eq!(screen.line_text(4).as_deref(), Some("ROW5"));
        assert_eq!(screen.line_text(5).as_deref(), Some("ROW6"));

        // SU (CSI 1 S): scroll up inside region.
        screen.feed_bytes(b"\x1b[1S");
        assert_eq!(screen.line_text(1).as_deref(), Some("ROW3"));
        assert_eq!(screen.line_text(4).as_deref(), Some(""));
        assert_eq!(screen.line_text(5).as_deref(), Some("ROW6"));

        // IL (CSI 1 L) at row 3 inserts blank line at row 3 without touching rows outside 2..=5.
        screen.feed_bytes(b"\x1b[3;1H\x1b[1L");
        assert_eq!(screen.line_text(1).as_deref(), Some("ROW3"));
        assert_eq!(screen.line_text(2).as_deref(), Some(""));
        assert_eq!(screen.line_text(3).as_deref(), Some("ROW4"));
        assert_eq!(screen.line_text(5).as_deref(), Some("ROW6"));

        // DL (CSI 1 M) at row 3 deletes the blank line and pulls ROW4 back up.
        screen.feed_bytes(b"\x1b[3;1H\x1b[1M");
        assert_eq!(screen.line_text(2).as_deref(), Some("ROW4"));
        assert_eq!(screen.line_text(5).as_deref(), Some("ROW6"));

        // Resize resets scroll region to full screen.
        screen.resize(20, 8)?;
        assert_eq!(screen.scroll_region(), (0, 7));
        Ok(())
    }

    #[test]
    fn vt100_italic_underline_wide_glyphs_and_fallback_rendering() -> Result<(), TerminalError> {
        let registry = PaletteRegistry::new();
        let theme = registry.resolve(
            DisplayMode::Boring,
            DEFAULT_BORING_PALETTE,
            DEFAULT_FUN_BIOME,
            false,
        );
        let mut term = PtyStreamTerminal::new_empty("attr-check", 40, 8)?;
        term.screen_mut().feed_bytes(
            "\x1b[3mital\x1b[23m \x1b[4mulin\x1b[24m 你a \u{250C}\u{2500}\u{E0B0} \x1b]8;;https://owo.sh\x07web\x1b]8;;\x07"
                .as_bytes(),
        );

        let row0 = term
            .screen()
            .viewport_row(0)
            .ok_or(TerminalError::NotAttached)?;
        assert!(row0[0].italic && !row0[0].underline);
        assert!(!row0[5].italic && row0[5].underline);
        assert!(!row0[9].underline);

        // Wide character '你' occupies cols 10 and 11 (continuation), followed by 'a' at col 12.
        assert_eq!(row0[10].ch, '你');
        assert!(!row0[10].wide_continuation);
        assert!(row0[11].wide_continuation);
        assert_eq!(row0[12].ch, 'a');
        assert_eq!(
            term.screen().line_text(0).as_deref(),
            Some("ital ulin 你a ┌─\u{E0B0} web")
        );

        let mut scene = RenderScene::new(
            1_440,
            900,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.mode,
        );
        let mut hits = Vec::new();
        term.append_terminal_scene_with_focus(
            Rect::new(304.0, 68.0, 784.0, 820.0),
            &theme,
            true,
            &mut scene,
            &mut hits,
        );

        // Underline quads emitted for SGR 4 and OSC-8 hyperlink.
        assert!(
            scene.quads.iter().any(|q| q.id.starts_with("term_ul_0_5")),
            "expected underline quad for SGR 4 run"
        );
        // Box-drawing and Powerline glyphs rendered via geometric fallback quads (zero tofu).
        assert!(
            scene
                .quads
                .iter()
                .any(|q| q.id.starts_with("term_glyph_0_")),
            "expected geometric fallback quads for box-drawing & powerline glyphs"
        );
        // Hyperlink hit rect carries validated URI metadata.
        let link_hit = hits.iter().find(|r| r.id.starts_with("term_link_0_"));
        assert!(link_hit.is_some(), "expected hyperlink hit rect");
        assert_eq!(
            link_hit
                .and_then(|r| r.extra.get("uri"))
                .and_then(serde_json::Value::as_str),
            Some("https://owo.sh")
        );
        Ok(())
    }
}
