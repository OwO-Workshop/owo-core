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
use std::sync::{Arc, Mutex};
use std::time::Instant;

use alacritty_terminal::event::{
    Event as AlacEvent, EventListener, WindowSize as AlacWindowSize,
};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell as AlacCell, Flags as AlacFlags};
use alacritty_terminal::term::color::Colors as AlacColors;
use alacritty_terminal::term::{Config as AlacConfig, Osc52, Term, TermMode, MIN_COLUMNS};
use alacritty_terminal::vte;
use alacritty_terminal::vte::ansi::{
    cursor_icon::CursorIcon, Attr, CharsetIndex, ClearMode, Color as AlacColor, CursorShape,
    CursorStyle, Handler, Hyperlink as VteHyperlink, KeyboardModes, KeyboardModesApplyBehavior,
    LineClearMode, Mode as AnsiMode, ModifyOtherKeys, NamedColor, PrivateMode, Processor, Rgb,
    ScpCharPath, ScpUpdateMode, StandardCharset, StdSyncHandler, TabulationClearMode,
};
use owo_ctl::agent_profile::{parse_osc_agent_payload, AgentActivitySignal};
use owo_ctl::LayoutRect;

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::render_target::{
    classify_glyph_fallback, push_pixel_scrollbar, render_glyph_fallback, CellGridStyle, ColorRgba,
    GlyphFallback, PixelScrollbarParams, Rect, RenderScene, SceneQuad, SceneText, TextAlign,
    Z_PANEL, PIXEL_SCROLLBAR_WIDTH,
};
pub use crate::terminal_input::{TerminalModifiers, TerminalMouseAction, TerminalMouseButton};
use crate::text_editor::{TextEditor, WrappedLayout};
use crate::DisplayMode;

/// Exact height of the standalone `.v16-telemetry.v16-frame` strip in logical points.
pub const TELEMETRY_STRIP_HEIGHT: f64 = 30.0;

/// Exact backdrop-visible vertical gap between `.v16-main.v16-frame` and `.v16-telemetry.v16-frame`.
pub const TELEMETRY_STRIP_GAP: f64 = 8.0;

/// Maximum retained OSC-8 hyperlink table entries per terminal screen.
const MAX_HYPERLINKS: usize = 1_024;

/// Maximum OSC payload byte length accepted by the passive OSC observer and URI validator.
const MAX_OSC_PAYLOAD_LEN: usize = 2_048;

/// Cap on queued automated terminal query replies (`Event::PtyWrite` / color / size) to prevent
/// unbounded memory growth if a noisy/detached PTY spams DSR/OSC queries.
const MAX_PENDING_PTY_WRITES: usize = 64 * 1024;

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
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub hidden: bool,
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
            dim: false,
            italic: false,
            underline: false,
            strikethrough: false,
            hidden: false,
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

#[derive(Debug, Clone, Copy)]
struct TermDimensions {
    cols: usize,
    rows: usize,
}

impl TermDimensions {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: usize::from(cols).max(MIN_COLUMNS),
            rows: usize::from(rows).max(1),
        }
    }
}

impl Dimensions for TermDimensions {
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

#[derive(Clone, Default)]
struct MuxTermEventListener {
    events: Arc<Mutex<Vec<AlacEvent>>>,
}

impl EventListener for MuxTermEventListener {
    fn send_event(&self, event: AlacEvent) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PaletteRgbSnapshot {
    fg: Rgb,
    bg: Rgb,
    cursor: Rgb,
    ansi: [Rgb; 16],
}

impl PaletteRgbSnapshot {
    const fn rgba_to_rgb(c: ColorRgba) -> Rgb {
        Rgb {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }

    fn from_theme(theme: &ResolvedTheme) -> Self {
        let t = &theme.tokens;
        let ansi = std::array::from_fn(|i| {
            Self::rgba_to_rgb(resolve_terminal_color(
                TerminalColor::Indexed(i as u8),
                theme,
            ))
        });
        Self {
            fg: Self::rgba_to_rgb(t.text),
            bg: Self::rgba_to_rgb(t.term_bg),
            cursor: Self::rgba_to_rgb(t.accent),
            ansi,
        }
    }

    fn resolve_index(&self, index: usize, overrides: &AlacColors) -> Rgb {
        if index < alacritty_terminal::term::color::COUNT {
            if let Some(rgb) = overrides[index] {
                return rgb;
            }
        }
        match index {
            0..=15 => self.ansi[index],
            16..=255 => Self::rgba_to_rgb(resolve_xterm_256_color(index as u8)),
            256 => self.fg,
            257 => self.bg,
            258 => self.cursor,
            _ => self.fg,
        }
    }
}

impl Default for PaletteRgbSnapshot {
    fn default() -> Self {
        Self {
            fg: Rgb {
                r: 0xe6,
                g: 0xed,
                b: 0xf3,
            },
            bg: Rgb {
                r: 0x0d,
                g: 0x11,
                b: 0x17,
            },
            cursor: Rgb {
                r: 0x58,
                g: 0xa6,
                b: 0xff,
            },
            ansi: [
                Rgb { r: 0x18, g: 0x1c, b: 0x24 },
                Rgb { r: 0xf8, g: 0x71, b: 0x71 },
                Rgb { r: 0x34, g: 0xd3, b: 0x99 },
                Rgb { r: 0xfb, g: 0xbf, b: 0x24 },
                Rgb { r: 0x58, g: 0xa6, b: 0xff },
                Rgb { r: 0xc0, g: 0x84, b: 0xfc },
                Rgb { r: 0x38, g: 0xbd, b: 0xf8 },
                Rgb { r: 0xe6, g: 0xed, b: 0xf3 },
                Rgb { r: 0x8b, g: 0x94, b: 0x9e },
                Rgb { r: 0xff, g: 0x8a, b: 0x8a },
                Rgb { r: 0x6e, g: 0xe7, b: 0xb7 },
                Rgb { r: 0xfd, g: 0xe0, b: 0x47 },
                Rgb { r: 0x7d, g: 0xa8, b: 0xf8 },
                Rgb { r: 0xd8, g: 0xb4, b: 0xfe },
                Rgb { r: 0x67, g: 0xe8, b: 0xf9 },
                Rgb { r: 0xff, g: 0xff, b: 0xff },
            ],
        }
    }
}

struct MuxTermHandler<'a> {
    term: &'a mut Term<MuxTermEventListener>,
    scroll_top: &'a mut u16,
    scroll_bottom: &'a mut u16,
    rows: u16,
}

impl Handler for MuxTermHandler<'_> {
    fn set_title(&mut self, title: Option<String>) {
        self.term.set_title(title);
    }
    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        self.term.set_cursor_style(style);
    }
    fn set_cursor_shape(&mut self, shape: CursorShape) {
        self.term.set_cursor_shape(shape);
    }
    fn input(&mut self, c: char) {
        self.term.input(c);
    }
    fn goto(&mut self, line: i32, col: usize) {
        self.term.goto(line, col);
    }
    fn goto_line(&mut self, line: i32) {
        self.term.goto_line(line);
    }
    fn goto_col(&mut self, col: usize) {
        self.term.goto_col(col);
    }
    fn insert_blank(&mut self, count: usize) {
        self.term.insert_blank(count);
    }
    fn move_up(&mut self, rows: usize) {
        self.term.move_up(rows);
    }
    fn move_down(&mut self, rows: usize) {
        self.term.move_down(rows);
    }
    fn identify_terminal(&mut self, intermediate: Option<char>) {
        self.term.identify_terminal(intermediate);
    }
    fn device_status(&mut self, arg: usize) {
        self.term.device_status(arg);
    }
    fn move_forward(&mut self, cols: usize) {
        self.term.move_forward(cols);
    }
    fn move_backward(&mut self, cols: usize) {
        self.term.move_backward(cols);
    }
    fn move_down_and_cr(&mut self, rows: usize) {
        self.term.move_down_and_cr(rows);
    }
    fn move_up_and_cr(&mut self, rows: usize) {
        self.term.move_up_and_cr(rows);
    }
    fn put_tab(&mut self, count: u16) {
        self.term.put_tab(count);
    }
    fn backspace(&mut self) {
        self.term.backspace();
    }
    fn carriage_return(&mut self) {
        self.term.carriage_return();
    }
    fn linefeed(&mut self) {
        self.term.linefeed();
    }
    fn bell(&mut self) {
        self.term.bell();
    }
    fn substitute(&mut self) {
        self.term.substitute();
    }
    fn newline(&mut self) {
        self.term.newline();
    }
    fn set_horizontal_tabstop(&mut self) {
        self.term.set_horizontal_tabstop();
    }
    fn scroll_up(&mut self, rows: usize) {
        self.term.scroll_up(rows);
    }
    fn scroll_down(&mut self, rows: usize) {
        self.term.scroll_down(rows);
    }
    fn insert_blank_lines(&mut self, count: usize) {
        self.term.insert_blank_lines(count);
    }
    fn delete_lines(&mut self, count: usize) {
        self.term.delete_lines(count);
    }
    fn erase_chars(&mut self, count: usize) {
        self.term.erase_chars(count);
    }
    fn delete_chars(&mut self, count: usize) {
        self.term.delete_chars(count);
    }
    fn move_backward_tabs(&mut self, count: u16) {
        self.term.move_backward_tabs(count);
    }
    fn move_forward_tabs(&mut self, count: u16) {
        self.term.move_forward_tabs(count);
    }
    fn save_cursor_position(&mut self) {
        self.term.save_cursor_position();
    }
    fn restore_cursor_position(&mut self) {
        self.term.restore_cursor_position();
    }
    fn clear_line(&mut self, mode: LineClearMode) {
        self.term.clear_line(mode);
    }
    fn clear_screen(&mut self, mode: ClearMode) {
        self.term.clear_screen(mode);
    }
    fn clear_tabs(&mut self, mode: TabulationClearMode) {
        self.term.clear_tabs(mode);
    }
    fn set_tabs(&mut self, interval: u16) {
        self.term.set_tabs(interval);
    }
    fn reset_state(&mut self) {
        *self.scroll_top = 0;
        *self.scroll_bottom = self.rows.saturating_sub(1);
        self.term.reset_state();
    }
    fn reverse_index(&mut self) {
        self.term.reverse_index();
    }
    fn terminal_attribute(&mut self, attr: Attr) {
        self.term.terminal_attribute(attr);
    }
    fn set_mode(&mut self, mode: AnsiMode) {
        self.term.set_mode(mode);
    }
    fn unset_mode(&mut self, mode: AnsiMode) {
        self.term.unset_mode(mode);
    }
    fn report_mode(&mut self, mode: AnsiMode) {
        self.term.report_mode(mode);
    }
    fn set_private_mode(&mut self, mode: PrivateMode) {
        if matches!(mode, PrivateMode::Unknown(47 | 1047)) {
            if !self.term.mode().contains(TermMode::ALT_SCREEN) {
                self.term.swap_alt();
            }
            return;
        }
        self.term.set_private_mode(mode);
    }
    fn unset_private_mode(&mut self, mode: PrivateMode) {
        if matches!(mode, PrivateMode::Unknown(47 | 1047)) {
            if self.term.mode().contains(TermMode::ALT_SCREEN) {
                self.term.swap_alt();
            }
            return;
        }
        self.term.unset_private_mode(mode);
    }
    fn report_private_mode(&mut self, mode: PrivateMode) {
        self.term.report_private_mode(mode);
    }
    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let max_row = self.rows.saturating_sub(1);
        let top_0 = (top.saturating_sub(1).min(usize::from(max_row))) as u16;
        let bot_0 = bottom
            .map_or(max_row, |b| b.saturating_sub(1).min(usize::from(max_row)) as u16);
        if top_0 < bot_0 {
            *self.scroll_top = top_0;
            *self.scroll_bottom = bot_0;
        } else if top <= 1 && bottom.is_none() {
            *self.scroll_top = 0;
            *self.scroll_bottom = max_row;
        }
        self.term.set_scrolling_region(top, bottom);
    }
    fn set_keypad_application_mode(&mut self) {
        self.term.set_keypad_application_mode();
    }
    fn unset_keypad_application_mode(&mut self) {
        self.term.unset_keypad_application_mode();
    }
    fn set_active_charset(&mut self, index: CharsetIndex) {
        self.term.set_active_charset(index);
    }
    fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset) {
        self.term.configure_charset(index, charset);
    }
    fn set_color(&mut self, index: usize, color: Rgb) {
        self.term.set_color(index, color);
    }
    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        self.term.dynamic_color_sequence(prefix, index, terminator);
    }
    fn reset_color(&mut self, index: usize) {
        self.term.reset_color(index);
    }
    fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]) {
        self.term.clipboard_store(clipboard, base64);
    }
    fn clipboard_load(&mut self, clipboard: u8, terminator: &str) {
        self.term.clipboard_load(clipboard, terminator);
    }
    fn decaln(&mut self) {
        self.term.decaln();
    }
    fn push_title(&mut self) {
        self.term.push_title();
    }
    fn pop_title(&mut self) {
        self.term.pop_title();
    }
    fn text_area_size_pixels(&mut self) {
        self.term.text_area_size_pixels();
    }
    fn text_area_size_chars(&mut self) {
        self.term.text_area_size_chars();
    }
    fn set_hyperlink(&mut self, hyperlink: Option<VteHyperlink>) {
        // Fail closed on disallowed schemes or unsafe characters before storing into the grid.
        let validated = hyperlink.and_then(|link| {
            let uri = validate_hyperlink_uri(&link.uri)?;
            Some(VteHyperlink { id: link.id, uri })
        });
        self.term.set_hyperlink(validated);
    }
    fn set_mouse_cursor_icon(&mut self, icon: CursorIcon) {
        self.term.set_mouse_cursor_icon(icon);
    }
    fn report_keyboard_mode(&mut self) {
        self.term.report_keyboard_mode();
    }
    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.term.push_keyboard_mode(mode);
    }
    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        self.term.pop_keyboard_modes(to_pop);
    }
    fn set_keyboard_mode(&mut self, mode: KeyboardModes, behavior: KeyboardModesApplyBehavior) {
        self.term.set_keyboard_mode(mode, behavior);
    }
    fn set_modify_other_keys(&mut self, mode: ModifyOtherKeys) {
        self.term.set_modify_other_keys(mode);
    }
    fn report_modify_other_keys(&mut self) {
        self.term.report_modify_other_keys();
    }
    fn set_scp(&mut self, char_path: ScpCharPath, update_mode: ScpUpdateMode) {
        self.term.set_scp(char_path, update_mode);
    }
}

