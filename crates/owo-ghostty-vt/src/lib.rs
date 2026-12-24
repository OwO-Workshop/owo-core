//! Safe Rust FFI wrapper over static `libghostty-vt` v1.1.0 for The OwO Line v2.
//!
//! Architecture & safety guarantees:
//! - **Zone B1 zero-network:** zero HTTP/network crates, zero standard-library networking, zero
//!   network calls in `build.rs`, zero `-lc++` dynamic linkage.
//! - **No Cargo cycle with `owo-mux`:** standalone crate whose public types align 1:1 with
//!   `crates/owo-mux/src/terminal_vt.rs` (Seam 1) so Wave 3 (`#351`) implements `TerminalVt`
//!   in a thin adapter.
//! - **Memory & lifetime safety:** all `unsafe` C FFI is encapsulated behind `Send + !Sync`
//!   owned handles (`GhosttyTerminal`, `GhosttyRenderState`) and `!Send + !Sync` lifetime-checked
//!   views/encoders (`RowIterator<'a>`, `CellIterator<'a>`, `Selection<'a>`, `TerminalSearch<'a>`,
//!   `KittyGraphics<'a>`, `KittyGraphicsImage<'a>`, `KeyEncoder`, `MouseEncoder`).

pub mod encoders;
pub mod kitty_graphics;
pub mod osc;
pub mod render_state;
pub mod search;
pub mod selection;
mod sys;
pub mod terminal;

use std::error::Error;
use std::ffi::{c_void, CStr};
use std::fmt;
use std::ops::{BitOr, BitOrAssign};
use std::ptr;

pub use owo_ctl::agent_profile::AgentActivitySignal;

pub use encoders::{
    encode_focus, encode_paste, encode_size_report, paste_is_safe, KeyAction, KeyCode, KeyEncoder,
    KeyEventInput, KeyMods, KittyKeyFlags, MouseAction, MouseButton, MouseEncoder,
    MouseEncoderSize, MouseEventInput, MouseFormat, MouseTrackingMode, OptionAsAlt, SizeReportSize,
    SizeReportStyle,
};
pub use kitty_graphics::{
    register_png_decoder, DecodedPng, ImageLayer, KittyGraphics, KittyGraphicsImage,
    KittyImageFormat, KittyPlacementKind, KittySandboxStatus, KittyStoragePlacement, PngDecoderFn,
};
pub use osc::{
    parse_osc7_cwd, parse_osc_session_resume, validate_hyperlink_uri, DesktopNotification,
    ProgramStatus, ProgramStatusKind, ProgramStatusState, ProgressReport, ProgressState,
    RowSemanticPrompt, SemanticPromptEvent, SemanticPromptKind, SemanticPromptStyle, SessionResume,
    MAX_OSC_PAYLOAD_BYTES,
};
pub use render_state::{
    CellIterator, GhosttyRenderState, RenderColors, RenderDirty, RenderImageIterator,
    RenderImagePlacement, RowIterator, RowSelectionRange,
};
pub use search::{SearchMatch, SearchScrollPolicy, SearchStatus, TerminalSearch};
pub use selection::{Selection, SelectionBounds};
pub use terminal::{
    GhosttyTerminal, DEFAULT_CELL_HEIGHT_PX, DEFAULT_CELL_WIDTH_PX, DEFAULT_SCROLLBACK_MAX_BYTES,
    DEFAULT_SYNC_UPDATE_TIMEOUT_MS,
};

/// Errors returned by `owo-ghostty-vt` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VtError {
    OutOfMemory,
    InvalidValue,
    OutOfSpace,
    NoValue,
    IoError,
    LimitExceeded,
    Rejected,
    Unsupported,
    InvalidDimensions { cols: u16, rows: u16 },
    Unknown(i32),
}

