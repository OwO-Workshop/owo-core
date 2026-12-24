//! Seam 1: Backend-agnostic VT100/xterm/Kitty terminal engine trait (`TerminalVt`),
//! OwO-owned terminal mode/cursor/cell/damage types, and the isolated `GhosttyVt` adapter
//! backed by static `libghostty-vt` v1.1.0 (`crates/owo-ghostty-vt`).
//!
//! All `owo_ghostty_vt` terminal engine plumbing in `owo-mux` is confined to `ghostty_adapter`
//! inside this file (plus input encoders in `terminal_input.rs`).

use std::error::Error;
use std::fmt;
use std::io;
use std::ops::{BitOr, BitOrAssign};
use std::sync::Arc;

use owo_ctl::agent_profile::AgentActivitySignal;
pub use owo_ghostty_vt::{
    ProgramStatus, ProgramStatusKind, ProgramStatusState, ProgressReport, ProgressState,
    SemanticPromptEvent, SemanticPromptKind, SessionResume,
};

use crate::palette::ResolvedTheme;
use crate::render_target::ColorRgba;

/// Parses an OSC-7 `file://host/path` URI (or bare absolute path) into its decoded local path.
#[must_use]
pub fn parse_osc7_cwd(raw: &str) -> Option<String> {
    owo_ghostty_vt::parse_osc7_cwd(raw).map(|(path, _)| path)
}

/// Maximum retained scrollback bytes per terminal session (`CHARTER.md` §10 item 6: `4 MiB`).
pub const MAX_VIEWER_SCROLLBACK_BYTES: usize = owo_ghostty_vt::DEFAULT_SCROLLBACK_MAX_BYTES;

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
    let rgb = owo_ghostty_vt::resolve_xterm_256_color(idx);
    ColorRgba::rgb(rgb.r, rgb.g, rgb.b)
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
    pub const SYNCHRONIZED_OUTPUT: Self = Self(1 << 19);
    pub const GRAPHEME_CLUSTER: Self = Self(1 << 20);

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

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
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
    pub blinking: bool,
}

/// OwO-owned SGR underline style (`CSI 4:0..=5 m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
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

/// Borrowed zero-copy view of a single terminal cell yielded by [`TerminalVt::visit_visible_row`]
/// and [`TerminalVt::visit_visible_rows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellView<'a> {
    /// Authoritative 0-based column index assigned by the VT engine.
    pub col: u16,
    /// Authoritative cell display width (`0` = wide continuation spacer, `1` = single, `2` = wide).
    pub width: u8,
    /// Primary Unicode scalar value in this cell.
    pub ch: char,
    /// Combining / zero-width scalars attached to this cell (ZWJ sequences, flags, marks).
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
    ProgramStatus(ProgramStatus),
    ProgressReport(ProgressReport),
    SessionResume(SessionResume),
    SemanticPrompt(SemanticPromptEvent),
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

/// Semantic prompt state of a terminal row (`OSC 133`), read directly from the VT grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RowSemanticPrompt {
    #[default]
    None,
    Prompt,
    PromptContinuation,
}

/// Direction for semantic `OSC 133` prompt navigation (`mux.prompt_jump`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptJumpDirection {
    Prev,
    Next,
}

impl PromptJumpDirection {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prev => "prev",
            Self::Next => "next",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "prev" => Some(Self::Prev),
            "next" => Some(Self::Next),
            _ => None,
        }
    }
}

/// Outcome of a semantic `OSC 133` prompt jump (`mux.prompt_jump`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptJumpResult {
    pub jumped: bool,
    pub scroll_offset: usize,
    pub prompt_row: Option<usize>,
}

/// Reflow-safe `OSC 133` command-output span and extracted plain text (`mux.select_output`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutputSpan {
    pub start: (usize, u16),
    pub end: (usize, u16),
    pub text: String,
}

/// Draw layer for a Kitty Graphics image placement relative to terminal cell backgrounds and text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TerminalImageLayer {
    BelowBackground,
    BelowText,
    AboveText,
}

/// Resolved Kitty Graphics image placement ready for `RenderScene` sprite compositing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalImagePlacement {
    pub image_id: u32,
    pub image_generation: u64,
    pub placement_id: u32,
    pub layer: TerminalImageLayer,
    pub z_index: i32,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub cell_offset_x: u32,
    pub cell_offset_y: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    /// Shared tightly packed RGBA8 pixel buffer (`image_width * image_height * 4` bytes).
    pub rgba_pixels: Arc<Vec<u8>>,
    /// Cell pixel dimensions (`cell_width_px`, `cell_height_px`) used by the VT engine for sizing.
    pub cell_width_px: u32,
    pub cell_height_px: u32,
}

/// Fail-closed OSC-8 hyperlink URI validator.
///
/// Permits only `http://`, `https://`, and `file://` URIs with safe RFC 3986 characters
/// (zero control characters, whitespace, quotes, backticks, or shell metacharacters).
#[must_use]
pub fn validate_hyperlink_uri(uri: &str) -> Option<String> {
    owo_ghostty_vt::validate_hyperlink_uri(uri).map(str::to_owned)
}