struct PassiveOscObserver<'a> {
    cwd: &'a mut Option<String>,
    cwd_host: &'a mut String,
    osc_agent_signal: &'a mut Option<AgentActivitySignal>,
}

impl vte::Perform for PassiveOscObserver<'_> {
    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some(&code) = params.first() else {
            return;
        };
        if params.len() < 2 {
            return;
        }
        if code == b"7" {
            let mut uri = String::new();
            for (idx, part) in params[1..].iter().enumerate() {
                if idx > 0 {
                    uri.push(';');
                }
                let Ok(s) = std::str::from_utf8(part) else {
                    return;
                };
                if uri.len().saturating_add(s.len()) > MAX_OSC_PAYLOAD_LEN {
                    return;
                }
                uri.push_str(s);
            }
            if let Some(path) = parse_osc7_cwd(&uri) {
                *self.cwd_host = uri
                    .get(7..)
                    .and_then(|rest| rest.split('/').next())
                    .unwrap_or_default()
                    .into();
                *self.cwd = Some(path);
            }
        } else if code == b"21337" || code == b"7501" {
            let Ok(code_str) = std::str::from_utf8(code) else {
                return;
            };
            let mut payload = String::from(code_str);
            for part in &params[1..] {
                payload.push(';');
                let Ok(s) = std::str::from_utf8(part) else {
                    return;
                };
                if payload.len().saturating_add(s.len()) > MAX_OSC_PAYLOAD_LEN {
                    return;
                }
                payload.push_str(s);
            }
            if let Some(sig) = parse_osc_agent_payload(&payload) {
                *self.osc_agent_signal = Some(sig);
            }
        }
    }
}

fn max_history_lines_for_cols(cols: u16) -> usize {
    let col_count = usize::from(cols).max(MIN_COLUMNS);
    let row_bytes = col_count
        .saturating_mul(std::mem::size_of::<AlacCell>())
        .max(1);
    (MAX_VIEWER_SCROLLBACK_BYTES / row_bytes).min(MAX_VIEWER_SCROLLBACK_LINES)
}

