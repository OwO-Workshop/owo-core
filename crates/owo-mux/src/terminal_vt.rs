//! Seam 1: Backend-agnostic VT100/xterm/Kitty terminal engine trait (`TerminalVt`),
//! OwO-owned terminal mode/cursor/cell/damage types, and the isolated `AlacrittyVt` adapter.
//!
//! All `alacritty_terminal` imports in `owo-mux` are strictly confined to the `alacritty_adapter`
//! module inside this file so swapping VT engines (e.g. `libghostty-vt`) is a single adapter swap.

use std::error::Error;
use std::fmt;
use std::io;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use owo_ctl::agent_profile::AgentActivitySignal;

use crate::palette::ResolvedTheme;
use crate::render_target::ColorRgba;

/// Maximum retained scrollback lines in the viewer's local VT100 screen buffer.
pub const MAX_VIEWER_SCROLLBACK_LINES: usize = 4_000;

/// Maximum retained scrollback bytes per terminal session (`CHARTER.md` §10 item 6: `4 MiB`).
pub const MAX_VIEWER_SCROLLBACK_BYTES: usize = 4 * 1024 * 1024;

/// Maximum retained OSC-8 hyperlink table entries per terminal screen.
const MAX_HYPERLINKS: usize = 1_024;

/// Maximum OSC payload byte length accepted by the passive OSC observer and URI validator.
const MAX_OSC_PAYLOAD_LEN: usize = 2_048;

/// Default cell width/height in logical pixels used for `CSI 14 t` pixel-size queries.
const DEFAULT_CELL_WIDTH_PX: u16 = 8;
const DEFAULT_CELL_HEIGHT_PX: u16 = 21;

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

/// Resolves xterm 256-color indices (`16..=255`) into RGB values.
#[must_use]
pub fn resolve_xterm_256_color(idx: u8) -> ColorRgba {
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

/// Resolves an OwO [`TerminalColor`] against the active [`ResolvedTheme`].
#[must_use]
pub fn resolve_terminal_color(color: TerminalColor, theme: &ResolvedTheme) -> ColorRgba {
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

/// OwO-owned terminal mode bitflags decoupled from any specific VT engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TermModes(u32);

impl TermModes {
    pub const NONE: Self = Self(0);
    pub const APP_CURSOR: Self = Self(1 << 0);
    pub const APP_KEYPAD: Self = Self(1 << 1);
    pub const SHOW_CURSOR: Self = Self(1 << 2);
    pub const ALT_SCREEN: Self = Self(1 << 3);
    pub const BRACKETED_PASTE: Self = Self(1 << 4);
    pub const FOCUS_IN_OUT: Self = Self(1 << 5);
    pub const MOUSE_REPORT_CLICK: Self = Self(1 << 6);
    pub const MOUSE_DRAG: Self = Self(1 << 7);
    pub const MOUSE_MOTION: Self = Self(1 << 8);
    pub const SGR_MOUSE: Self = Self(1 << 9);
    pub const ALTERNATE_SCROLL: Self = Self(1 << 10);
    pub const LINE_WRAP: Self = Self(1 << 11);
    pub const ORIGIN: Self = Self(1 << 12);
    pub const INSERT: Self = Self(1 << 13);
    pub const DISAMBIGUATE_ESC_CODES: Self = Self(1 << 14);
    pub const REPORT_EVENT_TYPES: Self = Self(1 << 15);
    pub const REPORT_ALTERNATE_KEYS: Self = Self(1 << 16);
    pub const REPORT_ALL_KEYS_AS_ESC: Self = Self(1 << 17);
    pub const REPORT_ASSOCIATED_TEXT: Self = Self(1 << 18);

    /// Any active mouse reporting mode (`?1000`, `?1002`, `?1003`).
    pub const MOUSE_MODE: Self =
        Self(Self::MOUSE_REPORT_CLICK.0 | Self::MOUSE_DRAG.0 | Self::MOUSE_MOTION.0);

    /// All Kitty keyboard protocol progressive enhancement flags.
    pub const KITTY_KEYBOARD_PROTOCOL: Self = Self(
        Self::DISAMBIGUATE_ESC_CODES.0
            | Self::REPORT_EVENT_TYPES.0
            | Self::REPORT_ALTERNATE_KEYS.0
            | Self::REPORT_ALL_KEYS_AS_ESC.0
            | Self::REPORT_ASSOCIATED_TEXT.0,
    );

    const ALL_BITS: u32 = (1 << 19) - 1;

    #[must_use]
    pub const fn empty() -> Self {
        Self::NONE
    }

    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & Self::ALL_BITS)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl Default for TermModes {
    fn default() -> Self {
        Self::SHOW_CURSOR | Self::LINE_WRAP | Self::ALTERNATE_SCROLL
    }
}

impl BitOr for TermModes {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for TermModes {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for TermModes {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for TermModes {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for TermModes {
    type Output = Self;

    fn not(self) -> Self::Output {
        Self((!self.0) & Self::ALL_BITS)
    }
}

/// OwO-owned DECSCUSR cursor shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
    HollowBlock,
    Hidden,
}

/// Complete cursor snapshot reported by a [`TerminalVt`] implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorState {
    pub row: u16,
    pub col: u16,
    pub shape: CursorShape,
    pub visible: bool,
    pub wide: bool,
}

/// OwO-owned SGR underline style (`CSI 4:0..=5 m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl UnderlineStyle {
    #[must_use]
    pub const fn is_underlined(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Visual SGR attributes for a terminal cell, preserving underline style and underline color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellAttrs {
    pub fg: Option<TerminalColor>,
    pub bg: Option<TerminalColor>,
    pub underline_color: Option<TerminalColor>,
    pub underline: UnderlineStyle,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub hidden: bool,
    pub inverse: bool,
    /// Last cell before VT automatic soft wrapping.
    pub soft_wrap: bool,
}

/// Borrowed zero-copy view of a single terminal cell yielded by [`TerminalVt::visit_visible_row`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellView<'a> {
    /// Authoritative 0-based column index assigned by the VT engine.
    pub col: u16,
    /// Authoritative cell display width (`0` = wide continuation spacer, `1` = single, `2` = wide).
    pub width: u8,
    /// Primary Unicode scalar value in this cell.
    pub ch: char,
    /// Combining / zero-width scalars attached to this cell.
    pub zerowidth: &'a [char],
    /// Visual attributes (colors, underline style/color, bold/dim/italic/etc.).
    pub attrs: CellAttrs,
    /// Validated OSC-8 hyperlink URI attached to this cell, if any.
    pub hyperlink_uri: Option<&'a str>,
}

/// OwO-owned OSC-8 hyperlink identity (`id` distinguishes adjacent spans sharing the same `uri`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperlinkTarget {
    pub id: String,
    pub uri: String,
}

/// Distinguishes live PTY bytes from historical attach/reattach scrollback replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedMode {
    /// Live PTY stream: emits query replies (`PtyWrite`), `Bell`, and `ClipboardStore`.
    Live,
    /// Historical scrollback replay: updates grid/title/CWD/modes while suppressing
    /// outbound query replies, BEL, and stale OSC-52 clipboard writes.
    Replay,
}

/// Side-effect events emitted by a [`TerminalVt`] implementation during byte ingestion or sync flush.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtEvent {
    TitleChanged(Option<String>),
    CwdChanged { path: String, host: String },
    Bell,
    ClipboardStore(String),
    PtyWrite(Vec<u8>),
    AgentActivity(AgentActivitySignal),
}

/// Column damage bounds for a single 0-based visible row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VtLineDamage {
    pub row: u16,
    pub left_col: u16,
    pub right_col: u16,
}