/// Seam 1: Backend-agnostic VT100/xterm/Kitty terminal engine trait.
///
/// Implementations own the terminal grid, scrollback, parser, damage tracker, and OSC metadata
/// directly with zero persistent shadow cell matrix.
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
    fn last_program_status(&self) -> Option<&ProgramStatus> {
        None
    }
    fn last_progress(&self) -> Option<ProgressReport> {
        None
    }
    fn last_session_resume(&self) -> Option<&SessionResume> {
        None
    }
    fn bell_count(&self) -> u64;
    /// Drains and resets accumulated viewport damage since the previous call.
    fn take_damage(&mut self) -> VtDamage;
    /// Zero-copy visitation of every cell in 0-based visible row `vis_row`.
    fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>));
    /// Single-pass zero-copy visitation of every cell across all 0-based visible rows
    /// (`0..self.rows()`), invoking `f(vis_row, cell)` in row-major order.
    fn visit_visible_rows(&self, f: &mut dyn FnMut(usize, CellView<'_>)) {
        let row_count = usize::from(self.rows());
        for vis_row in 0..row_count {
            self.visit_visible_row(vis_row, &mut |cell| f(vis_row, cell));
        }
    }
    /// Zero-copy visitation of every cell in absolute row `abs_row` (`0..total_row_count()`).
    fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool;
    fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize>;
    fn total_row_count(&self) -> usize;
    fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget>;
    /// Returns up to `max_lines` most recent primary scrollback lines (oldest to newest), computed on demand.
    fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String>;
    fn line_text(&self, row: u16) -> Option<String>;
    fn visible_lines(&self) -> Vec<String>;

    /// Native engine word-selection span (`(start_col, end_col)` inclusive) at `(abs_row, col)`.
    fn word_span_at(&self, _abs_row: usize, _col: u16) -> Option<(u16, u16)> {
        None
    }

    /// Native engine logical line span (`((first_row, start_col), (last_row, end_col))` inclusive).
    fn logical_line_span_at(&self, _abs_row: usize) -> Option<((usize, u16), (usize, u16))> {
        None
    }

    /// Native engine plain-text extraction for linear or rectangular selections.
    fn extract_selection_text(
        &self,
        _start: (usize, u16),
        _end: (usize, u16),
        _rectangle: bool,
    ) -> Option<String> {
        None
    }

    /// Native engine scrollback + viewport search returning `(abs_row, start_col, end_col)` matches
    /// ordered oldest-to-newest (capped at `max_matches`).
    fn search_matches(&mut self, _query: &str, _max_matches: usize) -> Option<Vec<(usize, u16, u16)>> {
        None
    }

    /// Reflow-safe `OSC 133` semantic prompt state for absolute row `abs_row`.
    fn row_semantic_prompt_at_abs(&self, _abs_row: usize) -> RowSemanticPrompt {
        RowSemanticPrompt::None
    }

    /// Scrolls the viewport across `OSC 133` semantic prompts (`< 0` previous, `> 0` next).
    fn scroll_prompts(&mut self, _delta: isize) {}

    /// Derives the reflow-safe `OSC 133` command output span containing `abs_row`.
    /// Returns `None` on prompt rows, alt-screen, or terminals without `OSC 133` marks.
    fn command_output_span_at(&self, _abs_row: usize) -> Option<CommandOutputSpan> {
        None
    }

    /// Derives the latest reflow-safe `OSC 133` command output span at or above `max_row` in a
    /// single linear pass (avoiding O(N^2) prompt re-scans on deep non-OSC-133 scrollback).
    fn latest_command_output_span(&self, _max_row: usize) -> Option<CommandOutputSpan> {
        None
    }

    /// Current viewport Kitty Graphics placements sorted in draw order `(layer, z_index)`.
    fn image_placements(&self) -> &[TerminalImagePlacement] {
        &[]
    }

    /// Updates VT cell pixel dimensions for Kitty Graphics sizing and `CSI 14/16 t` reports.
    fn set_cell_pixel_size(&mut self, _cell_width_px: u32, _cell_height_px: u32) {}

    /// Advances active Kitty Graphics animations to `now_ms`, returning next frame timestamp in ms.
    fn tick_kitty_animations(&mut self, _now_ms: u64) -> Option<u64> {
        None
    }

    /// Executes `f` against a single coherent VT state (holding any shared mutex once across a
    /// cached render snapshot so concurrent PTY shards cannot tear frames).
    fn with_coherent_mut<R>(&mut self, f: &mut dyn FnMut(&mut dyn TerminalVt) -> R) -> R
    where
        Self: Sized,
    {
        f(self)
    }
}

pub use ghostty_adapter::GhosttyVt;

/// Isolated `libghostty-vt` adapter module implementing Seam 1 [`TerminalVt`] over
/// [`owo_ghostty_vt::GhosttyTerminal`], `selection.h`, and `search.h`.
mod ghostty_adapter {
    use std::alloc::{handle_alloc_error, Layout};
    use std::collections::HashMap;
    use std::fmt;
    use std::io;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use owo_ctl::agent_profile::AgentActivitySignal;
    use owo_ghostty_vt::{
        register_png_decoder, CellAttrs as GhosttyCellAttrs, CellView as GhosttyCellView,
        CursorShape as GhosttyCursorShape, DecodedPng as GhosttyDecodedPng,
        FeedMode as GhosttyFeedMode, GhosttyRenderState, GhosttyTerminal, GridPoint,
        GridPointSpace, ImageLayer as GhosttyImageLayer, Rgb,
        RowSemanticPrompt as GhosttyRowSemanticPrompt, TermModes as GhosttyTermModes,
        TerminalSearch, UnderlineStyle as GhosttyUnderlineStyle, VtColor,
        VtDamage as GhosttyVtDamage, VtError, VtEvent as GhosttyVtEvent, VtPalette,
        DEFAULT_CELL_HEIGHT_PX, DEFAULT_CELL_WIDTH_PX, DEFAULT_SYNC_UPDATE_TIMEOUT_MS,
    };

    use super::{
        CellAttrs, CellView, CommandOutputSpan, CursorShape, CursorState, FeedMode,
        HyperlinkTarget, ProgramStatus, ProgressReport, RowSemanticPrompt, SessionResume,
        TermModes, TerminalColor, TerminalError,
        TerminalImageLayer, TerminalImagePlacement, TerminalVt, UnderlineStyle, VtDamage, VtEvent,
        VtLineDamage, VtPaletteRgb, MAX_VIEWER_SCROLLBACK_BYTES,
    };
    use crate::render_target::ColorRgba;

    /// Maximum bytes buffered inside a single DEC 2026 synchronized update frame (`4 MiB`).
    const MAX_SYNC_FRAME_BYTES: usize = 4 * 1024 * 1024;
    const SYNC_TIMEOUT: Duration = Duration::from_millis(DEFAULT_SYNC_UPDATE_TIMEOUT_MS);
    /// Maximum decoded RGBA8 bytes for a single inline Kitty PNG (`16 MiB`, well within `64 MiB` budget).
    const MAX_KITTY_PNG_DECODED_BYTES: usize = 16 * 1024 * 1024;
    /// Per-terminal Kitty Graphics decoded image storage ceiling (`40 MiB`, matching GPU dedicated budget).
    const MAX_KITTY_STORAGE_BYTES: u64 = 40 * 1024 * 1024;

    // shortcut: delegates to `owo_packs::decode_png_rgba_bounded` (8-bit RGB/RGBA non-interlaced), upgrade to support color types 0/3/4 or interlaced PNGs if icat workloads require them.
    fn decode_kitty_png(bytes: &[u8]) -> Option<GhosttyDecodedPng> {
        let decoded =
            owo_packs::decode_png_rgba_bounded(bytes, MAX_KITTY_PNG_DECODED_BYTES).ok()?;
        Some(GhosttyDecodedPng {
            width: decoded.width,
            height: decoded.height,
            rgba: decoded.rgba,
        })
    }

    const fn map_image_layer(layer: GhosttyImageLayer) -> TerminalImageLayer {
        match layer {
            GhosttyImageLayer::BelowBackground => TerminalImageLayer::BelowBackground,
            GhosttyImageLayer::BelowText => TerminalImageLayer::BelowText,
            GhosttyImageLayer::AboveText => TerminalImageLayer::AboveText,
        }
    }