fn alac_color_to_terminal_color(color: AlacColor, is_bg: bool) -> Option<TerminalColor> {
    match color {
        AlacColor::Spec(rgb) => Some(TerminalColor::Rgb(rgb.r, rgb.g, rgb.b)),
        AlacColor::Indexed(idx) => Some(TerminalColor::Indexed(idx)),
        AlacColor::Named(named) => match named {
            NamedColor::Black => Some(TerminalColor::Indexed(0)),
            NamedColor::Red => Some(TerminalColor::Indexed(1)),
            NamedColor::Green => Some(TerminalColor::Indexed(2)),
            NamedColor::Yellow => Some(TerminalColor::Indexed(3)),
            NamedColor::Blue => Some(TerminalColor::Indexed(4)),
            NamedColor::Magenta => Some(TerminalColor::Indexed(5)),
            NamedColor::Cyan => Some(TerminalColor::Indexed(6)),
            NamedColor::White => Some(TerminalColor::Indexed(7)),
            NamedColor::BrightBlack => Some(TerminalColor::Indexed(8)),
            NamedColor::BrightRed => Some(TerminalColor::Indexed(9)),
            NamedColor::BrightGreen => Some(TerminalColor::Indexed(10)),
            NamedColor::BrightYellow => Some(TerminalColor::Indexed(11)),
            NamedColor::BrightBlue => Some(TerminalColor::Indexed(12)),
            NamedColor::BrightMagenta => Some(TerminalColor::Indexed(13)),
            NamedColor::BrightCyan => Some(TerminalColor::Indexed(14)),
            NamedColor::BrightWhite => Some(TerminalColor::Indexed(15)),
            NamedColor::DimBlack => Some(TerminalColor::Indexed(0)),
            NamedColor::DimRed => Some(TerminalColor::Indexed(1)),
            NamedColor::DimGreen => Some(TerminalColor::Indexed(2)),
            NamedColor::DimYellow => Some(TerminalColor::Indexed(3)),
            NamedColor::DimBlue => Some(TerminalColor::Indexed(4)),
            NamedColor::DimMagenta => Some(TerminalColor::Indexed(5)),
            NamedColor::DimCyan => Some(TerminalColor::Indexed(6)),
            NamedColor::DimWhite => Some(TerminalColor::Indexed(7)),
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                if is_bg {
                    Some(TerminalColor::Indexed(7))
                } else {
                    None
                }
            }
            NamedColor::Background => {
                if is_bg {
                    None
                } else {
                    Some(TerminalColor::Indexed(0))
                }
            }
            NamedColor::Cursor => None,
        },
    }
}

/// Terminal screen grid & bounded scrollback buffer powered by `alacritty_terminal::Term`
/// and `vte::ansi::Processor`.
pub struct Vt100Screen {
    cols: u16,
    rows: u16,
    term: Term<MuxTermEventListener>,
    processor: Processor<StdSyncHandler>,
    osc_parser: vte::Parser,
    events: Arc<Mutex<Vec<AlacEvent>>>,
    palette: PaletteRgbSnapshot,
    pending_pty_writes: VecDeque<u8>,
    pending_clipboard_store: Option<String>,
    viewport_cache: Vec<Vec<TerminalCell>>,
    scrollback_cache: VecDeque<String>,
    scrollback_bytes: usize,
    scroll_top: u16,
    scroll_bottom: u16,
    hyperlinks: Vec<String>,
    selection: Option<TerminalSelection>,
    title: Option<String>,
    cwd: Option<String>,
    cwd_host: String,
    osc_agent_signal: Option<AgentActivitySignal>,
    bell_count: u64,
}

impl fmt::Debug for Vt100Screen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vt100Screen")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("cursor", &self.cursor())
            .field("mode", self.term.mode())
            .field("scroll_offset", &self.scroll_offset())
            .field("scrollback_len", &self.scrollback_cache.len())
            .field("title", &self.title)
            .field("cwd", &self.cwd)
            .finish()
    }
}

impl Vt100Screen {
    /// Creates an infallible default `80x24` VT100 screen grid.
    #[must_use]
    pub fn default_80x24() -> Self {
        Self::build_inner(80, 24)
    }

    /// Creates a blank VT100 screen grid (`cols >= 1`, `rows >= 1`).
    pub fn new(cols: u16, rows: u16) -> Result<Self, TerminalError> {
        if cols == 0 || rows == 0 {
            return Err(TerminalError::InvalidDimensions { cols, rows });
        }
        Ok(Self::build_inner(cols, rows))
    }

    fn build_inner(cols: u16, rows: u16) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let listener = MuxTermEventListener {
            events: Arc::clone(&events),
        };
        let config = AlacConfig {
            scrolling_history: max_history_lines_for_cols(cols),
            kitty_keyboard: true,
            osc52: Osc52::OnlyCopy,
            ..AlacConfig::default()
        };
        let dims = TermDimensions::new(cols, rows);
        let term = Term::new(config, &dims, listener);
        let mut screen = Self {
            cols,
            rows,
            term,
            processor: Processor::new(),
            osc_parser: vte::Parser::new(),
            events,
            palette: PaletteRgbSnapshot::default(),
            pending_pty_writes: VecDeque::new(),
            pending_clipboard_store: None,
            viewport_cache: vec![vec![TerminalCell::default(); usize::from(cols)]; usize::from(rows)],
            scrollback_cache: VecDeque::new(),
            scrollback_bytes: 0,
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            hyperlinks: Vec::new(),
            selection: None,
            title: None,
            cwd: None,
            cwd_host: String::new(),
            osc_agent_signal: None,
            bell_count: 0,
        };
        screen.sync_caches(true);
        screen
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
    pub fn cursor(&self) -> (u16, u16) {
        let pt = self.term.grid().cursor.point;
        let row = pt.line.0.max(0) as u16;
        let col = pt.column.0 as u16;
        (
            row.min(self.rows.saturating_sub(1)),
            col.min(self.cols.saturating_sub(1)),
        )
    }

    /// Active `alacritty_terminal` mode bitflags (`APP_CURSOR`, `ALT_SCREEN`, `KITTY_KEYBOARD_PROTOCOL`,
    /// `FOCUS_IN_OUT`, `MOUSE_MODE`, `SGR_MOUSE`, `BRACKETED_PASTE`, etc.).
    #[must_use]
    pub fn term_mode(&self) -> TermMode {
        *self.term.mode()
    }

    /// Active DECSCUSR cursor shape (`Block`, `Beam`, `Underline`, `HollowBlock`, `Hidden`).
    #[must_use]
    pub fn cursor_shape(&self) -> CursorShape {
        self.term.cursor_style().shape
    }

    /// Updates the RGB color palette used to answer OSC 10/11/12/4 color queries.
    pub fn set_theme_colors(&mut self, theme: &ResolvedTheme) {
        self.palette = PaletteRgbSnapshot::from_theme(theme);
    }

    /// Returns `true` while a `?2026h` synchronized update frame is actively buffered.
    #[must_use]
    pub fn is_synchronized_update_active(&self) -> bool {
        self.processor.sync_timeout().sync_timeout().is_some()
    }