impl VtError {
    pub(crate) const fn from_code(code: sys::GhosttyResult) -> Self {
        match code {
            sys::GHOSTTY_OUT_OF_MEMORY => Self::OutOfMemory,
            sys::GHOSTTY_INVALID_VALUE => Self::InvalidValue,
            sys::GHOSTTY_OUT_OF_SPACE => Self::OutOfSpace,
            sys::GHOSTTY_NO_VALUE => Self::NoValue,
            sys::GHOSTTY_IO_ERROR => Self::IoError,
            sys::GHOSTTY_LIMIT_EXCEEDED => Self::LimitExceeded,
            sys::GHOSTTY_REJECTED => Self::Rejected,
            sys::GHOSTTY_UNSUPPORTED => Self::Unsupported,
            other => Self::Unknown(other),
        }
    }
}

impl fmt::Display for VtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfMemory => write!(f, "libghostty-vt out of memory"),
            Self::InvalidValue => write!(f, "libghostty-vt invalid argument or handle"),
            Self::OutOfSpace => write!(f, "libghostty-vt output buffer too small"),
            Self::NoValue => write!(f, "libghostty-vt requested property has no value"),
            Self::IoError => write!(f, "libghostty-vt external I/O error"),
            Self::LimitExceeded => write!(f, "libghostty-vt configured limit exceeded"),
            Self::Rejected => write!(f, "libghostty-vt operation rejected by safety check"),
            Self::Unsupported => write!(f, "libghostty-vt feature or option unsupported"),
            Self::InvalidDimensions { cols, rows } => {
                write!(f, "invalid terminal grid dimensions {cols}x{rows}")
            }
            Self::Unknown(code) => write!(f, "libghostty-vt unknown result code {code}"),
        }
    }
}

impl Error for VtError {}

pub(crate) const fn check_result(code: sys::GhosttyResult) -> Result<(), VtError> {
    if code == sys::GHOSTTY_SUCCESS {
        Ok(())
    } else {
        Err(VtError::from_code(code))
    }
}

/// Centralized stack-first (or query-first when `N == 0`) byte-buffer retry for `libghostty-vt`
/// functions using the `GHOSTTY_OUT_OF_SPACE` required-capacity protocol.
pub(crate) fn encode_with_retry<const N: usize>(
    mut f: impl FnMut(*mut u8, usize, &mut usize) -> sys::GhosttyResult,
) -> Result<Vec<u8>, VtError> {
    let mut needed = 0usize;
    if N > 0 {
        let mut stack = [0u8; N];
        let rc = f(stack.as_mut_ptr(), stack.len(), &mut needed);
        if rc == sys::GHOSTTY_SUCCESS {
            return Ok(stack[..needed.min(stack.len())].to_vec());
        }
        if rc != sys::GHOSTTY_OUT_OF_SPACE {
            return Err(VtError::from_code(rc));
        }
    } else {
        let rc = f(ptr::null_mut(), 0, &mut needed);
        if rc == sys::GHOSTTY_SUCCESS && needed == 0 {
            return Ok(Vec::new());
        }
        if rc != sys::GHOSTTY_OUT_OF_SPACE {
            return Err(VtError::from_code(rc));
        }
    }

    let mut out = vec![0u8; needed];
    let mut written = 0usize;
    check_result(f(out.as_mut_ptr(), out.len(), &mut written))?;
    out.truncate(written);
    Ok(out)
}

/// Compile-time feature flags reported by the statically linked `libghostty-vt` binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildInfo {
    pub simd: bool,
    pub kitty_graphics: bool,
    pub selection: bool,
    pub search: bool,
    pub render_state: bool,
    pub input_encode: bool,
}

/// Returns the version string of the linked `libghostty-vt` library (e.g. `"1.1.0"`).
#[must_use]
pub fn library_version() -> &'static str {
    // SAFETY: `ghostty_version()` returns a static non-null NUL-terminated string.
    let ptr = unsafe { sys::ghostty_version() };
    if ptr.is_null() {
        return "";
    }
    // SAFETY: Pointer is static and NUL-terminated for the lifetime of the process.
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or("")
}