    fn map_damage(damage: GhosttyVtDamage) -> VtDamage {
        match damage {
            GhosttyVtDamage::Full => VtDamage::Full,
            GhosttyVtDamage::Partial(lines) => VtDamage::Partial(
                lines
                    .into_iter()
                    .map(|l| VtLineDamage {
                        row: l.row,
                        left_col: l.left_col,
                        right_col: l.right_col,
                    })
                    .collect(),
            ),
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SyncScanState {
        Ground,
        Esc,
        Csi,
        OscString,
        OscEsc,
        OtherString,
        OtherEsc,
    }

    // shortcut: mirrors CSI ?2026h/l in Rust with a 32-byte CSI param buffer to freeze pre-BSU grid reads (`line_text()`), upgrade once `OwOMetalSurface` snapshots via `GhosttyRenderState`.
    #[derive(Debug)]
    struct SyncFrameGate {
        state: SyncScanState,
        csi_buf: [u8; 32],
        csi_len: usize,
        csi_overflow: bool,
        pending_csi: Vec<u8>,
        active: bool,
        started_at: Option<Instant>,
        buf: Vec<u8>,
    }

    impl SyncFrameGate {
        fn new() -> Self {
            Self {
                state: SyncScanState::Ground,
                csi_buf: [0; 32],
                csi_len: 0,
                csi_overflow: false,
                pending_csi: Vec::new(),
                active: false,
                started_at: None,
                buf: Vec::new(),
            }
        }

        fn is_active(&self) -> bool {
            self.active
        }

        fn is_expired(&self) -> bool {
            self.active
                && self
                    .started_at
                    .is_some_and(|t| t.elapsed() >= SYNC_TIMEOUT)
        }

        fn reset(&mut self) {
            self.state = SyncScanState::Ground;
            self.csi_len = 0;
            self.csi_overflow = false;
            self.pending_csi.clear();
            self.active = false;
            self.started_at = None;
            self.buf.clear();
        }

        fn take_buffered(&mut self) -> Vec<u8> {
            self.active = false;
            self.started_at = None;
            std::mem::take(&mut self.buf)
        }

        fn csi_contains_2026(&self) -> bool {
            if self.csi_overflow {
                return false;
            }
            let body = &self.csi_buf[..self.csi_len];
            let Some(params) = body.strip_prefix(b"?") else {
                return false;
            };
            if !params.iter().all(|&c| c.is_ascii_digit() || c == b';') {
                return false;
            }
            params.split(|&c| c == b';').any(|p| {
                let first_non_zero = p.iter().position(|&b| b != b'0').unwrap_or(p.len());
                &p[first_non_zero..] == b"2026"
            })
        }

        /// Advances VT scanner by one byte and returns `Some(true)` on BSU (`?2026h`),
        /// `Some(false)` on ESU (`?2026l`), or `None` otherwise.
        ///
        /// Matches `libghostty-vt`: `0x80..=0x9F` at `Ground` are decoded as UTF-8 bytes, never
        /// as 8-bit C1 controls.
        fn step_byte(&mut self, b: u8) -> Option<bool> {
            match self.state {
                SyncScanState::Ground => {
                    if b == 0x1b {
                        self.state = SyncScanState::Esc;
                    }
                }
                SyncScanState::Esc => match b {
                    b'[' => {
                        self.csi_len = 0;
                        self.csi_overflow = false;
                        self.state = SyncScanState::Csi;
                    }
                    b']' => self.state = SyncScanState::OscString,
                    b'P' | b'_' | b'X' | b'^' => self.state = SyncScanState::OtherString,
                    0x1b => {}
                    _ => self.state = SyncScanState::Ground,
                },
                SyncScanState::OscString => match b {
                    0x07 | 0x18 | 0x1a => self.state = SyncScanState::Ground,
                    0x1b => self.state = SyncScanState::OscEsc,
                    _ => {}
                },
                SyncScanState::OscEsc => match b {
                    b'\\' | 0x18 | 0x1a => self.state = SyncScanState::Ground,
                    0x1b => {}
                    _ => self.state = SyncScanState::OscString,
                },
                SyncScanState::OtherString => match b {
                    0x18 | 0x1a => self.state = SyncScanState::Ground,
                    0x1b => self.state = SyncScanState::OtherEsc,
                    _ => {}
                },
                SyncScanState::OtherEsc => match b {
                    b'\\' | 0x18 | 0x1a => self.state = SyncScanState::Ground,
                    0x1b => {}
                    _ => self.state = SyncScanState::OtherString,
                },
                SyncScanState::Csi => match b {
                    0x18 | 0x1a => self.state = SyncScanState::Ground,
                    0x1b => self.state = SyncScanState::Esc,
                    0x40..=0x7e => {
                        let signal = match b {
                            b'h' if self.csi_contains_2026() => Some(true),
                            b'l' if self.csi_contains_2026() => Some(false),
                            _ => None,
                        };
                        self.state = SyncScanState::Ground;
                        return signal;
                    }
                    _ => {
                        if self.csi_len < self.csi_buf.len() {
                            self.csi_buf[self.csi_len] = b;
                            self.csi_len += 1;
                        } else {
                            self.csi_overflow = true;
                        }
                    }
                },
            }
            None
        }
    }

    fn map_vt_error(err: VtError) -> TerminalError {
        match err {
            VtError::InvalidDimensions { cols, rows } => {
                TerminalError::InvalidDimensions { cols, rows }
            }
            other => TerminalError::Io(io::Error::other(other.to_string())),
        }
    }

    const fn map_color_from_ghostty(c: VtColor) -> TerminalColor {
        match c {
            VtColor::Indexed(idx) => TerminalColor::Indexed(idx),
            VtColor::Rgb(rgb) => TerminalColor::Rgb(rgb.r, rgb.g, rgb.b),
        }
    }

    const fn map_underline_from_ghostty(u: GhosttyUnderlineStyle) -> UnderlineStyle {
        match u {
            GhosttyUnderlineStyle::None => UnderlineStyle::None,
            GhosttyUnderlineStyle::Single => UnderlineStyle::Single,
            GhosttyUnderlineStyle::Double => UnderlineStyle::Double,
            GhosttyUnderlineStyle::Curly => UnderlineStyle::Curly,
            GhosttyUnderlineStyle::Dotted => UnderlineStyle::Dotted,
            GhosttyUnderlineStyle::Dashed => UnderlineStyle::Dashed,
        }
    }

    const fn map_attrs_from_ghostty(a: GhosttyCellAttrs) -> CellAttrs {
        CellAttrs {
            fg: match a.fg {
                Some(c) => Some(map_color_from_ghostty(c)),
                None => None,
            },
            bg: match a.bg {
                Some(c) => Some(map_color_from_ghostty(c)),
                None => None,
            },
            underline_color: match a.underline_color {
                Some(c) => Some(map_color_from_ghostty(c)),
                None => None,
            },
            underline: map_underline_from_ghostty(a.underline),
            bold: a.bold,
            dim: a.dim,
            italic: a.italic,
            strikethrough: a.strikethrough,
            hidden: a.hidden,
            inverse: a.inverse,
            soft_wrap: a.soft_wrap,
        }
    }

    const fn map_cell_view(cell: GhosttyCellView<'_>) -> CellView<'_> {
        CellView {
            col: cell.col,
            width: cell.width,
            ch: cell.ch,
            zerowidth: cell.zerowidth,
            attrs: map_attrs_from_ghostty(cell.attrs),
            hyperlink_uri: cell.hyperlink_uri,
        }
    }

    const fn map_cursor_shape_from_ghostty(s: GhosttyCursorShape) -> CursorShape {
        match s {
            GhosttyCursorShape::Block => CursorShape::Block,
            GhosttyCursorShape::Underline => CursorShape::Underline,
            GhosttyCursorShape::Beam => CursorShape::Beam,
            GhosttyCursorShape::HollowBlock => CursorShape::HollowBlock,
            GhosttyCursorShape::Hidden => CursorShape::Hidden,
        }
    }

    fn map_modes_from_ghostty(m: GhosttyTermModes) -> TermModes {
        let mut out = TermModes::empty();
        let pairs = [
            (GhosttyTermModes::APP_CURSOR, TermModes::APP_CURSOR),
            (GhosttyTermModes::APP_KEYPAD, TermModes::APP_KEYPAD),
            (GhosttyTermModes::SHOW_CURSOR, TermModes::SHOW_CURSOR),
            (GhosttyTermModes::ALT_SCREEN, TermModes::ALT_SCREEN),
            (GhosttyTermModes::BRACKETED_PASTE, TermModes::BRACKETED_PASTE),
            (GhosttyTermModes::FOCUS_IN_OUT, TermModes::FOCUS_IN_OUT),
            (
                GhosttyTermModes::MOUSE_REPORT_CLICK,
                TermModes::MOUSE_REPORT_CLICK,
            ),
            (GhosttyTermModes::MOUSE_DRAG, TermModes::MOUSE_DRAG),
            (GhosttyTermModes::MOUSE_MOTION, TermModes::MOUSE_MOTION),
            (GhosttyTermModes::SGR_MOUSE, TermModes::SGR_MOUSE),
            (
                GhosttyTermModes::ALTERNATE_SCROLL,
                TermModes::ALTERNATE_SCROLL,
            ),
            (GhosttyTermModes::LINE_WRAP, TermModes::LINE_WRAP),
            (GhosttyTermModes::ORIGIN, TermModes::ORIGIN),
            (GhosttyTermModes::INSERT, TermModes::INSERT),
            (
                GhosttyTermModes::DISAMBIGUATE_ESC_CODES,
                TermModes::DISAMBIGUATE_ESC_CODES,
            ),
            (
                GhosttyTermModes::REPORT_EVENT_TYPES,
                TermModes::REPORT_EVENT_TYPES,
            ),
            (
                GhosttyTermModes::REPORT_ALTERNATE_KEYS,
                TermModes::REPORT_ALTERNATE_KEYS,
            ),
            (
                GhosttyTermModes::REPORT_ALL_KEYS_AS_ESC,
                TermModes::REPORT_ALL_KEYS_AS_ESC,
            ),
            (
                GhosttyTermModes::REPORT_ASSOCIATED_TEXT,
                TermModes::REPORT_ASSOCIATED_TEXT,
            ),
            (
                GhosttyTermModes::SYNCHRONIZED_OUTPUT,
                TermModes::SYNCHRONIZED_OUTPUT,
            ),
            (
                GhosttyTermModes::GRAPHEME_CLUSTER,
                TermModes::GRAPHEME_CLUSTER,
            ),
        ];
        for (src, dst) in pairs {
            if m.contains(src) {
                out |= dst;
            }
        }
        out
    }

    fn map_palette_to_ghostty(p: VtPaletteRgb) -> VtPalette {
        VtPalette {
            fg: Rgb::new(p.fg.r, p.fg.g, p.fg.b),
            bg: Rgb::new(p.bg.r, p.bg.g, p.bg.b),
            cursor: Rgb::new(p.cursor.r, p.cursor.g, p.cursor.b),
            ansi: std::array::from_fn(|i| Rgb::new(p.ansi[i].r, p.ansi[i].g, p.ansi[i].b)),
        }
    }

    fn map_palette_from_ghostty(p: VtPalette) -> VtPaletteRgb {
        VtPaletteRgb {
            fg: ColorRgba::rgb(p.fg.r, p.fg.g, p.fg.b),
            bg: ColorRgba::rgb(p.bg.r, p.bg.g, p.bg.b),
            cursor: ColorRgba::rgb(p.cursor.r, p.cursor.g, p.cursor.b),
            ansi: std::array::from_fn(|i| ColorRgba::rgb(p.ansi[i].r, p.ansi[i].g, p.ansi[i].b)),
        }
    }

    fn map_feed_mode(mode: FeedMode) -> GhosttyFeedMode {
        match mode {
            FeedMode::Live => GhosttyFeedMode::Live,
            FeedMode::Replay => GhosttyFeedMode::Replay,
        }
    }

    fn forward_events(raw: Vec<GhosttyVtEvent>, out: &mut Vec<VtEvent>) {
        for ev in raw {
            match ev {
                GhosttyVtEvent::TitleChanged(t) => out.push(VtEvent::TitleChanged(t)),
                GhosttyVtEvent::CwdChanged { path, host } => {
                    out.push(VtEvent::CwdChanged { path, host });
                }
                GhosttyVtEvent::Bell => out.push(VtEvent::Bell),
                GhosttyVtEvent::ClipboardStore(s) => out.push(VtEvent::ClipboardStore(s)),
                GhosttyVtEvent::PtyWrite(b) => out.push(VtEvent::PtyWrite(b)),
                GhosttyVtEvent::AgentActivity(sig) => out.push(VtEvent::AgentActivity(sig)),
                GhosttyVtEvent::ProgramStatus(status) => out.push(VtEvent::ProgramStatus(status)),
                GhosttyVtEvent::ProgressReport(report) => out.push(VtEvent::ProgressReport(report)),
                GhosttyVtEvent::SessionResume(resume) => out.push(VtEvent::SessionResume(resume)),
                GhosttyVtEvent::SemanticPrompt(prompt) => out.push(VtEvent::SemanticPrompt(prompt)),
                GhosttyVtEvent::DesktopNotification(_) | GhosttyVtEvent::ResizeWindow { .. } => {}
            }
        }
    }

    struct CachedKittyImage {
        width: u32,
        height: u32,
        rgba: Arc<Vec<u8>>,
    }

    /// Seam 1 [`TerminalVt`] implementation backed by static `libghostty-vt` v1.1.0.
    pub struct GhosttyVt {
        inner: GhosttyTerminal,
        render_state: GhosttyRenderState,
        render_state_dirty: bool,
        render_state_synced_gen: Option<u64>,
        synced_cursor_shape: Option<CursorShape>,
        last_damage_generation: Option<u64>,
        force_full_damage: bool,
        cell_width_px: u32,
        cell_height_px: u32,
        cell_size_changed: bool,
        last_kitty_storage_gen: u64,
        last_placements_gen: u64,
        kitty_generation_bump: u64,
        kitty_images: HashMap<(u32, u64), CachedKittyImage>,
        kitty_placements: Vec<TerminalImagePlacement>,
        sync_gate: SyncFrameGate,
        started_at: Instant,
    }

    impl fmt::Debug for GhosttyVt {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("GhosttyVt")
                .field("cols", &self.inner.cols())
                .field("rows", &self.inner.rows())
                .field("generation", &self.inner.generation())
                .field("cursor", &self.cursor())
                .field("modes", &self.modes())
                .field("scroll_offset", &self.inner.scroll_offset())
                .field("scrollback_len", &self.inner.scrollback_len())
                .field("title", &self.inner.title())
                .field("cwd", &self.inner.cwd())
                .field("kitty_placements", &self.kitty_placements.len())
                .finish()
        }
    }

    impl GhosttyVt {
        /// Creates an `80x24` `GhosttyVt` instance (matching `Vt100Screen::default_80x24`).
        #[must_use]
        pub fn default_80x24() -> Self {
            match Self::new(80, 24) {
                Ok(vt) => vt,
                Err(_) => handle_alloc_error(Layout::new::<GhosttyTerminal>()),
            }
        }

        /// Creates a new `GhosttyVt` grid (`cols >= 1`, `rows >= 1`) with `4 MiB` scrollback cap,
        /// Mode 2027 Unicode grapheme clustering, and sandboxed Kitty Graphics PNG decoding.
        pub fn new(cols: u16, rows: u16) -> Result<Self, TerminalError> {
            // Register pure-Rust PNG decoder once per process before feeding any Kitty `f=100` frames.
            if let Err(err) = register_png_decoder(decode_kitty_png) {
                eprintln!("owo-mux: register_png_decoder failed: {err}");
            }
            let mut inner = GhosttyTerminal::new(cols, rows).map_err(map_vt_error)?;
            if let Err(err) = inner.set_kitty_graphics_storage_limit(MAX_KITTY_STORAGE_BYTES) {
                eprintln!("owo-mux: set_kitty_graphics_storage_limit failed: {err}");
            }
            let render_state = GhosttyRenderState::new().map_err(map_vt_error)?;
            // Enable Mode 2027 grapheme clustering and ?1007h alternate scroll by default without
            // emitting side-effect events.
            let mut discarded = Vec::new();
            inner.feed_bytes_at(
                b"\x1b[?2027h\x1b[?1007h",
                GhosttyFeedMode::Replay,
                0,
                &mut discarded,
            );
            let mut vt = Self {
                inner,
                render_state,
                render_state_dirty: false,
                render_state_synced_gen: None,
                synced_cursor_shape: None,
                last_damage_generation: None,
                force_full_damage: true,
                cell_width_px: DEFAULT_CELL_WIDTH_PX,
                cell_height_px: DEFAULT_CELL_HEIGHT_PX,
                cell_size_changed: false,
                last_kitty_storage_gen: 0,
                last_placements_gen: 0,
                kitty_generation_bump: 0,
                kitty_images: HashMap::new(),
                kitty_placements: Vec::new(),
                sync_gate: SyncFrameGate::new(),
                started_at: Instant::now(),
            };
            vt.sync_render_state();
            Ok(vt)
        }

        /// Returns remaining milliseconds until an active `?2026h` synchronized update expires
        /// (clamped to `>= 5ms`), or `None` when no synchronized update is buffered.
        #[must_use]
        pub fn sync_update_remaining_ms(&self) -> Option<u64> {
            if self.sync_gate.is_active() {
                let remaining = self
                    .sync_gate
                    .started_at
                    .map_or(SYNC_TIMEOUT, |t| SYNC_TIMEOUT.saturating_sub(t.elapsed()));
                let ms = u64::try_from(remaining.as_millis()).unwrap_or(DEFAULT_SYNC_UPDATE_TIMEOUT_MS);
                Some(ms.max(5))
            } else if self.inner.is_synchronized_update_active() {
                Some(DEFAULT_SYNC_UPDATE_TIMEOUT_MS)
            } else {
                None
            }
        }

        /// Configures scrollback byte ceiling (clamped to the `4 MiB` charter cap).
        pub fn set_scrollback_max_bytes(&mut self, max_bytes: usize) -> Result<(), TerminalError> {
            self.inner
                .set_scrollback_max_bytes(max_bytes.min(MAX_VIEWER_SCROLLBACK_BYTES))
                .map_err(map_vt_error)?;
            if !self.inner.is_synchronized_update_active() {
                self.render_state_synced_gen = None;
                self.sync_render_state();
            }
            Ok(())
        }

        fn now_ms(&self) -> u64 {
            u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
        }

        /// Refreshes `self.render_state` from `self.inner` while respecting DEC 2026 sync holds
        /// and preserving accumulated per-row dirty flags until [`TerminalVt::take_damage`].
        fn sync_render_state(&mut self) {
            if self.inner.is_synchronized_update_active() {
                return;
            }
            let cur_gen = self.inner.generation();
            if self.render_state_synced_gen == Some(cur_gen) {
                return;
            }
            if self.render_state.update(&mut self.inner).is_ok() {
                self.render_state_dirty = true;
                self.render_state_synced_gen = Some(cur_gen);
                if let Ok(cur) = self.render_state.cursor() {
                    self.synced_cursor_shape = Some(map_cursor_shape_from_ghostty(cur.shape));
                }
            }
        }

        fn sync_kitty_placements(&mut self) {
            self.sync_render_state();
            if self.sync_gate.is_active() || self.inner.is_synchronized_update_active() {
                return;
            }
            let storage_gen = self.inner.kitty_graphics().map_or(0, |kg| kg.generation());
            // Zero-overhead fast path for terminals that have never transmitted Kitty graphics.
            if storage_gen == 0
                && self.last_kitty_storage_gen == 0
                && self.kitty_placements.is_empty()
            {
                return;
            }
            if self.render_state_synced_gen != Some(self.inner.generation()) {
                return;
            }
            let placements_gen = self.render_state.image_placements_generation();
            if placements_gen == self.last_placements_gen
                && storage_gen == self.last_kitty_storage_gen
                && !self.cell_size_changed
            {
                return;
            }

            let raw_placements = self.render_state.image_placements().unwrap_or_default();
            let mut next_placements = Vec::with_capacity(raw_placements.len());
            if let Some(kg) = self.inner.kitty_graphics() {
                // Evict cached RGBA buffers for images deleted or replaced in Ghostty storage.
                self.kitty_images.retain(|&(img_id, img_gen), _| {
                    kg.image(img_id).is_some_and(|img| img.generation() == img_gen)
                });
                for p in raw_placements {
                    if p.pixel_width == 0 || p.pixel_height == 0 {
                        continue;
                    }
                    let key = (p.image_id, p.image_generation);
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        self.kitty_images.entry(key)
                    {
                        if let Some(img) = kg.image(p.image_id) {
                            let img_w = img.width();
                            let img_h = img.height();
                            let expected = (img_w as usize)
                                .checked_mul(img_h as usize)
                                .and_then(|px| px.checked_mul(4));
                            if let (Some(exp), Some(rgba)) = (expected, img.to_rgba8()) {
                                if exp > 0
                                    && rgba.len() == exp
                                    && (exp as u64) <= MAX_KITTY_STORAGE_BYTES
                                {
                                    e.insert(CachedKittyImage {
                                        width: img_w,
                                        height: img_h,
                                        rgba: Arc::new(rgba),
                                    });
                                }
                            }
                        }
                    }
                    if let Some(cached) = self.kitty_images.get(&key) {
                        next_placements.push(TerminalImagePlacement {
                            image_id: p.image_id,
                            image_generation: p.image_generation,
                            placement_id: p.placement_id,
                            layer: map_image_layer(p.layer),
                            z_index: p.z_index,
                            viewport_col: p.viewport_col,
                            viewport_row: p.viewport_row,
                            cell_offset_x: p.cell_offset_x,
                            cell_offset_y: p.cell_offset_y,
                            pixel_width: p.pixel_width,
                            pixel_height: p.pixel_height,
                            source_x: p.source_x,
                            source_y: p.source_y,
                            source_width: p.source_width,
                            source_height: p.source_height,
                            image_width: cached.width,
                            image_height: cached.height,
                            rgba_pixels: Arc::clone(&cached.rgba),
                            cell_width_px: self.cell_width_px,
                            cell_height_px: self.cell_height_px,
                        });
                    }
                }
            } else {
                self.kitty_images.clear();
            }

            self.last_kitty_storage_gen = storage_gen;
            self.last_placements_gen = placements_gen;
            self.cell_size_changed = false;
            if next_placements != self.kitty_placements {
                self.kitty_placements = next_placements;
                self.force_full_damage = true;
                self.kitty_generation_bump = self.kitty_generation_bump.saturating_add(1);
            }
        }

        fn feed_inner(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>) {
            let mut raw = Vec::new();
            let now = self.now_ms();
            self.inner
                .feed_bytes_at(data, map_feed_mode(mode), now, &mut raw);
            forward_events(raw, out_events);
            self.sync_kitty_placements();
        }

        fn grid_space(&self) -> GridPointSpace {
            if self.modes().contains(TermModes::ALT_SCREEN) {
                GridPointSpace::Active
            } else {
                GridPointSpace::Screen
            }
        }

        fn grid_point_for_abs(&self, abs_row: usize, col: u16) -> Option<GridPoint> {
            if abs_row >= self.inner.total_row_count() {
                return None;
            }
            let row_u32 = u32::try_from(abs_row).ok()?;
            let col_clamped = col.min(self.inner.cols().saturating_sub(1));
            Some(GridPoint {
                space: self.grid_space(),
                col: col_clamped,
                row: row_u32,
            })
        }

        fn select_output_span_unchecked(&self, abs_row: usize) -> Option<CommandOutputSpan> {
            let pt = self.grid_point_for_abs(abs_row, 0)?;
            let sel = self.inner.select_command_output(pt).ok()??;
            let bounds = sel.bounds(GridPointSpace::Screen)?;
            let text = sel.text().ok()?;
            if text.is_empty() {
                return None;
            }
            Some(CommandOutputSpan {
                start: (bounds.start_row as usize, bounds.start_col),
                end: (bounds.end_row as usize, bounds.end_col),
                text,
            })
        }
    }

    impl TerminalVt for GhosttyVt {
        fn cols(&self) -> u16 {
            self.inner.cols()
        }

        fn rows(&self) -> u16 {
            self.inner.rows()
        }

        fn generation(&self) -> u64 {
            self.inner
                .generation()
                .saturating_add(self.kitty_generation_bump)
        }

        fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
            self.inner
                .resize_with_cell_px(cols, rows, self.cell_width_px, self.cell_height_px)
                .map_err(map_vt_error)?;
            self.force_full_damage = true;
            self.sync_kitty_placements();
            Ok(())
        }

        fn feed_bytes(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>) {
            if matches!(mode, FeedMode::Replay) {
                if !self.sync_gate.pending_csi.is_empty() {
                    let pending = std::mem::take(&mut self.sync_gate.pending_csi);
                    self.feed_inner(&pending, FeedMode::Live, out_events);
                }
                if self.sync_gate.is_active() {
                    let buffered = self.sync_gate.take_buffered();
                    if !buffered.is_empty() {
                        self.feed_inner(&buffered, FeedMode::Live, out_events);
                    }
                    self.inner.force_flush_sync_update();
                }
                for &b in data {
                    let _ = self.sync_gate.step_byte(b);
                }
                self.feed_inner(data, FeedMode::Replay, out_events);
                return;
            }

            let _ = self.flush_expired_sync_update(out_events);
            if data.is_empty() {
                let mut raw = Vec::new();
                self.inner.drain_pending_events(&mut raw);
                forward_events(raw, out_events);
                return;
            }

            // Fast path: not in sync hold, parser at Ground, no pending ESC/CSI, and no 7-bit ESC.
            if !self.sync_gate.is_active()
                && self.sync_gate.pending_csi.is_empty()
                && self.sync_gate.state == SyncScanState::Ground
                && !data.contains(&0x1b)
            {
                self.feed_inner(data, FeedMode::Live, out_events);
                return;
            }

            let mut live_batch: Vec<u8> = Vec::with_capacity(data.len());
            for &b in data {
                let signal = self.sync_gate.step_byte(b);
                if self.sync_gate.is_active() {
                    self.sync_gate.buf.push(b);
                    if signal == Some(false) || self.sync_gate.buf.len() >= MAX_SYNC_FRAME_BYTES {
                        let buffered = self.sync_gate.take_buffered();
                        self.feed_inner(&buffered, FeedMode::Live, out_events);
                        self.inner.force_flush_sync_update();
                        self.sync_kitty_placements();
                    }
                } else if signal == Some(true) {
                    // BSU (`?2026h`): commit all live bytes preceding this BSU sequence first,
                    // then buffer the BSU + frame bytes until ESU or watchdog timeout.
                    if !live_batch.is_empty() {
                        self.feed_inner(&live_batch, FeedMode::Live, out_events);
                        live_batch.clear();
                    }
                    self.sync_gate.active = true;
                    self.sync_gate.started_at = Some(Instant::now());
                    self.sync_gate.buf.clear();
                    self.sync_gate
                        .buf
                        .extend_from_slice(&self.sync_gate.pending_csi);
                    self.sync_gate.pending_csi.clear();
                    self.sync_gate.buf.push(b);
                } else if matches!(self.sync_gate.state, SyncScanState::Esc | SyncScanState::Csi)
                    && !self.sync_gate.csi_overflow
                {
                    // Hold potential BSU prefix across chunk boundaries so split `\x1b[?202` + `6h`
                    // never leaks into `GhosttyTerminal` or bumps `generation()` prematurely.
                    self.sync_gate.pending_csi.push(b);
                } else {
                    if !self.sync_gate.pending_csi.is_empty() {
                        live_batch.extend_from_slice(&self.sync_gate.pending_csi);
                        self.sync_gate.pending_csi.clear();
                    }
                    live_batch.push(b);
                }
            }

            if !self.sync_gate.is_active() && !live_batch.is_empty() {
                self.feed_inner(&live_batch, FeedMode::Live, out_events);
            }
        }

        fn modes(&self) -> TermModes {
            let mut m = map_modes_from_ghostty(self.inner.modes());
            if self.sync_gate.is_active() {
                m |= TermModes::SYNCHRONIZED_OUTPUT;
            }
            m
        }

        fn cursor(&self) -> CursorState {
            let c = self.inner.cursor();
            let shape = self
                .synced_cursor_shape
                .unwrap_or_else(|| map_cursor_shape_from_ghostty(c.shape));
            CursorState {
                row: c.row,
                col: c.col,
                shape,
                visible: c.visible && shape != CursorShape::Hidden,
                wide: c.wide,
                blinking: c.blinking,
            }
        }

        fn scroll_offset(&self) -> usize {
            self.inner.scroll_offset()
        }

        fn scrollback_len(&self) -> usize {
            self.inner.scrollback_len()
        }

        fn scrollback_bytes(&self) -> usize {
            self.inner.scrollback_bytes()
        }

        fn scroll_region(&self) -> (u16, u16) {
            self.inner.scroll_region()
        }

        fn scroll_lines(&mut self, delta: isize) {
            self.inner.scroll_lines(delta);
            self.sync_kitty_placements();
        }

        fn scroll_to_bottom(&mut self) {
            self.inner.scroll_to_bottom();
            self.sync_kitty_placements();
        }

        fn clear_scrollback(&mut self) {
            let mut discarded = Vec::new();
            self.force_flush_sync_update(&mut discarded);
            if self.modes().contains(TermModes::ALT_SCREEN) {
                return;
            }
            self.sync_gate.reset();
            if let Err(err) = self.inner.clear_screen_and_scrollback() {
                eprintln!("owo-mux: clear_screen_and_scrollback failed: {err}");
            }
            self.force_full_damage = true;
            self.sync_kitty_placements();
        }

        fn is_synchronized_update_active(&self) -> bool {
            self.sync_gate.is_active() || self.inner.is_synchronized_update_active()
        }

        fn flush_expired_sync_update(&mut self, out_events: &mut Vec<VtEvent>) -> bool {
            if self.sync_gate.is_expired() {
                self.force_flush_sync_update(out_events);
                return true;
            }
            let now = self.now_ms();
            if self
                .inner
                .flush_expired_sync_update(now, DEFAULT_SYNC_UPDATE_TIMEOUT_MS)
            {
                let mut raw = Vec::new();
                self.inner.drain_pending_events(&mut raw);
                forward_events(raw, out_events);
                self.sync_kitty_placements();
                return true;
            }
            false
        }

        fn force_flush_sync_update(&mut self, out_events: &mut Vec<VtEvent>) {
            if self.sync_gate.is_active() {
                let buffered = self.sync_gate.take_buffered();
                if !buffered.is_empty() {
                    self.feed_inner(&buffered, FeedMode::Live, out_events);
                }
            }
            if self.inner.is_synchronized_update_active() {
                self.inner.force_flush_sync_update();
                let mut raw = Vec::new();
                self.inner.drain_pending_events(&mut raw);
                forward_events(raw, out_events);
                self.sync_kitty_placements();
            }
        }

        fn set_palette(&mut self, palette: VtPaletteRgb) {
            if let Err(err) = self.inner.set_palette(map_palette_to_ghostty(palette)) {
                eprintln!("owo-mux: set_palette failed: {err}");
            } else {
                self.force_full_damage = true;
                self.sync_render_state();
            }
        }

        fn palette(&self) -> VtPaletteRgb {
            map_palette_from_ghostty(self.inner.palette())
        }

        fn title(&self) -> Option<&str> {
            self.inner.title()
        }

        fn cwd(&self) -> Option<&str> {
            self.inner.cwd()
        }

        fn cwd_host(&self) -> &str {
            self.inner.cwd_host()
        }

        fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
            self.inner.osc_agent_signal()
        }

        fn last_program_status(&self) -> Option<&ProgramStatus> {
            self.inner.last_program_status()
        }

        fn last_progress(&self) -> Option<ProgressReport> {
            self.inner.last_progress()
        }

        fn last_session_resume(&self) -> Option<&SessionResume> {
            self.inner.last_session_resume()
        }

        fn bell_count(&self) -> u64 {
            self.inner.bell_count()
        }

        fn take_damage(&mut self) -> VtDamage {
            if self.is_synchronized_update_active() {
                return VtDamage::Partial(Vec::new());
            }
            if !self.render_state_dirty
                && !self.force_full_damage
                && self.last_damage_generation == Some(self.generation())
            {
                return VtDamage::Partial(Vec::new());
            }
            self.sync_render_state();
            let update_ok = self.render_state_synced_gen == Some(self.inner.generation());
            let damage = if self.force_full_damage || !update_ok {
                self.force_full_damage = false;
                VtDamage::Full
            } else {
                map_damage(
                    self.render_state
                        .collect_damage()
                        .unwrap_or(GhosttyVtDamage::Full),
                )
            };
            let _ = self.render_state.clean();
            self.render_state_dirty = false;
            self.last_damage_generation = Some(self.generation());
            damage
        }

        fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
            let inner_sync_hold = self.inner.is_synchronized_update_active();
            if inner_sync_hold
                && self.render_state_synced_gen.is_some()
                && self.render_state.cols() == self.inner.cols()
                && self.render_state.rows() == self.inner.rows()
                && self
                    .render_state
                    .visit_visible_row(vis_row, None, &mut |cell| f(map_cell_view(cell)))
                    .is_ok()
            {
                return;
            }
            self.inner
                .visit_visible_row(vis_row, &mut |cell| f(map_cell_view(cell)));
        }