    /// Flushes a `?2026h` synchronized update if its safety deadline (`150ms`) has elapsed.
    pub fn flush_expired_sync_update(&mut self) -> bool {
        if self
            .processor
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.force_flush_sync_update();
            return true;
        }
        false
    }

    /// Immediately flushes any buffered `?2026h` synchronized update bytes to the screen grid.
    pub fn force_flush_sync_update(&mut self) {
        if self.processor.sync_timeout().sync_timeout().is_some() {
            let was_alt = self.in_alternate_screen();
            let prev_history = self.term.grid().history_size();
            let mut handler = MuxTermHandler {
                term: &mut self.term,
                scroll_top: &mut self.scroll_top,
                scroll_bottom: &mut self.scroll_bottom,
                rows: self.rows,
            };
            self.processor.stop_sync(&mut handler);
            self.drain_term_events(false);
            let now_alt = self.in_alternate_screen();
            let mut force_full_sb = false;
            if was_alt != now_alt {
                self.selection = None;
                force_full_sb = !now_alt;
            } else if !now_alt && self.term.grid().history_size() < prev_history {
                self.selection = None;
                force_full_sb = true;
            }
            self.sync_caches(force_full_sb);
        }
    }

    /// Drains all outbound terminal query replies (`Event::PtyWrite`, OSC 10/11, `CSI 14/18 t`)
    /// generated by `alacritty_terminal` so callers can flush them into the PTY write queue.
    pub fn take_pending_pty_writes(&mut self) -> Vec<u8> {
        self.pending_pty_writes.drain(..).collect()
    }

    /// Returns `true` when terminal query replies are waiting to be written back to the PTY.
    #[must_use]
    pub fn has_pending_pty_writes(&self) -> bool {
        !self.pending_pty_writes.is_empty()
    }

    /// Drains the latest OSC 52 clipboard payload emitted by the terminal application, if any.
    pub fn take_pending_clipboard_store(&mut self) -> Option<String> {
        self.pending_clipboard_store.take()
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
        if row >= self.rows || col >= self.cols {
            return None;
        }
        let cell = &self.term.grid()[Line(i32::from(row))][Column(usize::from(col))];
        let link = cell.hyperlink()?;
        self.hyperlinks
            .iter()
            .find(|u| u.as_str() == link.uri())
            .map(String::as_str)
    }

    /// Returns the validated OSC-8 hyperlink URI directly from `alacritty_terminal`'s cell at
    /// absolute row `abs_row` and column `col` (including scrollback rows outside the viewport).
    pub(crate) fn cell_hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<String> {
        let line = self.grid_line_for_abs(abs_row)?;
        let grid_row = &self.term.grid()[line];
        if col >= usize::from(self.cols).min(grid_row.len()) {
            return None;
        }
        grid_row[Column(col)]
            .hyperlink()
            .map(|link| link.uri().to_owned())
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
    pub fn in_alternate_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Returns `true` when DEC private cursor visibility (`?25h`) is enabled.
    #[must_use]
    pub fn cursor_visible(&self) -> bool {
        self.term.mode().contains(TermMode::SHOW_CURSOR)
    }

    /// Returns `true` when DEC bracketed paste mode (`?2004h`) is enabled.
    #[must_use]
    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Returns `true` when X10/VT200 mouse click reporting (`?1000h`) is enabled.
    #[must_use]
    pub fn mouse_x10(&self) -> bool {
        self.term.mode().contains(TermMode::MOUSE_REPORT_CLICK)
    }

    /// Returns `true` when SGR extended mouse coordinate encoding (`?1006h`) is enabled.
    #[must_use]
    pub fn mouse_sgr(&self) -> bool {
        self.term.mode().contains(TermMode::SGR_MOUSE)
    }

    /// Returns `true` when any TUI mouse reporting mode (`?1000`/`?1002`/`?1003`) is enabled.
    #[must_use]
    pub fn mouse_reporting_enabled(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    /// Returns `true` when alternate-screen mouse-wheel translation (`?1007h`) should emit
    /// cursor keys (`ArrowUp`/`ArrowDown`) instead of scrolling local scrollback.
    #[must_use]
    pub fn alternate_scroll_enabled(&self) -> bool {
        self.in_alternate_screen()
            && !self.mouse_reporting_enabled()
            && self.term_mode().contains(TermMode::ALTERNATE_SCROLL)
    }

    /// Active 0-based inclusive DECSTBM scroll region `(top, bottom)`.
    #[must_use]
    pub const fn scroll_region(&self) -> (u16, u16) {
        (self.scroll_top, self.scroll_bottom)
    }

    /// Encodes a mouse event at 0-based grid `(col_0, row_0)` for the PTY when mouse reporting is active.
    #[must_use]
    pub fn encode_mouse_event(
        &self,
        button: TerminalMouseButton,
        action: TerminalMouseAction,
        col_0: u16,
        row_0: u16,
    ) -> Option<Vec<u8>> {
        self.encode_mouse_event_with_mods(
            button,
            action,
            TerminalModifiers::default(),
            col_0,
            row_0,
        )
    }

    /// Encodes a mouse event with modifier bits (`Shift`/`Alt`/`Ctrl`) respecting `?1000`/`?1002`/`?1003`/`?1006`.
    #[must_use]
    pub fn encode_mouse_event_with_mods(
        &self,
        button: TerminalMouseButton,
        action: TerminalMouseAction,
        mods: TerminalModifiers,
        col_0: u16,
        row_0: u16,
    ) -> Option<Vec<u8>> {
        crate::terminal_input::encode_mouse_event(
            button,
            action,
            mods,
            col_0,
            row_0,
            self.cols,
            self.rows,
            *self.term.mode(),
        )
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
            usize::from(self.rows)
        } else {
            self.term
                .grid()
                .history_size()
                .saturating_add(usize::from(self.rows))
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
            let total_sb = self.term.grid().history_size();
            let offset = self.term.grid().display_offset().min(total_sb);
            Some((total_sb - offset) + row_idx)
        }
    }

    fn grid_line_for_abs(&self, abs_row: usize) -> Option<Line> {
        if self.in_alternate_screen() {
            if abs_row >= usize::from(self.rows) {
                return None;
            }
            Some(Line(abs_row as i32))
        } else {
            let total_sb = self.term.grid().history_size();
            if abs_row >= total_sb.saturating_add(usize::from(self.rows)) {
                return None;
            }
            Some(Line(abs_row as i32 - total_sb as i32))
        }
    }

    pub(crate) fn row_cells_at_abs(&self, abs_row: usize) -> Option<Vec<TerminalCell>> {
        let line = self.grid_line_for_abs(abs_row)?;
        let row = &self.term.grid()[line];
        let cols = usize::from(self.cols).min(row.len());
        let mut out = Vec::with_capacity(cols);
        for c in 0..cols {
            let cell = &row[Column(c)];
            let link_id = cell.hyperlink().and_then(|link| {
                self.hyperlinks
                    .iter()
                    .position(|u| u.as_str() == link.uri())
                    .and_then(|pos| u32::try_from(pos + 1).ok())
                    .and_then(NonZeroU32::new)
            });
            out.push(self.convert_cell(cell, link_id));
        }
        Some(out)
    }

    pub(crate) fn viewport_alac_cell(&self, vis_row: usize, col: usize) -> Option<&AlacCell> {
        if vis_row >= usize::from(self.rows) || col >= usize::from(self.cols) {
            return None;
        }
        let offset = if self.in_alternate_screen() {
            0
        } else {
            self.term.grid().display_offset()
        };
        let line = Line(vis_row as i32 - offset as i32);
        let row = &self.term.grid()[line];
        if col >= row.len() {
            return None;
        }
        Some(&row[Column(col)])
    }

    pub(crate) fn term_colors(&self) -> &AlacColors {
        self.term.colors()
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
            let Some(line) = self.grid_line_for_abs(abs_row) else {
                continue;
            };
            let grid_row = &self.term.grid()[line];
            let row_len = cols.min(grid_row.len());
            if row_len == 0 {
                continue;
            }
            let c0 = if abs_row == first_row {
                usize::from(start_col).min(row_len.saturating_sub(1))
            } else {
                0
            };
            let c1 = if abs_row == last_row {
                usize::from(end_col).min(row_len.saturating_sub(1))
            } else {
                row_len.saturating_sub(1)
            };
            let wrapped = abs_row < last_row
                && grid_row[Column(row_len - 1)]
                    .flags
                    .contains(AlacFlags::WRAPLINE);
            let start = if grid_row[Column(c0)]
                .flags
                .contains(AlacFlags::WIDE_CHAR_SPACER)
            {
                c0.saturating_sub(1)
            } else {
                c0
            };
            let end = (c1 + 1).min(row_len);
            let mut raw = String::new();
            for c in start..end {
                let cell = &grid_row[Column(c)];
                if cell
                    .flags
                    .intersects(AlacFlags::WIDE_CHAR_SPACER | AlacFlags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                raw.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    for &zch in zw {
                        raw.push(zch);
                    }
                }
            }
            content |= !raw.trim_end().is_empty();
            out.push_str(if wrapped { &raw } else { raw.trim_end() });
            if !wrapped && abs_row < last_row {
                out.push('\n');
            }
        }
        content.then_some(out)
    }

    #[must_use]
    pub fn scrollback(&self) -> &VecDeque<String> {
        &self.scrollback_cache
    }

    /// Number of retained scrollback lines in the primary history buffer.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        if self.in_alternate_screen() {
            self.scrollback_cache.len()
        } else {
            self.term.grid().history_size()
        }
    }

    /// Approximate retained scrollback memory footprint in bytes (capped at `MAX_VIEWER_SCROLLBACK_BYTES`).
    #[must_use]
    pub const fn scrollback_bytes(&self) -> usize {
        self.scrollback_bytes
    }

    /// Current scrollback viewport offset (`0` = pinned to live bottom, `> 0` = scrolled up).
    #[must_use]
    pub fn scroll_offset(&self) -> usize {
        if self.in_alternate_screen() {
            0
        } else {
            self.term.grid().display_offset()
        }
    }

    /// Scrolls the viewport up (`delta > 0`) into scrollback or down (`delta < 0`) toward live bottom.
    pub fn scroll_lines(&mut self, delta: isize) {
        if self.in_alternate_screen() {
            return;
        }
        let clamped = delta.clamp(isize::from(i16::MIN), isize::from(i16::MAX)) as i32;
        self.term.scroll_display(Scroll::Delta(clamped));
        self.sync_viewport_cache();
    }

    /// Pins the terminal viewport back to the live bottom (`scroll_offset = 0`).
    pub fn scroll_to_bottom(&mut self) {
        if self.term.grid().display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
            self.sync_viewport_cache();
        }
    }

    /// Clears visible grid contents, saved scrollback history, and selection, resetting cursor to `(0, 0)`.
    pub fn clear_scrollback(&mut self) {
        self.force_flush_sync_update();
        // Clear viewport first (which pushes viewport lines into primary history), then clear saved history.
        self.term.clear_screen(ClearMode::All);
        self.term.clear_screen(ClearMode::Saved);
        self.term.goto(0, 0);
        self.term.scroll_display(Scroll::Bottom);
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.selection = None;
        self.scrollback_cache.clear();
        self.scrollback_bytes = 0;
        self.sync_caches(true);
    }

    /// Zero-allocation slice lookup for visible row `row_idx` (`0..self.rows`) at the current `scroll_offset`.
    #[must_use]
    pub fn viewport_row(&self, row_idx: usize) -> Option<&[TerminalCell]> {
        self.viewport_cache.get(row_idx).map(Vec::as_slice)
    }

    /// Returns the `rows` visible grid rows accounting for `scroll_offset`, normalized to `cols`.
    #[must_use]
    pub fn visible_viewport_rows(&self) -> Vec<Vec<TerminalCell>> {
        self.viewport_cache.clone()
    }

    fn format_grid_line_range(&self, line: Line, end_col: usize) -> String {
        let grid_row = &self.term.grid()[line];
        let limit = end_col.min(usize::from(self.cols)).min(grid_row.len());
        let mut raw = String::new();
        for c in 0..limit {
            let cell = &grid_row[Column(c)];
            if cell
                .flags
                .intersects(AlacFlags::WIDE_CHAR_SPACER | AlacFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            raw.push(cell.c);
            if let Some(zw) = cell.zerowidth() {
                for &zch in zw {
                    raw.push(zch);
                }
            }
        }
        raw
    }

    #[must_use]
    pub fn line_text(&self, row: u16) -> Option<String> {
        if row >= self.rows {
            return None;
        }
        Some(
            self.format_grid_line_range(Line(i32::from(row)), usize::from(self.cols))
                .trim_end()
                .to_owned(),
        )
    }

    /// Returns visible screen lines with trailing spaces preserved up to the cursor on the active line.
    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        let (cur_row, cur_col) = self.cursor();
        let cols = usize::from(self.cols);
        (0..usize::from(self.rows))
            .map(|row_idx| {
                let line = Line(row_idx as i32);
                if row_idx == usize::from(cur_row) {
                    let grid_row = &self.term.grid()[line];
                    let row_len = cols.min(grid_row.len());
                    let last_non_space_col = (0..row_len)
                        .rev()
                        .find(|&c| {
                            let cell = &grid_row[Column(c)];
                            !cell.flags.intersects(
                                AlacFlags::WIDE_CHAR_SPACER | AlacFlags::LEADING_WIDE_CHAR_SPACER,
                            ) && (cell.c != ' ' || cell.zerowidth().is_some_and(|z| !z.is_empty()))
                        })
                        .map_or(0, |c| c + 1);
                    let min_col = usize::from(cur_col).min(row_len);
                    if last_non_space_col >= min_col {
                        self.format_grid_line_range(line, row_len)
                            .trim_end()
                            .to_owned()
                    } else {
                        self.format_grid_line_range(line, min_col)
                    }
                } else {
                    self.format_grid_line_range(line, cols)
                        .trim_end()
                        .to_owned()
                }
            })
            .collect()
    }

    /// Resizes the VT100 grid with full `alacritty_terminal` reflow and scrollback preservation.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
        if cols == 0 || rows == 0 {
            return Err(TerminalError::InvalidDimensions { cols, rows });
        }
        self.cols = cols;
        self.rows = rows;
        self.scroll_top = 0;
        self.scroll_bottom = rows.saturating_sub(1);
        let dims = TermDimensions::new(cols, rows);
        self.term.resize(dims);
        if !self.in_alternate_screen() {
            self.term
                .grid_mut()
                .update_history(max_history_lines_for_cols(cols));
        }
        self.sync_caches(true);
        if let Some(sel) = self.selection {
            self.set_selection(sel);
        }
        Ok(())
    }

    /// Feeds raw VT100/UTF-8 bytes from a PTY `socketpair` into the `alacritty_terminal` engine.
    pub fn feed_bytes(&mut self, data: &[u8]) {
        self.feed_bytes_inner(data, false);
    }

    /// Feeds historical scrollback bytes into `alacritty_terminal` while discarding terminal query
    /// replies (`DSR`/`DA1`/`DA2`/`Kitty`/`OSC 10-12`/`CSI 14-18 t`) and stale `OSC 52` clipboard
    /// writes so session reattach never injects stale replies into live PTY stdin or overwrites clipboard.
    pub fn feed_replay_bytes(&mut self, data: &[u8]) {
        self.feed_bytes_inner(data, true);
    }

    fn feed_bytes_inner(&mut self, data: &[u8], replay: bool) {
        if data.is_empty() {
            if !replay {
                let _ = self.flush_expired_sync_update();
            }
            return;
        }
        if !replay {
            let _ = self.flush_expired_sync_update();
        }

        // Observe passive metadata hooks (OSC 7 CWD, OSC 21337/7501 agent status).
        {
            let mut osc_observer = PassiveOscObserver {
                cwd: &mut self.cwd,
                cwd_host: &mut self.cwd_host,
                osc_agent_signal: &mut self.osc_agent_signal,
            };
            self.osc_parser.advance(&mut osc_observer, data);
        }

        // Advance the full VT/xterm/Kitty/sync-output parser into `alacritty_terminal::Term`.
        let was_alt = self.in_alternate_screen();
        let prev_history = self.term.grid().history_size();
        {
            let mut handler = MuxTermHandler {
                term: &mut self.term,
                scroll_top: &mut self.scroll_top,
                scroll_bottom: &mut self.scroll_bottom,
                rows: self.rows,
            };
            self.processor.advance(&mut handler, data);
            // Flush any truncated `?2026h` frame in historical scrollback before discarding side effects.
            if replay && self.processor.sync_timeout().sync_timeout().is_some() {
                self.processor.stop_sync(&mut handler);
            }
        }
        self.drain_term_events(replay);
        if replay {
            self.pending_pty_writes.clear();
            self.pending_clipboard_store = None;
        }

        // Only refresh visible caches when not paused inside a `?2026h` synchronized update.
        if !self.is_synchronized_update_active() {
            let now_alt = self.in_alternate_screen();
            let mut force_full_sb = false;
            if was_alt != now_alt {
                self.selection = None;
                force_full_sb = !now_alt;
            } else if !now_alt {
                let new_history = self.term.grid().history_size();
                if new_history < prev_history {
                    self.selection = None;
                    force_full_sb = true;
                }
            }
            self.sync_caches(force_full_sb);
        }
    }

    fn push_pty_reply(&mut self, bytes: &[u8]) {
        if self.pending_pty_writes.len().saturating_add(bytes.len()) <= MAX_PENDING_PTY_WRITES {
            self.pending_pty_writes.extend(bytes);
        }
    }

    fn drain_term_events(&mut self, suppress_side_effects: bool) {
        let drained: Vec<AlacEvent> = match self.events.lock() {
            Ok(mut guard) => guard.drain(..).collect(),
            Err(_) => return,
        };
        for event in drained {
            match event {
                AlacEvent::PtyWrite(text) => {
                    if !suppress_side_effects {
                        self.push_pty_reply(text.as_bytes());
                    }
                }
                AlacEvent::ColorRequest(index, formatter) => {
                    if !suppress_side_effects {
                        let rgb = self.palette.resolve_index(index, self.term.colors());
                        let reply = formatter(rgb);
                        self.push_pty_reply(reply.as_bytes());
                    }
                }
                AlacEvent::TextAreaSizeRequest(formatter) => {
                    if !suppress_side_effects {
                        let ws = AlacWindowSize {
                            num_lines: self.rows,
                            num_cols: self.cols,
                            cell_width: TERM_CELL_WIDTH.round() as u16,
                            cell_height: TERM_LINE_HEIGHT.round() as u16,
                        };
                        let reply = formatter(ws);
                        self.push_pty_reply(reply.as_bytes());
                    }
                }
                AlacEvent::Title(title) => {
                    self.title = Some(title);
                }
                AlacEvent::ResetTitle => {
                    self.title = None;
                }
                AlacEvent::Bell => {
                    if !suppress_side_effects {
                        self.bell_count = self.bell_count.saturating_add(1);
                    }
                }
                AlacEvent::ClipboardStore(_ty, text) => {
                    if !suppress_side_effects {
                        self.pending_clipboard_store = Some(text);
                    }
                }
                AlacEvent::MouseCursorDirty
                | AlacEvent::ClipboardLoad(_, _)
                | AlacEvent::CursorBlinkingChange
                | AlacEvent::Wakeup
                | AlacEvent::Exit
                | AlacEvent::ChildExit(_) => {}
            }
        }
    }

    fn intern_hyperlink(&mut self, uri: &str) -> Option<NonZeroU32> {
        if let Some(pos) = self.hyperlinks.iter().position(|existing| existing == uri) {
            return u32::try_from(pos + 1).ok().and_then(NonZeroU32::new);
        }
        if self.hyperlinks.len() >= MAX_HYPERLINKS {
            return None;
        }
        self.hyperlinks.push(uri.to_owned());
        u32::try_from(self.hyperlinks.len())
            .ok()
            .and_then(NonZeroU32::new)
    }

    fn convert_cell(&self, cell: &AlacCell, hyperlink_id: Option<NonZeroU32>) -> TerminalCell {
        let flags = cell.flags;
        let is_dim_named = matches!(
            cell.fg,
            AlacColor::Named(
                NamedColor::DimBlack
                    | NamedColor::DimRed
                    | NamedColor::DimGreen
                    | NamedColor::DimYellow
                    | NamedColor::DimBlue
                    | NamedColor::DimMagenta
                    | NamedColor::DimCyan
                    | NamedColor::DimWhite
                    | NamedColor::DimForeground
            )
        );
        TerminalCell {
            ch: cell.c,
            fg: alac_color_to_terminal_color(cell.fg, false),
            bg: alac_color_to_terminal_color(cell.bg, true),
            bold: flags.contains(AlacFlags::BOLD),
            dim: flags.contains(AlacFlags::DIM) || is_dim_named,
            italic: flags.contains(AlacFlags::ITALIC),
            underline: flags.intersects(AlacFlags::ALL_UNDERLINES),
            strikethrough: flags.contains(AlacFlags::STRIKEOUT),
            hidden: flags.contains(AlacFlags::HIDDEN),
            inverse: flags.contains(AlacFlags::INVERSE),
            wide_continuation: flags
                .intersects(AlacFlags::WIDE_CHAR_SPACER | AlacFlags::LEADING_WIDE_CHAR_SPACER),
            soft_wrap: flags.contains(AlacFlags::WRAPLINE),
            hyperlink_id,
        }
    }

    fn sync_viewport_cache(&mut self) {
        let rows = usize::from(self.rows);
        let cols = usize::from(self.cols);
        let offset = if self.in_alternate_screen() {
            0
        } else {
            self.term.grid().display_offset()
        };
        // Rebuild the visible hyperlink intern table per viewport sync so long sessions
        // with >1,024 distinct historical URIs never permanently saturate.
        self.hyperlinks.clear();
        if self.viewport_cache.len() != rows {
            self.viewport_cache
                .resize_with(rows, || vec![TerminalCell::default(); cols]);
        }
        let mut uris_to_intern: Vec<(usize, usize, String)> = Vec::new();
        for vis_row in 0..rows {
            let line = Line(vis_row as i32 - offset as i32);
            let grid_row = &self.term.grid()[line];
            let row_len = cols.min(grid_row.len());
            for c in 0..row_len {
                let cell = &grid_row[Column(c)];
                if let Some(link) = cell.hyperlink() {
                    uris_to_intern.push((vis_row, c, link.uri().to_owned()));
                }
                let converted = self.convert_cell(cell, None);
                if let Some(out_row) = self.viewport_cache.get_mut(vis_row) {
                    if out_row.len() != cols {
                        out_row.resize(cols, TerminalCell::default());
                    }
                    if let Some(slot) = out_row.get_mut(c) {
                        *slot = converted;
                    }
                }
            }
            if row_len < cols {
                if let Some(out_row) = self.viewport_cache.get_mut(vis_row) {
                    if out_row.len() != cols {
                        out_row.resize(cols, TerminalCell::default());
                    }
                    for slot in out_row.iter_mut().skip(row_len) {
                        *slot = TerminalCell::default();
                    }
                }
            }
        }
        for (r, c, uri) in uris_to_intern {
            if let Some(id) = self.intern_hyperlink(&uri) {
                if let Some(cell) = self.viewport_cache.get_mut(r).and_then(|row| row.get_mut(c)) {
                    cell.hyperlink_id = Some(id);
                }
            }
        }
    }

    fn format_grid_line_text(&self, line: Line) -> String {
        self.format_grid_line_range(line, usize::from(self.cols))
            .trim_end()
            .to_owned()
    }

    fn sync_caches(&mut self, force_full_scrollback: bool) {
        self.sync_viewport_cache();
        if !self.in_alternate_screen() {
            let history = self.term.grid().history_size();
            let cols = usize::from(self.cols);
            self.scrollback_bytes = history
                .saturating_mul(cols.max(MIN_COLUMNS))
                .saturating_mul(std::mem::size_of::<AlacCell>());
            let prev_len = self.scrollback_cache.len();
            if force_full_scrollback || history < prev_len {
                let mut next_sb = VecDeque::with_capacity(history);
                for idx in 0..history {
                    let line = Line(idx as i32 - history as i32);
                    next_sb.push_back(self.format_grid_line_text(line));
                }
                self.scrollback_cache = next_sb;
            } else if history > prev_len {
                let delta = history - prev_len;
                for offset in (1..=delta).rev() {
                    let line = Line(-(offset as i32));
                    self.scrollback_cache
                        .push_back(self.format_grid_line_text(line));
                }
            } else if history > 0 {
                // At scrollback cap, refresh the recent tail used by status detectors.
                let tail = history.min(8);
                for back in 1..=tail {
                    let line = Line(-(back as i32));
                    let idx = history - back;
                    let text = self.format_grid_line_text(line);
                    if let Some(slot) = self.scrollback_cache.get_mut(idx) {
                        *slot = text;
                    }
                }
            }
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
    outbound_queue: VecDeque<u8>,
    link_state: SessionLinkState,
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
            outbound_queue: VecDeque::new(),
            link_state: SessionLinkState::Connected,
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
            outbound_queue: VecDeque::new(),
            link_state: SessionLinkState::Connected,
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
            outbound_queue: VecDeque::new(),
            link_state: SessionLinkState::Connected,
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
            outbound_queue: VecDeque::new(),
            link_state: SessionLinkState::Connected,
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

    /// Display name of the active session.
    #[must_use]
    pub fn session_name(&self) -> &str {
        if self.session_name.trim().is_empty() {
            &self.session_id
        } else {
            &self.session_name
        }
    }

    /// Sets the active session display name.
    pub fn set_session_name(&mut self, name: impl Into<String>) {
        self.session_name = name.into();
    }

    /// Attaches a `stream.open` `socketpair` `UnixStream` in non-blocking mode for raw VT100 I/O.
    pub fn attach_stream(&mut self, stream: UnixStream) -> Result<(), TerminalError> {
        stream.set_nonblocking(true)?;
        self.stream = Some(stream);
        self.outbound_queue.clear();
        self.link_state = SessionLinkState::Connected;
        let palette = self.screen.palette;
        let mut fresh = Vt100Screen::new(self.screen.cols(), self.screen.rows())?;
        fresh.palette = palette;
        self.screen = fresh;
        Ok(())
    }

    pub fn detach_stream(&mut self) {
        self.stream = None;
        self.outbound_queue.clear();
        self.link_state = SessionLinkState::Disconnected;
        self.screen.clear_selection();
    }

    /// Updates the RGB palette used by OSC 10/11/12/4 terminal color queries.
    pub fn set_theme_colors(&mut self, theme: &ResolvedTheme) {
        self.screen.set_theme_colors(theme);
    }

    /// Drains the latest OSC 52 clipboard payload emitted by the terminal application, if any.
    pub fn take_pending_clipboard_store(&mut self) -> Option<String> {
        self.screen.take_pending_clipboard_store()
    }

    /// Feeds historical scrollback bytes during attach/reattach without emitting terminal query
    /// replies into the live PTY or overwriting the clipboard via stale `OSC 52`.
    pub fn feed_replay_bytes(&mut self, data: &[u8]) {
        self.screen.feed_replay_bytes(data);
    }

    /// Clears visible grid contents, saved scrollback history, and selection, resetting cursor to `(0, 0)`.
    pub fn clear_scrollback(&mut self) {
        self.screen.clear_scrollback();
    }

    /// Returns `true` when alternate-screen wheel-to-cursor translation (`?1007h`) is active.
    #[must_use]
    pub fn alternate_scroll_enabled(&self) -> bool {
        self.screen.alternate_scroll_enabled()
    }

    /// Number of queued outbound bytes waiting for socket writability (e.g. during large pastes).
    #[must_use]
    pub fn pending_outbound_len(&self) -> usize {
        self.outbound_queue.len()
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
    pub fn scroll_offset(&self) -> usize {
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
    pub fn bracketed_paste(&self) -> bool {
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
        let vp = terminal_viewport_layout(pane, self.is_offline_banner_visible());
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

    /// Encodes a pointer or scroll event over `pane` into VT100 mouse bytes when mouse reporting is active.
    #[must_use]
    pub fn encode_viewport_mouse(
        &self,
        pane: Rect,
        pt: (f64, f64),
        button: TerminalMouseButton,
        action: TerminalMouseAction,
    ) -> Option<Vec<u8>> {
        self.encode_viewport_mouse_with_mods(
            pane,
            pt,
            button,
            action,
            TerminalModifiers::default(),
        )
    }

    /// Encodes a pointer, drag, hover, or scroll event with modifier bits (`Shift`/`Alt`/`Ctrl`).
    #[must_use]
    pub fn encode_viewport_mouse_with_mods(
        &self,
        pane: Rect,
        pt: (f64, f64),
        button: TerminalMouseButton,
        action: TerminalMouseAction,
        mods: TerminalModifiers,
    ) -> Option<Vec<u8>> {
        if !self.screen.mouse_reporting_enabled() {
            return None;
        }
        let (vis_row, col) = self.viewport_point_to_grid_cell(pane, pt)?;
        self.screen
            .encode_mouse_event_with_mods(button, action, mods, col, vis_row)
    }

    fn enqueue_screen_pty_replies(&mut self) {
        if self.screen.has_pending_pty_writes() {
            let replies = self.screen.take_pending_pty_writes();
            self.outbound_queue.extend(replies);
        }
    }

    /// Drains as many queued outbound bytes as the non-blocking PTY socket accepts without
    /// ever dropping unwritten bytes on `WouldBlock`.
    pub fn flush_outbound(&mut self) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            return if self.outbound_queue.is_empty() {
                Ok(0)
            } else {
                Err(TerminalError::NotAttached)
            };
        }
        let mut flushed = 0usize;
        let mut disconnect = false;
        let mut write_err = None;
        if let Some(ref mut stream) = self.stream {
            while !self.outbound_queue.is_empty() {
                let (head, _) = self.outbound_queue.as_slices();
                if head.is_empty() {
                    self.outbound_queue.make_contiguous();
                    continue;
                }
                match stream.write(head) {
                    Ok(0) => {
                        disconnect = true;
                        write_err = Some(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "PTY stream closed during write",
                        ));
                        break;
                    }
                    Ok(n) => {
                        self.outbound_queue.drain(..n);
                        flushed = flushed.saturating_add(n);
                    }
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
            self.outbound_queue.clear();
            self.link_state = SessionLinkState::Disconnected;
        }
        if let Some(err) = write_err {
            return Err(TerminalError::Io(err));
        }
        Ok(flushed)
    }

    /// Enqueues interactive user keystrokes or pastes into the non-truncating outbound PTY queue
    /// and flushes immediately while preserving any `WouldBlock` remainder for subsequent polls.
    pub fn send_input(&mut self, bytes: &[u8]) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            return Err(TerminalError::NotAttached);
        }
        self.enqueue_screen_pty_replies();
        if !bytes.is_empty() {
            self.outbound_queue.extend(bytes);
        }
        let _ = self.flush_outbound()?;
        Ok(bytes.len())
    }

    /// Drains all currently readable bytes from the non-blocking `socketpair` into the VT100 grid,
    /// flushes expired `?2026` synchronized updates, and writes back queued outbound bytes and
    /// `Event::PtyWrite` terminal query replies.
    pub fn poll_output(&mut self) -> Result<usize, TerminalError> {
        if self.stream.is_none() {
            let flushed_sync = self.screen.flush_expired_sync_update();
            return Ok(usize::from(flushed_sync));
        }
        self.enqueue_screen_pty_replies();
        if !self.outbound_queue.is_empty() {
            let _ = self.flush_outbound()?;
            if self.stream.is_none() {
                return Ok(0);
            }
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
        let flushed_sync = self.screen.flush_expired_sync_update();

        if eof {
            self.stream = None;
            self.outbound_queue.clear();
            self.link_state = SessionLinkState::Disconnected;
        }
        if let Some(err) = read_err {
            return Err(TerminalError::Io(err));
        }
        if self.stream.is_some() {
            self.enqueue_screen_pty_replies();
            if !self.outbound_queue.is_empty() {
                let _ = self.flush_outbound()?;
            }
        }
        Ok(total.max(usize::from(flushed_sync)))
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

    /// Appends the full Variant `#16` Center Terminal and `#v16Telemetry`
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
            true,
            scene,
            hit_rects,
        );
    }

    /// Returns `true` when the offline/reconnecting link banner is shown above the VT100 grid.
    #[must_use]
    pub fn is_offline_banner_visible(&self) -> bool {
        self.telemetry.link_offline || self.link_state != SessionLinkState::Connected
    }

    /// Computes the exact VT100 `(cols, rows)` fitting `pane_rect` for this terminal's
    /// current offline banner visibility.
    #[must_use]
    pub fn grid_for_pane(&self, pane_rect: Rect) -> (u16, u16) {
        terminal_grid_for_pane(pane_rect, self.is_offline_banner_visible())
    }

    /// Appends the center terminal scene with explicit viewport focus state so callers can
    /// render a solid cursor + subtle active viewport border when driving the PTY directly,
    /// or a hollow outline cursor when sidebars or overlays hold keyboard focus.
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

            let show_offline = self.is_offline_banner_visible();
            let vp = terminal_viewport_layout(pane, show_offline);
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
                let total_sb = self.screen.scrollback_len();
                let visible_rows = usize::from(self.screen.rows());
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

fn terminal_viewport_layout(pane: Rect, show_offline: bool) -> TerminalViewportLayout {
    let main_rect = main_frame_rect(pane);
    let viewport_rect = main_rect;
    let content_w = (viewport_rect.width - FRAME_CONTENT_INSET * 2.0).max(0.0);
    let viewport_inner_h = (viewport_rect.height - FRAME_CONTENT_INSET * 2.0).max(0.0);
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
/// telemetry strip, frame inset, offline banner, and terminal grid padding.
#[must_use]
pub fn terminal_grid_for_pane(pane: Rect, show_offline: bool) -> (u16, u16) {
    let pane = sanitize_pane(pane);
    let vp = terminal_viewport_layout(pane, show_offline);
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
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    hyperlink_id: Option<NonZeroU32>,
}

fn resolve_alac_color(
    color: AlacColor,
    is_bg: bool,
    overrides: &AlacColors,
    theme: &ResolvedTheme,
) -> Option<ColorRgba> {
    match color {
        AlacColor::Spec(rgb) => Some(ColorRgba::rgb(rgb.r, rgb.g, rgb.b)),
        AlacColor::Indexed(idx) => {
            if let Some(rgb) = overrides[usize::from(idx)] {
                Some(ColorRgba::rgb(rgb.r, rgb.g, rgb.b))
            } else {
                Some(resolve_terminal_color(TerminalColor::Indexed(idx), theme))
            }
        }
        AlacColor::Named(named) => {
            if let Some(rgb) = overrides[named] {
                return Some(ColorRgba::rgb(rgb.r, rgb.g, rgb.b));
            }
            let t = &theme.tokens;
            match named {
                NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                    if is_bg {
                        Some(t.text)
                    } else {
                        None
                    }
                }
                NamedColor::Background => {
                    if is_bg {
                        None
                    } else {
                        Some(t.term_bg)
                    }
                }
                NamedColor::Cursor => Some(t.accent),
                other => alac_color_to_terminal_color(AlacColor::Named(other), is_bg)
                    .map(|c| resolve_terminal_color(c, theme)),
            }
        }
    }
}

fn effective_cell_style(
    cell: &TerminalCell,
    alac_cell: Option<&AlacCell>,
    overrides: &AlacColors,
    is_solid_block_cursor: bool,
    theme: &ResolvedTheme,
) -> ResolvedCellStyle {
    let t = &theme.tokens;
    if is_solid_block_cursor {
        return ResolvedCellStyle {
            fg: contrast_on(t.accent),
            bg: None,
            bold: cell.bold,
            dim: false,
            italic: cell.italic,
            underline: cell.underline,
            strikethrough: cell.strikethrough,
            hyperlink_id: cell.hyperlink_id,
        };
    }
    let default_fg = if cell.hyperlink_id.is_some() {
        t.accent
    } else {
        t.text
    };
    let (base_fg, base_bg) = if let Some(ac) = alac_cell {
        let fg = resolve_alac_color(ac.fg, false, overrides, theme).unwrap_or(default_fg);
        let bg = resolve_alac_color(ac.bg, true, overrides, theme);
        (fg, bg)
    } else {
        let fg = cell
            .fg
            .map_or(default_fg, |c| resolve_terminal_color(c, theme));
        let bg = cell.bg.map(|c| resolve_terminal_color(c, theme));
        (fg, bg)
    };
    if cell.inverse {
        ResolvedCellStyle {
            fg: base_bg.unwrap_or(t.term_bg),
            bg: Some(base_fg),
            bold: cell.bold,
            dim: cell.dim,
            italic: cell.italic,
            underline: cell.underline,
            strikethrough: cell.strikethrough,
            hyperlink_id: cell.hyperlink_id,
        }
    } else {
        ResolvedCellStyle {
            fg: base_fg,
            bg: base_bg,
            bold: cell.bold,
            dim: cell.dim,
            italic: cell.italic,
            underline: cell.underline,
            strikethrough: cell.strikethrough,
            hyperlink_id: cell.hyperlink_id,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_cursor_quad(
    scene: &mut RenderScene,
    cursor_x: f64,
    cursor_y: f64,
    cursor_cols: f64,
    grid_right: f64,
    grid_bottom: f64,
    accent: ColorRgba,
    viewport_focused: bool,
    shape: CursorShape,
) {
    if shape == CursorShape::Hidden {
        return;
    }
    let cursor_w = (TERM_CELL_WIDTH * cursor_cols).min((grid_right - cursor_x).max(0.0));
    if cursor_x + TERM_CELL_WIDTH <= grid_right
        && cursor_w > 0.0
        && cursor_y + TERM_LINE_HEIGHT <= grid_bottom
    {
        let effective_shape = if !viewport_focused && shape == CursorShape::Block {
            CursorShape::HollowBlock
        } else {
            shape
        };
        let quad = match effective_shape {
            CursorShape::Block => SceneQuad::new(
                "terminal_cursor",
                "decoration",
                cursor_x,
                cursor_y,
                cursor_w,
                TERM_LINE_HEIGHT,
                accent,
            )
            .with_z_layer(Z_PANEL),
            CursorShape::HollowBlock => SceneQuad::new(
                "terminal_cursor",
                "decoration",
                cursor_x,
                cursor_y,
                cursor_w,
                TERM_LINE_HEIGHT,
                ColorRgba::rgba(0, 0, 0, 0),
            )
            .with_border(accent, 1.5)
            .with_z_layer(Z_PANEL),
            CursorShape::Beam => {
                let color = if viewport_focused {
                    accent
                } else {
                    ColorRgba::rgba(accent.r, accent.g, accent.b, 140)
                };
                SceneQuad::new(
                    "terminal_cursor",
                    "decoration",
                    cursor_x,
                    cursor_y,
                    2.0,
                    TERM_LINE_HEIGHT,
                    color,
                )
                .with_z_layer(Z_PANEL)
            }
            CursorShape::Underline => {
                let color = if viewport_focused {
                    accent
                } else {
                    ColorRgba::rgba(accent.r, accent.g, accent.b, 140)
                };
                SceneQuad::new(
                    "terminal_cursor",
                    "decoration",
                    cursor_x,
                    cursor_y + TERM_LINE_HEIGHT - 2.0,
                    cursor_w,
                    2.0,
                    color,
                )
                .with_z_layer(Z_PANEL)
            }
            CursorShape::Hidden => return,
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
    let cursor_shape = screen.cursor_shape();
    let show_cursor = live_cursor && screen.cursor_visible() && cursor_shape != CursorShape::Hidden;
    let solid_block_cursor = viewport_focused && cursor_shape == CursorShape::Block;
    let term_colors = screen.term_colors();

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
                        && !c.dim
                        && !c.italic
                        && !c.underline
                        && !c.strikethrough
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
                1.0,
                grid_right,
                grid_bottom,
                t.accent,
                viewport_focused,
                cursor_shape,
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
        let cursor_is_wide = is_cursor_row
            && cursor_col_idx + 1 < row_cells.len()
            && row_cells[cursor_col_idx + 1].wide_continuation;
        let last_non_trivial = row_cells
            .iter()
            .rposition(|c| {
                c.ch != ' '
                    || c.bg.is_some()
                    || c.inverse
                    || c.underline
                    || c.strikethrough
                    || c.wide_continuation
                    || c.hyperlink_id.is_some()
            })
            .map_or(0, |idx| idx + 1);

        let mut col = 0usize;
        while col < last_non_trivial {
            // Never start a text run on an orphaned wide continuation spacer.
            if row_cells[col].wide_continuation {
                col += 1;
                continue;
            }
            let run_x = grid_x + (col as f64) * TERM_CELL_WIDTH;
            if run_x >= grid_right {
                break;
            }
            let first_cursor = solid_block_cursor
                && is_cursor_row
                && (col == cursor_col_idx || (cursor_is_wide && col == cursor_col_idx + 1));
            let first_alac = screen.viewport_alac_cell(row_idx, col);
            let style = effective_cell_style(
                &row_cells[col],
                first_alac,
                term_colors,
                first_cursor,
                theme,
            );
            let mut text = String::new();
            let mut fallback_quad_cols: Vec<(usize, char)> = Vec::new();
            let start_col = col;

            while col < last_non_trivial {
                let cell_x = grid_x + (col as f64) * TERM_CELL_WIDTH;
                if cell_x >= grid_right {
                    break;
                }
                let is_cur = solid_block_cursor
                    && is_cursor_row
                    && (col == cursor_col_idx || (cursor_is_wide && col == cursor_col_idx + 1));
                let cell = &row_cells[col];
                let alac_cell = screen.viewport_alac_cell(row_idx, col);
                if col > start_col
                    && effective_cell_style(cell, alac_cell, term_colors, is_cur, theme) != style
                {
                    break;
                }
                if cell.wide_continuation {
                    col += 1;
                    continue;
                }
                if cell.hidden {
                    text.push(' ');
                    if col + 1 < row_cells.len() && row_cells[col + 1].wide_continuation {
                        text.push(' ');
                    }
                    col += 1;
                    continue;
                }
                match classify_glyph_fallback(cell.ch) {
                    GlyphFallback::RenderedQuads => {
                        fallback_quad_cols.push((col, cell.ch));
                        text.push(' ');
                    }
                    GlyphFallback::Substitute(sub) => text.push(sub),
                    GlyphFallback::Native => {
                        text.push(cell.ch);
                        if let Some(zw) = alac_cell.and_then(AlacCell::zerowidth) {
                            for &zch in zw {
                                text.push(zch);
                            }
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

            let has_underline = style.underline || style.hyperlink_id.is_some();
            if text.chars().any(|c| c != ' ') || has_underline || style.strikethrough {
                let grid_style = CellGridStyle::new(TERM_CELL_WIDTH as f32)
                    .with_italic(style.italic)
                    .with_dim(style.dim)
                    .with_underline(has_underline)
                    .with_strikethrough(style.strikethrough);
                scene.push_text(
                    SceneText::cell_grid(
                        format!("term_run_{row_idx}_{start_col}"),
                        Rect::new(
                            run_x,
                            row_y,
                            clipped_w.max(1.0),
                            TERM_LINE_HEIGHT,
                        ),
                        text,
                        TERM_FONT_SIZE,
                        style.bold,
                        style.fg,
                        grid_style,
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
                if cursor_is_wide { 2.0 } else { 1.0 },
                grid_right,
                grid_bottom,
                t.accent,
                viewport_focused,
                cursor_shape,
            );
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

fn resolve_xterm_256_color(idx: u8) -> ColorRgba {
    match idx {
        16..=231 => {
            let n = idx - 16;
            let cube = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            ColorRgba::rgb(cube(n / 36), cube((n % 36) / 6), cube(n % 6))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            ColorRgba::rgb(v, v, v)
        }
        _ => ColorRgba::rgb(0x18, 0x1c, 0x24),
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
            16..=255 => resolve_xterm_256_color(idx),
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
        for pane in panes {
            for show_offline in [false, true] {
                let mut term = PtyStreamTerminal::default_empty_80x24("grid-check");
                let mut tele = *term.telemetry();
                tele.link_offline = show_offline;
                term.set_telemetry(tele);

                let (cols, rows) = term.grid_for_pane(pane);
                assert_eq!((cols, rows), terminal_grid_for_pane(pane, show_offline));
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

                assert!(
                    !hit_rects
                        .iter()
                        .any(|r| r.id.starts_with("terminal_composer")),
                    "removed terminal_composer must not appear in hit_rects"
                );
                assert!(
                    !scene
                        .quads
                        .iter()
                        .any(|q| q.id.starts_with("terminal_composer")),
                    "removed terminal_composer must not appear in scene quads"
                );
                let main_rect = main_frame_rect(pane);
                let vp = hit_rects.iter().find(|r| r.id == "terminal_viewport");
                assert!(vp.is_some(), "missing terminal_viewport hit rect");
                if let Some(vp) = vp {
                    assert!((vp.x - main_rect.x).abs() < 0.01);
                    assert!((vp.y - main_rect.y).abs() < 0.01);
                    assert!((vp.width - main_rect.width).abs() < 0.01);
                    assert!((vp.height - main_rect.height).abs() < 0.01);
                }
                let expected_id = format!("term_run_{last_row}_0");
                let row_node = scene
                    .texts
                    .iter()
                    .find(|t| t.id == expected_id && t.text.contains(marker));
                assert!(
                    row_node.is_some(),
                    "row {last_row} clipped for pane={pane:?} offline={show_offline} grid={cols}x{rows}"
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
                    "cursor at ({last_row}, {}) clipped for pane={pane:?} offline={show_offline}",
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
                    "row {rows} unexpectedly fit for pane={pane:?} offline={show_offline}"
                );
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

        // Cell-grid text runs carry underline & italic CellGridStyle flags directly.
        let ital_run = scene.texts.iter().find(|t| t.id == "term_run_0_0");
        assert!(
            ital_run
                .and_then(SceneText::cell_grid_style)
                .is_some_and(|s| s.italic && !s.underline),
            "expected CellGridStyle italic run at col 0"
        );
        let ulin_run = scene.texts.iter().find(|t| t.id == "term_run_0_5");
        assert!(
            ulin_run
                .and_then(SceneText::cell_grid_style)
                .is_some_and(|s| s.underline && !s.italic),
            "expected CellGridStyle underline run for SGR 4 at col 5"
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