/// Queries compile-time feature flags from `ghostty_build_info()`.
#[must_use]
pub fn build_info() -> BuildInfo {
    let query = |key: sys::GhosttyBuildInfo| -> bool {
        let mut val = false;
        // SAFETY: Out-pointer matches `bool*` for every boolean `GhosttyBuildInfo` key.
        let rc = unsafe { sys::ghostty_build_info(key, (&raw mut val).cast::<c_void>()) };
        rc == sys::GHOSTTY_SUCCESS && val
    };
    BuildInfo {
        simd: query(sys::GHOSTTY_BUILD_INFO_SIMD),
        kitty_graphics: query(sys::GHOSTTY_BUILD_INFO_KITTY_GRAPHICS),
        selection: query(sys::GHOSTTY_BUILD_INFO_FEATURE_SELECTION),
        search: query(sys::GHOSTTY_BUILD_INFO_FEATURE_SEARCH),
        render_state: query(sys::GHOSTTY_BUILD_INFO_FEATURE_RENDER_STATE),
        input_encode: query(sys::GHOSTTY_BUILD_INFO_FEATURE_INPUT_ENCODE),
    }
}

/// 24-bit RGB color triple.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub(crate) const fn from_raw(raw: sys::GhosttyColorRgb) -> Self {
        Self {
            r: raw.r,
            g: raw.g,
            b: raw.b,
        }
    }

    pub(crate) const fn to_raw(self) -> sys::GhosttyColorRgb {
        sys::GhosttyColorRgb {
            r: self.r,
            g: self.g,
            b: self.b,
        }
    }
}

/// ANSI 16-color, xterm 256-color, or 24-bit truecolor terminal color specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VtColor {
    Indexed(u8),
    Rgb(Rgb),
}

/// Resolves xterm 256-color indices (`16..=255`) into RGB values.
#[must_use]
pub const fn resolve_xterm_256_color(idx: u8) -> Rgb {
    match idx {
        16..=231 => {
            let n = idx - 16;
            let r_i = n / 36;
            let g_i = (n % 36) / 6;
            let b_i = n % 6;
            let r = if r_i == 0 { 0 } else { 55 + r_i * 40 };
            let g = if g_i == 0 { 0 } else { 55 + g_i * 40 };
            let b = if b_i == 0 { 0 } else { 55 + b_i * 40 };
            Rgb::new(r, g, b)
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            Rgb::new(v, v, v)
        }
        _ => Rgb::new(0x18, 0x1c, 0x24),
    }
}

/// Theme RGB palette applied to [`GhosttyTerminal::set_palette`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VtPalette {
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Rgb,
    pub ansi: [Rgb; 16],
}

impl Default for VtPalette {
    fn default() -> Self {
        Self {
            fg: Rgb::new(0xe6, 0xed, 0xf3),
            bg: Rgb::new(0x0d, 0x11, 0x17),
            cursor: Rgb::new(0x58, 0xa6, 0xff),
            ansi: [
                Rgb::new(0x18, 0x1c, 0x24),
                Rgb::new(0xf8, 0x71, 0x71),
                Rgb::new(0x34, 0xd3, 0x99),
                Rgb::new(0xfb, 0xbf, 0x24),
                Rgb::new(0x58, 0xa6, 0xff),
                Rgb::new(0xc0, 0x84, 0xfc),
                Rgb::new(0x38, 0xbd, 0xf8),
                Rgb::new(0xe6, 0xed, 0xf3),
                Rgb::new(0x8b, 0x94, 0x9e),
                Rgb::new(0xff, 0x8a, 0x8a),
                Rgb::new(0x6e, 0xe7, 0xb7),
                Rgb::new(0xfd, 0xe0, 0x47),
                Rgb::new(0x7d, 0xa8, 0xf8),
                Rgb::new(0xd8, 0xb4, 0xfe),
                Rgb::new(0x67, 0xe8, 0xf9),
                Rgb::new(0xff, 0xff, 0xff),
            ],
        }
    }
}

/// Terminal mode bitflags aligned 1:1 with `crates/owo-mux/src/terminal_vt.rs::TermModes`.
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

    pub const MOUSE_MODE: Self =
        Self(Self::MOUSE_REPORT_CLICK.0 | Self::MOUSE_DRAG.0 | Self::MOUSE_MOTION.0);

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