        fn visit_visible_rows(&self, f: &mut dyn FnMut(usize, CellView<'_>)) {
            let inner_sync_hold = self.inner.is_synchronized_update_active();
            let use_render_state = if inner_sync_hold {
                self.render_state_synced_gen.is_some()
                    && self.render_state.cols() == self.inner.cols()
                    && self.render_state.rows() == self.inner.rows()
            } else {
                self.render_state_synced_gen == Some(self.inner.generation())
            };
            let mut last_row_emitted: Option<usize> = None;
            if use_render_state {
                // During an inner-only DEC 2026 hold, skip live terminal hyperlink lookups so
                // uncommitted post-BSU links never mix into the frozen pre-BSU render state.
                let link_term = (!inner_sync_hold).then_some(&self.inner);
                if self
                    .render_state
                    .visit_visible_rows(link_term, &mut |vis_row, cell| {
                        last_row_emitted = Some(vis_row);
                        f(vis_row, map_cell_view(cell));
                    })
                    .is_ok()
                {
                    return;
                }
            }
            self.inner.visit_visible_rows(&mut |vis_row, cell| {
                if last_row_emitted.is_some_and(|emitted| vis_row <= emitted) {
                    return;
                }
                f(vis_row, map_cell_view(cell));
            });
        }

        fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool {
            self.inner
                .visit_abs_row(abs_row, &mut |cell| f(map_cell_view(cell)))
        }

        fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize> {
            self.inner.visible_row_to_abs(vis_row)
        }

        fn total_row_count(&self) -> usize {
            self.inner.total_row_count()
        }

        fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget> {
            self.inner
                .hyperlink_at_abs(abs_row, col)
                .map(|h| HyperlinkTarget { id: h.id, uri: h.uri })
        }

        fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String> {
            self.inner.recent_scrollback_tail(max_lines)
        }

        fn line_text(&self, row: u16) -> Option<String> {
            self.inner.line_text(row)
        }

        fn visible_lines(&self) -> Vec<String> {
            self.inner.visible_lines()
        }

        fn word_span_at(&self, abs_row: usize, col: u16) -> Option<(u16, u16)> {
            let pt = self.grid_point_for_abs(abs_row, col)?;
            let sel = self.inner.select_word(pt).ok()??;
            let bounds = sel.bounds(pt.space)?;
            let max_col = self.inner.cols().saturating_sub(1);
            let start_row = bounds.start_row as usize;
            let end_row = bounds.end_row as usize;
            // shortcut: clamps multi-row wrapped word spans to the clicked row, upgrade if OwOMetalSurface supports multi-row word anchors.
            if start_row == abs_row && end_row == abs_row {
                Some((bounds.start_col, bounds.end_col))
            } else if start_row == abs_row {
                Some((bounds.start_col, max_col))
            } else if end_row == abs_row {
                Some((0, bounds.end_col))
            } else if start_row < abs_row && abs_row < end_row {
                Some((0, max_col))
            } else {
                Some((col, col))
            }
        }

        fn logical_line_span_at(&self, abs_row: usize) -> Option<((usize, u16), (usize, u16))> {
            let pt = self.grid_point_for_abs(abs_row, 0)?;
            let sel = self.inner.select_line(pt, false).ok()??;
            let bounds = sel.bounds(pt.space)?;
            Some((
                (bounds.start_row as usize, bounds.start_col),
                (bounds.end_row as usize, bounds.end_col),
            ))
        }

        fn extract_selection_text(
            &self,
            start: (usize, u16),
            end: (usize, u16),
            rectangle: bool,
        ) -> Option<String> {
            let p0 = self.grid_point_for_abs(start.0, start.1)?;
            let p1 = self.grid_point_for_abs(end.0, end.1)?;
            let sel = self.inner.select_simple(p0, p1, rectangle).ok()?;
            let text = sel.text().ok()?;
            (!text.is_empty()).then_some(text)
        }

        fn search_matches(
            &mut self,
            query: &str,
            max_matches: usize,
        ) -> Option<Vec<(usize, u16, u16)>> {
            if query.is_empty() || max_matches == 0 {
                return Some(Vec::new());
            }
            // shortcut: creates a scoped TerminalSearch per query, upgrade to persistent incremental search if live Cmd+F streaming lags.
            let mut search = TerminalSearch::new(&mut self.inner).ok()?;
            search.set_needle(query).ok()?;
            search.run().ok()?;
            let raw = search.matches().ok()?;
            let max_col = search.terminal().cols().saturating_sub(1);
            // Ghostty returns newest-to-oldest: keep the newest `max_matches` first, then order oldest-to-newest.
            let mut out: Vec<(usize, u16, u16)> = raw
                .into_iter()
                .take(max_matches)
                .map(|m| {
                    let row = m.screen.start_row as usize;
                    let start_col = m.screen.start_col;
                    let end_col = if m.screen.end_row == m.screen.start_row {
                        m.screen.end_col
                    } else {
                        max_col
                    };
                    (row, start_col, end_col)
                })
                .collect();
            out.sort_by_key(|&(row, c0, _)| (row, c0));
            Some(out)
        }

        fn row_semantic_prompt_at_abs(&self, abs_row: usize) -> RowSemanticPrompt {
            match self.inner.row_semantic_prompt_at_abs(abs_row) {
                GhosttyRowSemanticPrompt::None => RowSemanticPrompt::None,
                GhosttyRowSemanticPrompt::Prompt => RowSemanticPrompt::Prompt,
                GhosttyRowSemanticPrompt::PromptContinuation => {
                    RowSemanticPrompt::PromptContinuation
                }
            }
        }

        fn scroll_prompts(&mut self, delta: isize) {
            self.inner.scroll_prompts(delta);
            self.sync_kitty_placements();
        }

        fn command_output_span_at(&self, abs_row: usize) -> Option<CommandOutputSpan> {
            if self.modes().contains(TermModes::ALT_SCREEN)
                || abs_row >= self.inner.total_row_count()
                || self.row_semantic_prompt_at_abs(abs_row) != RowSemanticPrompt::None
            {
                return None;
            }
            // Require a preceding OSC 133 prompt mark (primary or continuation) so non-OSC-133
            // terminals fail closed even if a wrapped prompt's leading row was evicted.
            let has_prior_prompt = (0..abs_row)
                .rev()
                .any(|r| self.row_semantic_prompt_at_abs(r) != RowSemanticPrompt::None);
            if !has_prior_prompt {
                return None;
            }
            self.select_output_span_unchecked(abs_row)
        }

        fn latest_command_output_span(&self, max_row: usize) -> Option<CommandOutputSpan> {
            if self.modes().contains(TermModes::ALT_SCREEN) {
                return None;
            }
            let total = self.inner.total_row_count();
            let top_limit = max_row.min(total.checked_sub(1)?);
            let mut r = top_limit;
            loop {
                // Skip prompt lines at or above `r`.
                while self.row_semantic_prompt_at_abs(r) != RowSemanticPrompt::None {
                    r = r.checked_sub(1)?;
                }
                let block_end = r;
                // Walk up once to locate the preceding prompt row for this block.
                let prompt_row = (0..block_end)
                    .rev()
                    .find(|&row| self.row_semantic_prompt_at_abs(row) != RowSemanticPrompt::None)?;
                for cand in ((prompt_row + 1)..=block_end).rev() {
                    if let Some(span) = self.select_output_span_unchecked(cand) {
                        return Some(span);
                    }
                }
                r = prompt_row.checked_sub(1)?;
            }
        }

        fn image_placements(&self) -> &[TerminalImagePlacement] {
            &self.kitty_placements
        }

        fn set_cell_pixel_size(&mut self, cell_width_px: u32, cell_height_px: u32) {
            let w = cell_width_px.max(1);
            let h = cell_height_px.max(1);
            if (w, h) == (self.cell_width_px, self.cell_height_px) {
                return;
            }
            self.cell_width_px = w;
            self.cell_height_px = h;
            self.cell_size_changed = true;
            self.force_full_damage = true;
            if let Err(err) =
                self.inner
                    .resize_with_cell_px(self.inner.cols(), self.inner.rows(), w, h)
            {
                eprintln!("owo-mux: resize_with_cell_px failed: {err}");
            }
            self.sync_kitty_placements();
        }

        fn tick_kitty_animations(&mut self, now_ms: u64) -> Option<u64> {
            let prev_gen = self.inner.kitty_graphics().map_or(0, |kg| kg.generation());
            let next_ms = self.inner.kitty_graphics_animation_tick(now_ms);
            let post_gen = self.inner.kitty_graphics().map_or(0, |kg| kg.generation());
            // Also sync when `next_ms` is `None` if a finite-loop animation just stepped onto its final frame.
            if next_ms.is_some() || post_gen != prev_gen {
                if !self.inner.is_synchronized_update_active() {
                    self.render_state_synced_gen = None;
                }
                self.sync_kitty_placements();
            }
            next_ms
        }
    }
}