/// Viewport damage reported by [`TerminalVt::take_damage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtDamage {
    /// Entire visible viewport is dirty.
    Full,
    /// Only the listed visible rows/column ranges changed (empty = clean).
    Partial(Vec<VtLineDamage>),
}

/// Theme RGB snapshot used by a [`TerminalVt`] engine to answer OSC 10/11/12/4 color queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VtPaletteRgb {
    pub fg: ColorRgba,
    pub bg: ColorRgba,
    pub cursor: ColorRgba,
    pub ansi: [ColorRgba; 16],
}

impl VtPaletteRgb {
    #[must_use]
    pub fn from_theme(theme: &ResolvedTheme) -> Self {
        let t = &theme.tokens;
        let ansi = std::array::from_fn(|i| {
            resolve_terminal_color(TerminalColor::Indexed(i as u8), theme)
        });
        Self {
            fg: t.text,
            bg: t.term_bg,
            cursor: t.accent,
            ansi,
        }
    }
}

impl Default for VtPaletteRgb {
    fn default() -> Self {
        Self {
            fg: ColorRgba::rgb(0xe6, 0xed, 0xf3),
            bg: ColorRgba::rgb(0x0d, 0x11, 0x17),
            cursor: ColorRgba::rgb(0x58, 0xa6, 0xff),
            ansi: [
                ColorRgba::rgb(0x18, 0x1c, 0x24),
                ColorRgba::rgb(0xf8, 0x71, 0x71),
                ColorRgba::rgb(0x34, 0xd3, 0x99),
                ColorRgba::rgb(0xfb, 0xbf, 0x24),
                ColorRgba::rgb(0x58, 0xa6, 0xff),
                ColorRgba::rgb(0xc0, 0x84, 0xfc),
                ColorRgba::rgb(0x38, 0xbd, 0xf8),
                ColorRgba::rgb(0xe6, 0xed, 0xf3),
                ColorRgba::rgb(0x8b, 0x94, 0x9e),
                ColorRgba::rgb(0xff, 0x8a, 0x8a),
                ColorRgba::rgb(0x6e, 0xe7, 0xb7),
                ColorRgba::rgb(0xfd, 0xe0, 0x47),
                ColorRgba::rgb(0x7d, 0xa8, 0xf8),
                ColorRgba::rgb(0xd8, 0xb4, 0xfe),
                ColorRgba::rgb(0x67, 0xe8, 0xf9),
                ColorRgba::rgb(0xff, 0xff, 0xff),
            ],
        }
    }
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

/// Seam 1: Backend-agnostic zero-copy VT engine interface.
pub trait TerminalVt {
    fn cols(&self) -> u16;
    fn rows(&self) -> u16;
    /// Monotonic counter incremented once per committed grid/viewport mutation.
    fn generation(&self) -> u64;
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError>;
    fn feed_bytes(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>);
    fn modes(&self) -> TermModes;
    fn cursor(&self) -> CursorState;
    fn scroll_offset(&self) -> usize;
    fn scrollback_len(&self) -> usize;
    fn scrollback_bytes(&self) -> usize;
    fn scroll_region(&self) -> (u16, u16);
    fn scroll_lines(&mut self, delta: isize);
    fn scroll_to_bottom(&mut self);
    fn clear_scrollback(&mut self);
    fn is_synchronized_update_active(&self) -> bool;
    fn flush_expired_sync_update(&mut self, out_events: &mut Vec<VtEvent>) -> bool;
    fn force_flush_sync_update(&mut self, out_events: &mut Vec<VtEvent>);
    fn set_palette(&mut self, palette: VtPaletteRgb);
    fn palette(&self) -> VtPaletteRgb;
    fn title(&self) -> Option<&str>;
    fn cwd(&self) -> Option<&str>;
    fn cwd_host(&self) -> &str;
    fn osc_agent_signal(&self) -> Option<AgentActivitySignal>;
    fn bell_count(&self) -> u64;
    /// Drains and resets accumulated viewport damage since the previous call.
    fn take_damage(&mut self) -> VtDamage;
    /// Zero-copy visitation of every cell in 0-based visible row `vis_row`.
    fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>));
    /// Zero-copy visitation of every cell in absolute row `abs_row` (`0..total_row_count()`).
    fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool;
    fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize>;
    fn total_row_count(&self) -> usize;
    fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget>;
    /// Returns up to `max_lines` most recent primary scrollback lines (oldest to newest), computed on demand.
    fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String>;
    fn line_text(&self, row: u16) -> Option<String>;
    fn visible_lines(&self) -> Vec<String>;
}