/// DECSCUSR cursor shape aligned with Seam 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
    HollowBlock,
    Hidden,
}

/// Cursor snapshot aligned with Seam 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorState {
    pub row: u16,
    pub col: u16,
    pub shape: CursorShape,
    pub visible: bool,
    pub wide: bool,
    pub blinking: bool,
}

/// SGR underline style (`CSI 4:0..=5 m`) aligned with Seam 1.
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

/// Visual SGR attributes for a terminal cell, aligned with Seam 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellAttrs {
    pub fg: Option<VtColor>,
    pub bg: Option<VtColor>,
    pub underline_color: Option<VtColor>,
    pub underline: UnderlineStyle,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub hidden: bool,
    pub inverse: bool,
    pub soft_wrap: bool,
}

/// Borrowed zero-copy view of a single terminal cell yielded by row visitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellView<'a> {
    pub col: u16,
    /// Authoritative cell display width (`0` = wide continuation spacer, `1` = narrow, `2` = wide).
    pub width: u8,
    pub ch: char,
    /// Additional grapheme cluster scalars (combining marks, ZWJ sequences, regional flags, VS16).
    pub zerowidth: &'a [char],
    pub attrs: CellAttrs,
    pub resolved_fg: Option<Rgb>,
    pub resolved_bg: Option<Rgb>,
    pub hyperlink_uri: Option<&'a str>,
    pub selected: bool,
}

/// Validated OSC-8 hyperlink identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperlinkTarget {
    pub id: String,
    pub uri: String,
}

/// Distinguishes live PTY bytes from historical scrollback replay (PR `#340`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedMode {
    Live,
    Replay,
}

/// Side-effect events emitted during [`GhosttyTerminal::feed_bytes_at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtEvent {
    TitleChanged(Option<String>),
    CwdChanged { path: String, host: String },
    Bell,
    ClipboardStore(String),
    PtyWrite(Vec<u8>),
    AgentActivity(AgentActivitySignal),
    ProgramStatus(ProgramStatus),
    SessionResume(SessionResume),
    SemanticPrompt(SemanticPromptEvent),
    ProgressReport(ProgressReport),
    DesktopNotification(DesktopNotification),
    ResizeWindow { cols: u16, rows: u16 },
}

/// Column damage bounds for a single 0-based visible row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VtLineDamage {
    pub row: u16,
    pub left_col: u16,
    pub right_col: u16,
}

/// Viewport damage reported by [`GhosttyTerminal::take_damage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtDamage {
    Full,
    Partial(Vec<VtLineDamage>),
}

/// Coordinate system for [`GridPoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GridPointSpace {
    Active,
    Viewport,
    Screen,
    History,
}

impl GridPointSpace {
    pub(crate) const fn to_raw(self) -> sys::GhosttyPointTag {
        match self {
            Self::Active => sys::GHOSTTY_POINT_TAG_ACTIVE,
            Self::Viewport => sys::GHOSTTY_POINT_TAG_VIEWPORT,
            Self::Screen => sys::GHOSTTY_POINT_TAG_SCREEN,
            Self::History => sys::GHOSTTY_POINT_TAG_HISTORY,
        }
    }
}

/// Grid coordinate in a chosen [`GridPointSpace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GridPoint {
    pub space: GridPointSpace,
    pub col: u16,
    pub row: u32,
}

impl GridPoint {
    #[must_use]
    pub const fn active(col: u16, row: u32) -> Self {
        Self {
            space: GridPointSpace::Active,
            col,
            row,
        }
    }

    #[must_use]
    pub const fn viewport(col: u16, row: u32) -> Self {
        Self {
            space: GridPointSpace::Viewport,
            col,
            row,
        }
    }

    #[must_use]
    pub const fn screen(col: u16, row: u32) -> Self {
        Self {
            space: GridPointSpace::Screen,
            col,
            row,
        }
    }

    pub(crate) const fn to_raw(self) -> sys::GhosttyPoint {
        sys::GhosttyPoint::new(self.space.to_raw(), self.col, self.row)
    }
}