pub use alacritty_adapter::AlacrittyVt;

/// Isolated `alacritty_terminal` adapter module — the sole location in `crates/owo-mux/src/`
/// permitted to import `alacritty_terminal`.
mod alacritty_adapter {
    use std::collections::VecDeque;
    use std::fmt;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use alacritty_terminal::event::{
        Event as AlacEvent, EventListener, WindowSize as AlacWindowSize,
    };
    use alacritty_terminal::grid::{Dimensions, Scroll};
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::cell::{Cell as AlacCell, Flags as AlacFlags};
    use alacritty_terminal::term::color::Colors as AlacColors;
    use alacritty_terminal::term::{
        Config as AlacConfig, Osc52, Term, TermDamage, TermMode as AlacTermMode, MIN_COLUMNS,
    };
    use alacritty_terminal::vte;
    use alacritty_terminal::vte::ansi::{
        cursor_icon::CursorIcon, Attr, CharsetIndex, ClearMode, Color as AlacColor,
        CursorShape as AlacCursorShape, CursorStyle, Handler, Hyperlink as VteHyperlink,
        KeyboardModes, KeyboardModesApplyBehavior, LineClearMode, Mode as AnsiMode,
        ModifyOtherKeys, NamedColor, PrivateMode, Processor, Rgb, ScpCharPath, ScpUpdateMode,
        StandardCharset, StdSyncHandler, TabulationClearMode,
    };
    use owo_ctl::agent_profile::{parse_osc_agent_payload, AgentActivitySignal};

    use super::{
        parse_osc7_cwd, resolve_xterm_256_color, validate_hyperlink_uri, CellAttrs, CellView,
        CursorShape, CursorState, FeedMode, HyperlinkTarget, TermModes, TerminalColor,
        TerminalError, TerminalVt, UnderlineStyle, VtDamage, VtEvent, VtLineDamage, VtPaletteRgb,
        DEFAULT_CELL_HEIGHT_PX, DEFAULT_CELL_WIDTH_PX, MAX_HYPERLINKS, MAX_OSC_PAYLOAD_LEN,
        MAX_VIEWER_SCROLLBACK_BYTES, MAX_VIEWER_SCROLLBACK_LINES,
    };
    use crate::render_target::ColorRgba;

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

    const fn rgba_to_rgb(c: ColorRgba) -> Rgb {
        Rgb {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }

    fn resolve_palette_query_rgb(
        palette: &VtPaletteRgb,
        index: usize,
        overrides: &AlacColors,
    ) -> Rgb {
        if index < alacritty_terminal::term::color::COUNT {
            if let Some(rgb) = overrides[index] {
                return rgb;
            }
        }
        match index {
            0..=15 => rgba_to_rgb(palette.ansi[index]),
            16..=255 => rgba_to_rgb(resolve_xterm_256_color(index as u8)),
            256 => rgba_to_rgb(palette.fg),
            257 => rgba_to_rgb(palette.bg),
            258 => rgba_to_rgb(palette.cursor),
            _ => rgba_to_rgb(palette.fg),
        }
    }

    fn alac_mode_to_owo(mode: AlacTermMode) -> TermModes {
        let mut out = TermModes::empty();
        if mode.contains(AlacTermMode::APP_CURSOR) {
            out |= TermModes::APP_CURSOR;
        }
        if mode.contains(AlacTermMode::APP_KEYPAD) {
            out |= TermModes::APP_KEYPAD;
        }
        if mode.contains(AlacTermMode::SHOW_CURSOR) {
            out |= TermModes::SHOW_CURSOR;
        }
        if mode.contains(AlacTermMode::ALT_SCREEN) {
            out |= TermModes::ALT_SCREEN;
        }
        if mode.contains(AlacTermMode::BRACKETED_PASTE) {
            out |= TermModes::BRACKETED_PASTE;
        }
        if mode.contains(AlacTermMode::FOCUS_IN_OUT) {
            out |= TermModes::FOCUS_IN_OUT;
        }
        if mode.contains(AlacTermMode::MOUSE_REPORT_CLICK) {
            out |= TermModes::MOUSE_REPORT_CLICK;
        }
        if mode.contains(AlacTermMode::MOUSE_DRAG) {
            out |= TermModes::MOUSE_DRAG;
        }
        if mode.contains(AlacTermMode::MOUSE_MOTION) {
            out |= TermModes::MOUSE_MOTION;
        }
        if mode.contains(AlacTermMode::SGR_MOUSE) {
            out |= TermModes::SGR_MOUSE;
        }
        if mode.contains(AlacTermMode::ALTERNATE_SCROLL) {
            out |= TermModes::ALTERNATE_SCROLL;
        }
        if mode.contains(AlacTermMode::LINE_WRAP) {
            out |= TermModes::LINE_WRAP;
        }
        if mode.contains(AlacTermMode::ORIGIN) {
            out |= TermModes::ORIGIN;
        }
        if mode.contains(AlacTermMode::INSERT) {
            out |= TermModes::INSERT;
        }
        if mode.contains(AlacTermMode::DISAMBIGUATE_ESC_CODES) {
            out |= TermModes::DISAMBIGUATE_ESC_CODES;
        }
        if mode.contains(AlacTermMode::REPORT_EVENT_TYPES) {
            out |= TermModes::REPORT_EVENT_TYPES;
        }
        if mode.contains(AlacTermMode::REPORT_ALTERNATE_KEYS) {
            out |= TermModes::REPORT_ALTERNATE_KEYS;
        }
        if mode.contains(AlacTermMode::REPORT_ALL_KEYS_AS_ESC) {
            out |= TermModes::REPORT_ALL_KEYS_AS_ESC;
        }
        if mode.contains(AlacTermMode::REPORT_ASSOCIATED_TEXT) {
            out |= TermModes::REPORT_ASSOCIATED_TEXT;
        }
        out
    }

    const fn alac_cursor_shape_to_owo(shape: AlacCursorShape) -> CursorShape {
        match shape {
            AlacCursorShape::Block => CursorShape::Block,
            AlacCursorShape::Underline => CursorShape::Underline,
            AlacCursorShape::Beam => CursorShape::Beam,
            AlacCursorShape::HollowBlock => CursorShape::HollowBlock,
            AlacCursorShape::Hidden => CursorShape::Hidden,
        }
    }

    fn alac_underline_style(flags: AlacFlags) -> UnderlineStyle {
        if flags.contains(AlacFlags::UNDERCURL) {
            UnderlineStyle::Curly
        } else if flags.contains(AlacFlags::DOUBLE_UNDERLINE) {
            UnderlineStyle::Double
        } else if flags.contains(AlacFlags::DOTTED_UNDERLINE) {
            UnderlineStyle::Dotted
        } else if flags.contains(AlacFlags::DASHED_UNDERLINE) {
            UnderlineStyle::Dashed
        } else if flags.contains(AlacFlags::UNDERLINE) {
            UnderlineStyle::Single
        } else {
            UnderlineStyle::None
        }
    }

    fn alac_color_to_terminal_color(
        color: AlacColor,
        is_bg: bool,
        overrides: &AlacColors,
        palette: &VtPaletteRgb,
    ) -> Option<TerminalColor> {
        match color {
            AlacColor::Spec(rgb) => Some(TerminalColor::Rgb(rgb.r, rgb.g, rgb.b)),
            AlacColor::Indexed(idx) => {
                if let Some(rgb) = overrides[usize::from(idx)] {
                    Some(TerminalColor::Rgb(rgb.r, rgb.g, rgb.b))
                } else {
                    Some(TerminalColor::Indexed(idx))
                }
            }
            AlacColor::Named(named) => {
                if let Some(rgb) = overrides[named] {
                    return Some(TerminalColor::Rgb(rgb.r, rgb.g, rgb.b));
                }
                match named {
                    NamedColor::Black | NamedColor::DimBlack => Some(TerminalColor::Indexed(0)),
                    NamedColor::Red | NamedColor::DimRed => Some(TerminalColor::Indexed(1)),
                    NamedColor::Green | NamedColor::DimGreen => Some(TerminalColor::Indexed(2)),
                    NamedColor::Yellow | NamedColor::DimYellow => Some(TerminalColor::Indexed(3)),
                    NamedColor::Blue | NamedColor::DimBlue => Some(TerminalColor::Indexed(4)),
                    NamedColor::Magenta | NamedColor::DimMagenta => Some(TerminalColor::Indexed(5)),
                    NamedColor::Cyan | NamedColor::DimCyan => Some(TerminalColor::Indexed(6)),
                    NamedColor::White | NamedColor::DimWhite => Some(TerminalColor::Indexed(7)),
                    NamedColor::BrightBlack => Some(TerminalColor::Indexed(8)),
                    NamedColor::BrightRed => Some(TerminalColor::Indexed(9)),
                    NamedColor::BrightGreen => Some(TerminalColor::Indexed(10)),
                    NamedColor::BrightYellow => Some(TerminalColor::Indexed(11)),
                    NamedColor::BrightBlue => Some(TerminalColor::Indexed(12)),
                    NamedColor::BrightMagenta => Some(TerminalColor::Indexed(13)),
                    NamedColor::BrightCyan => Some(TerminalColor::Indexed(14)),
                    NamedColor::BrightWhite => Some(TerminalColor::Indexed(15)),
                    NamedColor::Foreground
                    | NamedColor::BrightForeground
                    | NamedColor::DimForeground => {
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
                            Some(TerminalColor::Rgb(palette.bg.r, palette.bg.g, palette.bg.b))
                        }
                    }
                    NamedColor::Cursor => Some(TerminalColor::Rgb(
                        palette.cursor.r,
                        palette.cursor.g,
                        palette.cursor.b,
                    )),
                }
            }
        }
    }

    fn record_recent_hyperlink(recent: &mut VecDeque<String>, uri: &str) {
        if recent.iter().any(|existing| existing == uri) {
            return;
        }
        if recent.len() >= MAX_HYPERLINKS {
            let _ = recent.pop_front();
        }
        recent.push_back(uri.to_owned());
    }

    struct MuxTermHandler<'a> {
        term: &'a mut Term<MuxTermEventListener>,
        scroll_top: &'a mut u16,
        scroll_bottom: &'a mut u16,
        rows: u16,
        recent_hyperlinks: &'a mut VecDeque<String>,
    }

    impl Handler for MuxTermHandler<'_> {
        fn set_title(&mut self, title: Option<String>) {
            self.term.set_title(title);
        }
        fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
            self.term.set_cursor_style(style);
        }
        fn set_cursor_shape(&mut self, shape: AlacCursorShape) {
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
                if !self.term.mode().contains(AlacTermMode::ALT_SCREEN) {
                    self.term.swap_alt();
                }
                return;
            }
            self.term.set_private_mode(mode);
        }
        fn unset_private_mode(&mut self, mode: PrivateMode) {
            if matches!(mode, PrivateMode::Unknown(47 | 1047)) {
                if self.term.mode().contains(AlacTermMode::ALT_SCREEN) {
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
            let validated = hyperlink.and_then(|link| {
                let uri = validate_hyperlink_uri(&link.uri)?;
                record_recent_hyperlink(self.recent_hyperlinks, &uri);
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
        fn set_keyboard_mode(
            &mut self,
            mode: KeyboardModes,
            behavior: KeyboardModesApplyBehavior,
        ) {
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
        out_events: &'a mut Vec<VtEvent>,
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
                    let host: String = uri
                        .get(7..)
                        .and_then(|rest| rest.split('/').next())
                        .unwrap_or_default()
                        .into();
                    *self.cwd_host = host.clone();
                    *self.cwd = Some(path.clone());
                    self.out_events.push(VtEvent::CwdChanged { path, host });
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
                    self.out_events.push(VtEvent::AgentActivity(sig));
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

    /// Zero-shadow-cache [`TerminalVt`] implementation backed by `alacritty_terminal::Term`.
    pub struct AlacrittyVt {
        cols: u16,
        rows: u16,
        term: Term<MuxTermEventListener>,
        processor: Processor<StdSyncHandler>,
        osc_parser: vte::Parser,
        events: Arc<Mutex<Vec<AlacEvent>>>,
        palette: VtPaletteRgb,
        generation: u64,
        last_damage_generation: Option<u64>,
        primary_scrollback_len: usize,
        primary_scrollback_bytes: usize,
        scroll_top: u16,
        scroll_bottom: u16,
        recent_hyperlinks: VecDeque<String>,
        title: Option<String>,
        cwd: Option<String>,
        cwd_host: String,
        osc_agent_signal: Option<AgentActivitySignal>,
        bell_count: u64,
    }

    impl fmt::Debug for AlacrittyVt {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("AlacrittyVt")
                .field("cols", &self.cols)
                .field("rows", &self.rows)
                .field("generation", &self.generation)
                .field("cursor", &self.cursor())
                .field("modes", &self.modes())
                .field("scroll_offset", &self.scroll_offset())
                .field("scrollback_len", &self.scrollback_len())
                .field("title", &self.title)
                .field("cwd", &self.cwd)
                .finish()
        }
    }

    impl AlacrittyVt {
        #[must_use]
        pub fn default_80x24() -> Self {
            Self::build_inner(80, 24)
        }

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
            Self {
                cols,
                rows,
                term,
                processor: Processor::new(),
                osc_parser: vte::Parser::new(),
                events,
                palette: VtPaletteRgb::default(),
                generation: 0,
                last_damage_generation: None,
                primary_scrollback_len: 0,
                primary_scrollback_bytes: 0,
                scroll_top: 0,
                scroll_bottom: rows.saturating_sub(1),
                recent_hyperlinks: VecDeque::new(),
                title: None,
                cwd: None,
                cwd_host: String::new(),
                osc_agent_signal: None,
                bell_count: 0,
            }
        }

        #[inline]
        fn in_alt(&self) -> bool {
            self.term.mode().contains(AlacTermMode::ALT_SCREEN)
        }

        fn refresh_primary_scrollback_stats(&mut self) {
            if !self.in_alt() {
                let history = self.term.grid().history_size();
                let cols = usize::from(self.cols).max(MIN_COLUMNS);
                self.primary_scrollback_len = history;
                self.primary_scrollback_bytes = history
                    .saturating_mul(cols)
                    .saturating_mul(std::mem::size_of::<AlacCell>());
            }
        }

        fn bump_generation(&mut self) {
            self.generation = self.generation.saturating_add(1);
        }

        fn grid_line_for_abs(&self, abs_row: usize) -> Option<Line> {
            if self.in_alt() {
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

        fn cell_attrs(&self, cell: &AlacCell) -> CellAttrs {
            let flags = cell.flags;
            let overrides = self.term.colors();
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
            let underline = alac_underline_style(flags);
            let underline_color = cell.underline_color().and_then(|c| {
                alac_color_to_terminal_color(c, false, overrides, &self.palette)
            });
            CellAttrs {
                fg: alac_color_to_terminal_color(cell.fg, false, overrides, &self.palette),
                bg: alac_color_to_terminal_color(cell.bg, true, overrides, &self.palette),
                underline_color,
                underline,
                bold: flags.contains(AlacFlags::BOLD),
                dim: flags.contains(AlacFlags::DIM) || is_dim_named,
                italic: flags.contains(AlacFlags::ITALIC),
                strikethrough: flags.contains(AlacFlags::STRIKEOUT),
                hidden: flags.contains(AlacFlags::HIDDEN),
                inverse: flags.contains(AlacFlags::INVERSE),
                soft_wrap: flags.contains(AlacFlags::WRAPLINE),
            }
        }

        fn visit_grid_line(&self, line: Line, f: &mut dyn FnMut(CellView<'_>)) {
            let grid_row = &self.term.grid()[line];
            let cols = usize::from(self.cols);
            let row_len = cols.min(grid_row.len());
            for c in 0..row_len {
                let cell = &grid_row[Column(c)];
                let flags = cell.flags;
                let width = if flags
                    .intersects(AlacFlags::WIDE_CHAR_SPACER | AlacFlags::LEADING_WIDE_CHAR_SPACER)
                {
                    0
                } else if flags.contains(AlacFlags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
                let link = cell.hyperlink();
                let zw: &[char] = cell.zerowidth().unwrap_or(&[]);
                f(CellView {
                    col: c as u16,
                    width,
                    ch: cell.c,
                    zerowidth: zw,
                    attrs: self.cell_attrs(cell),
                    hyperlink_uri: link.as_ref().map(alacritty_terminal::term::cell::Hyperlink::uri),
                });
            }
            if row_len < cols {
                for c in row_len..cols {
                    f(CellView {
                        col: c as u16,
                        width: 1,
                        ch: ' ',
                        zerowidth: &[],
                        attrs: CellAttrs::default(),
                        hyperlink_uri: None,
                    });
                }
            }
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

        fn drain_term_events(&mut self, suppress_side_effects: bool, out_events: &mut Vec<VtEvent>) {
            let drained: Vec<AlacEvent> = match self.events.lock() {
                Ok(mut guard) => guard.drain(..).collect(),
                Err(_) => return,
            };
            for event in drained {
                match event {
                    AlacEvent::Title(title) => {
                        self.title = Some(title.clone());
                        out_events.push(VtEvent::TitleChanged(Some(title)));
                    }
                    AlacEvent::ResetTitle => {
                        self.title = None;
                        out_events.push(VtEvent::TitleChanged(None));
                    }
                    _ if suppress_side_effects => {}
                    AlacEvent::PtyWrite(text) => {
                        out_events.push(VtEvent::PtyWrite(text.into_bytes()));
                    }
                    AlacEvent::ColorRequest(index, formatter) => {
                        let rgb =
                            resolve_palette_query_rgb(&self.palette, index, self.term.colors());
                        let reply = formatter(rgb);
                        out_events.push(VtEvent::PtyWrite(reply.into_bytes()));
                    }
                    AlacEvent::TextAreaSizeRequest(formatter) => {
                        let ws = AlacWindowSize {
                            num_lines: self.rows,
                            num_cols: self.cols,
                            cell_width: DEFAULT_CELL_WIDTH_PX,
                            cell_height: DEFAULT_CELL_HEIGHT_PX,
                        };
                        let reply = formatter(ws);
                        out_events.push(VtEvent::PtyWrite(reply.into_bytes()));
                    }
                    AlacEvent::Bell => {
                        self.bell_count = self.bell_count.saturating_add(1);
                        out_events.push(VtEvent::Bell);
                    }
                    AlacEvent::ClipboardStore(_ty, text) => {
                        out_events.push(VtEvent::ClipboardStore(text));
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

        /// Resolves an active grid cell's OSC-8 hyperlink URI as a borrowed `&str` when present in
        /// the bounded recent hyperlink ring.
        #[must_use]
        pub fn active_cell_hyperlink(&self, row: u16, col: u16) -> Option<&str> {
            if row >= self.rows || col >= self.cols {
                return None;
            }
            let grid_row = &self.term.grid()[Line(i32::from(row))];
            let col_idx = usize::from(col);
            if col_idx >= grid_row.len() {
                return None;
            }
            let link = grid_row[Column(col_idx)].hyperlink()?;
            self.recent_hyperlinks
                .iter()
                .rev()
                .find(|u| u.as_str() == link.uri())
                .map(String::as_str)
        }

        /// Resolves a visible viewport cell's OSC-8 hyperlink URI as an owned `String` (works for
        /// arbitrary scrollback depth without relying on the bounded recent ring).
        #[must_use]
        pub fn viewport_cell_hyperlink_owned(&self, vis_row: usize, col: u16) -> Option<String> {
            if vis_row >= usize::from(self.rows) || col >= self.cols {
                return None;
            }
            let offset = self.scroll_offset();
            let line = Line(vis_row as i32 - offset as i32);
            let grid_row = &self.term.grid()[line];
            let col_idx = usize::from(col);
            if col_idx >= grid_row.len() {
                return None;
            }
            grid_row[Column(col_idx)]
                .hyperlink()
                .map(|h| h.uri().to_owned())
        }
    }

    impl TerminalVt for AlacrittyVt {
        fn cols(&self) -> u16 {
            self.cols
        }

        fn rows(&self) -> u16 {
            self.rows
        }

        fn generation(&self) -> u64 {
            self.generation
        }

        fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
            if cols == 0 || rows == 0 {
                return Err(TerminalError::InvalidDimensions { cols, rows });
            }
            self.cols = cols;
            self.rows = rows;
            self.scroll_top = 0;
            self.scroll_bottom = rows.saturating_sub(1);
            let dims = TermDimensions::new(cols, rows);
            self.term.resize(dims);
            if !self.in_alt() {
                self.term
                    .grid_mut()
                    .update_history(max_history_lines_for_cols(cols));
            }
            self.refresh_primary_scrollback_stats();
            self.bump_generation();
            Ok(())
        }

        fn feed_bytes(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>) {
            let replay = matches!(mode, FeedMode::Replay);
            if !replay {
                let _ = self.flush_expired_sync_update(out_events);
            }
            if data.is_empty() {
                return;
            }

            {
                let mut osc_observer = PassiveOscObserver {
                    cwd: &mut self.cwd,
                    cwd_host: &mut self.cwd_host,
                    osc_agent_signal: &mut self.osc_agent_signal,
                    out_events,
                };
                self.osc_parser.advance(&mut osc_observer, data);
            }

            {
                let mut handler = MuxTermHandler {
                    term: &mut self.term,
                    scroll_top: &mut self.scroll_top,
                    scroll_bottom: &mut self.scroll_bottom,
                    rows: self.rows,
                    recent_hyperlinks: &mut self.recent_hyperlinks,
                };
                self.processor.advance(&mut handler, data);
                if replay && self.processor.sync_timeout().sync_timeout().is_some() {
                    self.processor.stop_sync(&mut handler);
                }
            }
            self.drain_term_events(replay, out_events);

            if !self.is_synchronized_update_active() {
                self.refresh_primary_scrollback_stats();
                self.bump_generation();
            }
        }

        fn modes(&self) -> TermModes {
            alac_mode_to_owo(*self.term.mode())
        }

        fn cursor(&self) -> CursorState {
            let grid = self.term.grid();
            let pt = grid.cursor.point;
            let row = (pt.line.0.max(0) as u16).min(self.rows.saturating_sub(1));
            let col = (pt.column.0 as u16).min(self.cols.saturating_sub(1));
            let shape = alac_cursor_shape_to_owo(self.term.cursor_style().shape);
            let visible = self.term.mode().contains(AlacTermMode::SHOW_CURSOR)
                && shape != CursorShape::Hidden;
            let grid_row = &grid[Line(i32::from(row))];
            let col_idx = usize::from(col);
            let wide = col_idx + 1 < grid_row.len()
                && grid_row[Column(col_idx + 1)]
                    .flags
                    .intersects(AlacFlags::WIDE_CHAR_SPACER | AlacFlags::LEADING_WIDE_CHAR_SPACER);
            CursorState {
                row,
                col,
                shape,
                visible,
                wide,
            }
        }

        fn scroll_offset(&self) -> usize {
            if self.in_alt() {
                0
            } else {
                self.term.grid().display_offset()
            }
        }

        fn scrollback_len(&self) -> usize {
            if self.in_alt() {
                self.primary_scrollback_len
            } else {
                self.term.grid().history_size()
            }
        }

        fn scrollback_bytes(&self) -> usize {
            self.primary_scrollback_bytes
        }

        fn scroll_region(&self) -> (u16, u16) {
            (self.scroll_top, self.scroll_bottom)
        }

        fn scroll_lines(&mut self, delta: isize) {
            if self.in_alt() {
                return;
            }
            let prev = self.term.grid().display_offset();
            let clamped = delta.clamp(isize::from(i16::MIN), isize::from(i16::MAX)) as i32;
            self.term.scroll_display(Scroll::Delta(clamped));
            if self.term.grid().display_offset() != prev {
                self.bump_generation();
            }
        }

        fn scroll_to_bottom(&mut self) {
            if self.term.grid().display_offset() != 0 {
                self.term.scroll_display(Scroll::Bottom);
                self.bump_generation();
            }
        }

        fn clear_scrollback(&mut self) {
            if self.in_alt() {
                return;
            }
            let mut discarded = Vec::new();
            self.force_flush_sync_update(&mut discarded);
            self.term.clear_screen(ClearMode::All);
            self.term.clear_screen(ClearMode::Saved);
            self.term.set_scrolling_region(1, None);
            self.scroll_top = 0;
            self.scroll_bottom = self.rows.saturating_sub(1);
            self.term.goto(0, 0);
            self.term.scroll_display(Scroll::Bottom);
            self.refresh_primary_scrollback_stats();
            self.bump_generation();
        }

        fn is_synchronized_update_active(&self) -> bool {
            self.processor.sync_timeout().sync_timeout().is_some()
        }

        fn flush_expired_sync_update(&mut self, out_events: &mut Vec<VtEvent>) -> bool {
            if self
                .processor
                .sync_timeout()
                .sync_timeout()
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.force_flush_sync_update(out_events);
                return true;
            }
            false
        }

        fn force_flush_sync_update(&mut self, out_events: &mut Vec<VtEvent>) {
            if self.processor.sync_timeout().sync_timeout().is_some() {
                let mut handler = MuxTermHandler {
                    term: &mut self.term,
                    scroll_top: &mut self.scroll_top,
                    scroll_bottom: &mut self.scroll_bottom,
                    rows: self.rows,
                    recent_hyperlinks: &mut self.recent_hyperlinks,
                };
                self.processor.stop_sync(&mut handler);
                self.drain_term_events(false, out_events);
                self.refresh_primary_scrollback_stats();
                self.bump_generation();
            }
        }

        fn set_palette(&mut self, palette: VtPaletteRgb) {
            self.palette = palette;
        }

        fn palette(&self) -> VtPaletteRgb {
            self.palette
        }

        fn title(&self) -> Option<&str> {
            self.title.as_deref()
        }

        fn cwd(&self) -> Option<&str> {
            self.cwd.as_deref()
        }

        fn cwd_host(&self) -> &str {
            &self.cwd_host
        }

        fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
            self.osc_agent_signal
        }

        fn bell_count(&self) -> u64 {
            self.bell_count
        }

        fn take_damage(&mut self) -> VtDamage {
            if self.last_damage_generation == Some(self.generation) {
                return VtDamage::Partial(Vec::new());
            }
            let damage = match self.term.damage() {
                TermDamage::Full => VtDamage::Full,
                TermDamage::Partial(iter) => {
                    let lines = iter
                        .map(|bounds| VtLineDamage {
                            row: bounds.line.min(usize::from(u16::MAX)) as u16,
                            left_col: bounds.left.min(usize::from(u16::MAX)) as u16,
                            right_col: bounds.right.min(usize::from(u16::MAX)) as u16,
                        })
                        .collect();
                    VtDamage::Partial(lines)
                }
            };
            self.term.reset_damage();
            self.last_damage_generation = Some(self.generation);
            damage
        }

        fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
            if vis_row >= usize::from(self.rows) {
                return;
            }
            let offset = self.scroll_offset();
            let line = Line(vis_row as i32 - offset as i32);
            self.visit_grid_line(line, f);
        }

        fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool {
            let Some(line) = self.grid_line_for_abs(abs_row) else {
                return false;
            };
            self.visit_grid_line(line, f);
            true
        }

        fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize> {
            if vis_row >= usize::from(self.rows) {
                return None;
            }
            if self.in_alt() {
                Some(vis_row)
            } else {
                let total_sb = self.term.grid().history_size();
                let offset = self.term.grid().display_offset().min(total_sb);
                Some((total_sb - offset) + vis_row)
            }
        }

        fn total_row_count(&self) -> usize {
            if self.in_alt() {
                usize::from(self.rows)
            } else {
                self.term
                    .grid()
                    .history_size()
                    .saturating_add(usize::from(self.rows))
            }
        }

        fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget> {
            let line = self.grid_line_for_abs(abs_row)?;
            let grid_row = &self.term.grid()[line];
            if col >= usize::from(self.cols).min(grid_row.len()) {
                return None;
            }
            let link = grid_row[Column(col)].hyperlink()?;
            Some(HyperlinkTarget {
                id: link.id().to_owned(),
                uri: link.uri().to_owned(),
            })
        }

        fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String> {
            if self.in_alt() || max_lines == 0 {
                return Vec::new();
            }
            let history = self.term.grid().history_size();
            let count = history.min(max_lines);
            let mut out = Vec::with_capacity(count);
            for back in (1..=count).rev() {
                let line = Line(-(back as i32));
                out.push(
                    self.format_grid_line_range(line, usize::from(self.cols))
                        .trim_end()
                        .to_owned(),
                );
            }
            out
        }

        fn line_text(&self, row: u16) -> Option<String> {
            if row >= self.rows {
                return None;
            }
            Some(
                self.format_grid_line_range(Line(i32::from(row)), usize::from(self.cols))
                    .trim_end()
                    .to_owned(),
            )
        }

        fn visible_lines(&self) -> Vec<String> {
            let cur = self.cursor();
            let cols = usize::from(self.cols);
            (0..usize::from(self.rows))
                .map(|row_idx| {
                    let line = Line(row_idx as i32);
                    if row_idx == usize::from(cur.row) {
                        let grid_row = &self.term.grid()[line];
                        let row_len = cols.min(grid_row.len());
                        let last_non_space_col = (0..row_len)
                            .rev()
                            .find(|&c| {
                                let cell = &grid_row[Column(c)];
                                !cell.flags.intersects(
                                    AlacFlags::WIDE_CHAR_SPACER
                                        | AlacFlags::LEADING_WIDE_CHAR_SPACER,
                                ) && (cell.c != ' '
                                    || cell.zerowidth().is_some_and(|z| !z.is_empty()))
                            })
                            .map_or(0, |c| c + 1);
                        let min_col = usize::from(cur.col).min(row_len);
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
    }
}
