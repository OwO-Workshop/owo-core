//! Safe `Send + !Sync` RAII [`GhosttyTerminal`] wrapper over `<ghostty/vt/terminal.h>`.
//!
//! Aligns 1:1 with `crates/owo-mux/src/terminal_vt.rs` (Seam 1) while preserving zero-overhead
//! access to native `libghostty-vt` v1.1.0 features (`GhosttyRenderState`, `selection.h`,
//! `search.h`, `kitty_graphics.h`, `OSC 133`, `OSC 7501`, `OSC 21337`, DEC `2026`, Mode `2027`).

use std::ffi::c_void;
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::{self, NonNull};

use owo_ctl::agent_profile::{
    parse_osc_program_status, AgentActivitySignal, MAX_OSC_APP_BYTES, MAX_OSC_TITLE_BYTES,
    MAX_TELEMETRY_MESSAGE_BYTES, MAX_TELEMETRY_SHORT_FIELD_BYTES,
};

use crate::kitty_graphics::{KittyGraphics, KittySandboxStatus};
use crate::osc::{
    parse_osc7_cwd, parse_osc_session_resume, DesktopNotification, ProgramStatus,
    ProgramStatusKind, ProgramStatusState, ProgressReport, ProgressState, RowSemanticPrompt,
    SemanticPromptEvent, SemanticPromptKind, SemanticPromptStyle, SessionResume,
    MAX_OSC_PAYLOAD_BYTES,
};
use crate::render_state::{
    cell_width_from_raw, decode_cell_attrs, read_graphemes_with, read_validated_hyperlink,
    GhosttyRenderState,
};
use crate::selection::Selection;
use crate::sys;
use crate::{
    check_result, resolve_xterm_256_color, CellAttrs, CellView, CursorShape, CursorState, FeedMode,
    GridPoint, HyperlinkTarget, Rgb, TermModes, VtColor, VtDamage, VtError, VtEvent, VtPalette,
};

/// Default scrollback memory ceiling per terminal session (`4 MiB`, `CHARTER.md` §10.6).
pub const DEFAULT_SCROLLBACK_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default logical cell dimensions used for XTWINOPS `CSI 14/16 t` and Kitty pixel sizing.
pub const DEFAULT_CELL_WIDTH_PX: u32 = 8;
pub const DEFAULT_CELL_HEIGHT_PX: u32 = 21;

/// Default DEC 2026 synchronized-output watchdog hold timeout (ms) on caller-supplied `Clock`.
pub const DEFAULT_SYNC_UPDATE_TIMEOUT_MS: u64 = 150;

/// Heap-allocated callback state owned via raw `NonNull<CallbackState>` (`Box::into_raw`) so
/// `GHOSTTY_TERMINAL_OPT_USERDATA` never aliases a live Rust `Box<T>` (`noalias` / Stacked Borrows
/// sound across C FFI).
///
/// Safety invariants:
/// - References `&CallbackState` / `&mut CallbackState` are formed strictly outside C FFI calls.
/// - No callback ever re-enters `ghostty_terminal_vt_write`.
/// - Every `extern "C"` trampoline traps panics with `catch_unwind`.
/// - `GhosttyTerminal::drop` clears `USERDATA` and calls `ghostty_terminal_free` before freeing
///   this allocation via `Box::from_raw`.
struct CallbackState {
    replay_mode: bool,
    current_now_ms: u64,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    title: Option<String>,
    cwd: Option<String>,
    cwd_host: String,
    osc_agent_signal: Option<AgentActivitySignal>,
    last_program_status: Option<ProgramStatus>,
    last_progress: Option<ProgressReport>,
    last_session_resume: Option<SessionResume>,
    bell_count: u64,
    sync_hold_started_ms: Option<u64>,
    cursor_shape: CursorShape,
    pending_events: Vec<VtEvent>,
}

impl CallbackState {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            replay_mode: false,
            current_now_ms: 0,
            cols,
            rows,
            cell_width_px: DEFAULT_CELL_WIDTH_PX,
            cell_height_px: DEFAULT_CELL_HEIGHT_PX,
            title: None,
            cwd: None,
            cwd_host: String::new(),
            osc_agent_signal: None,
            last_program_status: None,
            last_progress: None,
            last_session_resume: None,
            bell_count: 0,
            sync_hold_started_ms: None,
            cursor_shape: CursorShape::Block,
            pending_events: Vec::new(),
        }
    }
    fn record_program_status(&mut self, status: ProgramStatus) {
        if status.state == ProgramStatusState::Clear {
            self.osc_agent_signal = None;
            self.last_program_status = None;
        } else {
            if let Some(sig) = status.to_agent_signal() {
                self.osc_agent_signal = Some(sig);
                self.pending_events.push(VtEvent::AgentActivity(sig));
            }
            self.last_program_status = Some(status.clone());
        }
        self.pending_events.push(VtEvent::ProgramStatus(status));
    }
}

fn sanitize_osc_text_field(raw: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        let mapped = if ch.is_whitespace() {
            ' '
        } else if ch.is_control()
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        } else {
            ch
        };
        if out.len().saturating_add(mapped.len_utf8()) > max_bytes {
            break;
        }
        out.push(mapped);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VtParseState {
    Ground,
    Escape,
    Csi,
    String,
    StringEsc,
}

/// Zero-allocation VT-state-aware CSI observer tracking `DECSCUSR` (`CSI Ps SP q`), `DECSTBM`
/// (`CSI Pt ; Pb r`), `DECSTR` (`CSI ! p`), and `RIS` (`ESC c`) without being spoofed by
/// OSC/DCS/APC string payloads or touching Ghostty's dirty bits.
struct CsiObserver {
    state: VtParseState,
    buf: [u8; 32],
    len: usize,
    overflow: bool,
    primary_scroll_region: (u16, u16),
    alt_scroll_region: (u16, u16),
    in_alt: bool,
}

impl CsiObserver {
    fn new(rows: u16) -> Self {
        let full = (0, rows.saturating_sub(1));
        Self {
            state: VtParseState::Ground,
            buf: [0; 32],
            len: 0,
            overflow: false,
            primary_scroll_region: full,
            alt_scroll_region: full,
            in_alt: false,
        }
    }

    fn reset_regions(&mut self, rows: u16) {
        let full = (0, rows.saturating_sub(1));
        self.primary_scroll_region = full;
        self.alt_scroll_region = full;
    }

    fn reset_all(&mut self, rows: u16) {
        self.state = VtParseState::Ground;
        self.len = 0;
        self.overflow = false;
        self.in_alt = false;
        self.reset_regions(rows);
    }

    fn scroll_region(&self, in_alt: bool) -> (u16, u16) {
        if in_alt {
            self.alt_scroll_region
        } else {
            self.primary_scroll_region
        }
    }

    fn observe(&mut self, data: &[u8], rows: u16, cursor_shape: &mut CursorShape) {
        // Fast path: plain UTF-8 stdout at ground with no 7-bit ESC (`libghostty-vt` decodes
        // `0x80..=0x9F` at ground as UTF-8, never as 8-bit C1 controls).
        if self.state == VtParseState::Ground && !data.contains(&0x1b) {
            return;
        }

        for &b in data {
            match self.state {
                VtParseState::Ground => {
                    if b == 0x1b {
                        self.state = VtParseState::Escape;
                    }
                }
                VtParseState::Escape => match b {
                    b'[' => {
                        self.len = 0;
                        self.overflow = false;
                        self.state = VtParseState::Csi;
                    }
                    b']' | b'P' | b'_' | b'X' | b'^' => self.state = VtParseState::String,
                    b'c' => {
                        *cursor_shape = CursorShape::Block;
                        self.reset_all(rows);
                    }
                    0x1b => {}
                    _ => self.state = VtParseState::Ground,
                },
                VtParseState::String => match b {
                    0x07 | 0x18 | 0x1a | 0x9c => self.state = VtParseState::Ground,
                    0x1b => self.state = VtParseState::StringEsc,
                    _ => {}
                },
                VtParseState::StringEsc => match b {
                    b'\\' | 0x18 | 0x1a => self.state = VtParseState::Ground,
                    0x1b => {}
                    _ => self.state = VtParseState::String,
                },
                VtParseState::Csi => match b {
                    0x18 | 0x1a => self.state = VtParseState::Ground,
                    0x1b => self.state = VtParseState::Escape,
                    0x40..=0x7e => {
                        if !self.overflow {
                            self.dispatch_csi(b, rows, cursor_shape);
                        }
                        self.state = VtParseState::Ground;
                    }
                    _ => {
                        if self.len < self.buf.len() {
                            self.buf[self.len] = b;
                            self.len += 1;
                        } else {
                            self.overflow = true;
                        }
                    }
                },
            }
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8, rows: u16, cursor_shape: &mut CursorShape) {
        let body = &self.buf[..self.len];
        match final_byte {
            // DECSCUSR: `CSI Ps SP q`
            b'q' => {
                if let Some(params) = body.strip_suffix(b" ") {
                    if params.iter().all(u8::is_ascii_digit) {
                        let code = if params.is_empty() {
                            0u32
                        } else {
                            parse_u32(params).unwrap_or(u32::MAX)
                        };
                        match code {
                            0..=2 => *cursor_shape = CursorShape::Block,
                            3 | 4 => *cursor_shape = CursorShape::Underline,
                            5 | 6 => *cursor_shape = CursorShape::Beam,
                            _ => {}
                        }
                    }
                }
            }
            // DECSTBM: `CSI Pt ; Pb r`
            b'r' => {
                if body.iter().all(|&c| c.is_ascii_digit() || c == b';') {
                    let mut parts = body.split(|&c| c == b';');
                    let top_raw = parts.next().unwrap_or(&[]);
                    let bot_raw = parts.next().unwrap_or(&[]);
                    if parts.next().is_none() {
                        let top_1 = if top_raw.is_empty() {
                            1u16
                        } else {
                            parse_u16(top_raw).unwrap_or(0)
                        };
                        let bot_1 = if bot_raw.is_empty() {
                            rows
                        } else {
                            parse_u16(bot_raw).unwrap_or(0).min(rows)
                        };
                        let top_clamped = top_1.max(1);
                        let bot_clamped = if bot_1 == 0 { rows } else { bot_1 };
                        if top_clamped < bot_clamped && bot_clamped <= rows {
                            let region = (top_clamped - 1, bot_clamped - 1);
                            if self.in_alt {
                                self.alt_scroll_region = region;
                            } else {
                                self.primary_scroll_region = region;
                            }
                        }
                    }
                }
            }
            // DECSTR: `CSI ! p`
            b'p' if body == b"!" => {
                *cursor_shape = CursorShape::Block;
                let full = (0, rows.saturating_sub(1));
                if self.in_alt {
                    self.alt_scroll_region = full;
                } else {
                    self.primary_scroll_region = full;
                }
            }
            // Track alt screen enter/exit (`?1049h/l`, `?1047h/l`, `?47h/l`) for scroll region split.
            b'h' | b'l' => {
                if let Some(params) = body.strip_prefix(b"?") {
                    for part in params.split(|&c| c == b';') {
                        if matches!(part, b"47" | b"1047" | b"1049") {
                            let entering = final_byte == b'h';
                            self.in_alt = entering;
                            if entering {
                                self.alt_scroll_region = (0, rows.saturating_sub(1));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_u32(bytes: &[u8]) -> Option<u32> {
    let mut acc = 0u32;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}

fn parse_u16(bytes: &[u8]) -> Option<u16> {
    u16::try_from(parse_u32(bytes)?).ok()
}

#[derive(Default)]
struct RowVisitScratch {
    stack_cps: [u32; 16],
    heap_cps: Vec<u32>,
    zw_buf: Vec<char>,
    uri_buf: Vec<u8>,
}

/// Safe `Send + !Sync` RAII terminal emulator handle backed by static `libghostty-vt` v1.1.0.
pub struct GhosttyTerminal {
    raw: sys::GhosttyTerminal,
    callbacks: NonNull<CallbackState>,
    render_state: GhosttyRenderState,
    render_state_dirty: bool,
    render_state_synced_gen: Option<u64>,
    palette: VtPalette,
    scrollback_max_bytes: usize,
    generation: u64,
    last_damage_generation: Option<u64>,
    force_full_damage: bool,
    csi_observer: CsiObserver,
    primary_scrollback_len: usize,
    primary_resident_bytes: usize,
    #[cfg(test)]
    live_palette_fetches: std::cell::Cell<usize>,
    _not_send_sync: PhantomData<*mut ()>,
}

// SAFETY: `GhosttyTerminal` exclusively owns its heap-allocated C handle, `CallbackState` box,
// and `render_state`, with zero thread-local state. Every C back-pointer wrapper
// (`Selection<'a>`, `KittyGraphics<'a>`, `TerminalSearch<'a>`) borrows `self` by lifetime so
// `GhosttyTerminal` cannot move across threads or drop while any handle exists. `!Sync` is
// preserved via `PhantomData<*mut ()>` so concurrent unserialized access remains forbidden.
unsafe impl Send for GhosttyTerminal {}

impl GhosttyTerminal {
    /// Creates a new `80x24` terminal with `4 MiB` scrollback cap and sandboxed Kitty graphics.
    pub fn default_80x24() -> Result<Self, VtError> {
        Self::new(80, 24)
    }

    /// Creates a new terminal with dimensions `cols x rows` (`cols > 0`, `rows > 0`).
    pub fn new(cols: u16, rows: u16) -> Result<Self, VtError> {
        if cols == 0 || rows == 0 {
            return Err(VtError::InvalidDimensions { cols, rows });
        }

        let mut raw: sys::GhosttyTerminal = ptr::null_mut();
        // SAFETY: NULL selects Ghostty's default allocator; out-pointer is valid.
        check_result(unsafe { sys::ghostty_terminal_new(ptr::null(), &mut raw, cols, rows) })?;

        let render_state = match GhosttyRenderState::new() {
            Ok(rs) => rs,
            Err(err) => {
                // SAFETY: Free newly created terminal on error.
                unsafe { sys::ghostty_terminal_free(raw) };
                return Err(err);
            }
        };

        // Allocate callback state as raw pointer (never held as `Box` across C FFI calls).
        let cb_ptr = Box::into_raw(Box::new(CallbackState::new(cols, rows)));
        let Some(callbacks) = NonNull::new(cb_ptr) else {
            // SAFETY: Free terminal if allocation pointer were null.
            unsafe { sys::ghostty_terminal_free(raw) };
            return Err(VtError::OutOfMemory);
        };

        let mut term = Self {
            raw,
            callbacks,
            render_state,
            render_state_dirty: false,
            render_state_synced_gen: None,
            palette: VtPalette::default(),
            scrollback_max_bytes: DEFAULT_SCROLLBACK_MAX_BYTES,
            generation: 0,
            last_damage_generation: None,
            force_full_damage: true,
            csi_observer: CsiObserver::new(rows),
            primary_scrollback_len: 0,
            primary_resident_bytes: 0,
            #[cfg(test)]
            live_palette_fetches: std::cell::Cell::new(0),
            _not_send_sync: PhantomData,
        };

        term.install_options()?;
        term.apply_palette_to_c(term.palette)?;
        // Set initial cell pixel geometry so Kitty graphics and XTWINOPS size reports work out of the box.
        // SAFETY: `term.raw` is live; dimensions are validated non-zero.
        check_result(unsafe {
            sys::ghostty_terminal_resize(
                term.raw,
                cols,
                rows,
                DEFAULT_CELL_WIDTH_PX,
                DEFAULT_CELL_HEIGHT_PX,
            )
        })?;
        Ok(term)
    }

    fn cb(&self) -> &CallbackState {
        // SAFETY: `self.callbacks` is owned by `self` and no C FFI call is executing during `&self`.
        unsafe { self.callbacks.as_ref() }
    }

    fn cb_mut(&mut self) -> &mut CallbackState {
        // SAFETY: `self.callbacks` is exclusively owned by `&mut self` outside C FFI calls.
        unsafe { self.callbacks.as_mut() }
    }

    fn install_options(&mut self) -> Result<(), VtError> {
        let userdata_ptr = self.callbacks.as_ptr().cast::<c_void>();
        let scrollback_cap = self.scrollback_max_bytes;
        let unknown_max = MAX_OSC_PAYLOAD_BYTES;

        let callbacks: [(sys::GhosttyTerminalOption, *const c_void); 15] = [
            (
                sys::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                (cb_write_pty as sys::GhosttyTerminalWritePtyFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_BELL,
                (cb_bell as sys::GhosttyTerminalBellFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
                (cb_title_changed as sys::GhosttyTerminalTitleChangedFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
                (cb_pwd_changed as sys::GhosttyTerminalPwdChangedFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_SIZE,
                (cb_size as sys::GhosttyTerminalSizeFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_UNKNOWN_SEQUENCE,
                (cb_unknown_sequence as sys::GhosttyTerminalUnknownSequenceFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                (cb_clipboard_write as sys::GhosttyTerminalClipboardWriteFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_READ,
                (cb_clipboard_read as sys::GhosttyTerminalClipboardReadFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                (cb_desktop_notification as sys::GhosttyTerminalDesktopNotificationFn)
                    as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
                (cb_progress_report as sys::GhosttyTerminalProgressReportFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS,
                (cb_program_status as sys::GhosttyTerminalProgramStatusFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT,
                (cb_semantic_prompt as sys::GhosttyTerminalSemanticPromptFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                (cb_render_hold as sys::GhosttyTerminalRenderHoldFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_RESET,
                (cb_reset as sys::GhosttyTerminalResetFn) as *const c_void,
            ),
            (
                sys::GHOSTTY_TERMINAL_OPT_RESIZE_WINDOW,
                (cb_resize_window as sys::GhosttyTerminalResizeWindowFn) as *const c_void,
            ),
        ];

        // SAFETY: `userdata_ptr` is a `NonNull<CallbackState>` allocated with `Box::into_raw`
        // that stays at a stable address until `Drop` clears `USERDATA` and frees `self.raw`.
        unsafe {
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_USERDATA,
                userdata_ptr,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&raw const scrollback_cap).cast::<c_void>(),
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_UNKNOWN_MAX_BYTES,
                (&raw const unknown_max).cast::<c_void>(),
            ))?;
            for (opt, fn_ptr) in callbacks {
                check_result(sys::ghostty_terminal_set(self.raw, opt, fn_ptr))?;
            }

            // Enforce Kitty graphics sandbox fail-closed (accept only SUCCESS or UNSUPPORTED).
            let off = false;
            for (opt, val) in [
                (
                    sys::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,
                    (&raw const off).cast::<c_void>(),
                ),
                (
                    sys::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE,
                    ptr::null(),
                ),
                (
                    sys::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM,
                    (&raw const off).cast::<c_void>(),
                ),
            ] {
                let rc = sys::ghostty_terminal_set(self.raw, opt, val);
                if rc != sys::GHOSTTY_SUCCESS && rc != sys::GHOSTTY_UNSUPPORTED {
                    return Err(VtError::from_code(rc));
                }
            }
        }

        Ok(())
    }

    pub(crate) fn raw(&self) -> sys::GhosttyTerminal {
        self.raw
    }

    pub(crate) fn bump_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    #[must_use]
    pub fn cols(&self) -> u16 {
        self.cb().cols
    }

    #[must_use]
    pub fn rows(&self) -> u16 {
        self.cb().rows
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the active screen's inclusive 0-based `(top, bottom)` scroll region (`DECSTBM`).
    #[must_use]
    pub fn scroll_region(&self) -> (u16, u16) {
        self.csi_observer.scroll_region(self.in_alt())
    }

    /// Resizes the terminal grid using the current cell pixel geometry.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), VtError> {
        let cell_w = self.cb().cell_width_px;
        let cell_h = self.cb().cell_height_px;
        self.resize_with_cell_px(cols, rows, cell_w, cell_h)
    }

    /// Resizes the terminal grid and updates cell pixel dimensions (for Kitty graphics & XTWINOPS).
    pub fn resize_with_cell_px(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<(), VtError> {
        if cols == 0 || rows == 0 {
            return Err(VtError::InvalidDimensions { cols, rows });
        }
        let cell_w = cell_width_px.max(1);
        let cell_h = cell_height_px.max(1);

        let prev = {
            let cb = self.cb_mut();
            let prev = (cb.cols, cb.rows, cb.cell_width_px, cb.cell_height_px);
            cb.cols = cols;
            cb.rows = rows;
            cb.cell_width_px = cell_w;
            cb.cell_height_px = cell_h;
            prev
        };

        // SAFETY: `self.raw` is live, dimensions are validated non-zero, and no `CallbackState`
        // reference is held across the FFI call.
        let rc = unsafe { sys::ghostty_terminal_resize(self.raw, cols, rows, cell_w, cell_h) };
        if let Err(err) = check_result(rc) {
            let cb = self.cb_mut();
            (cb.cols, cb.rows, cb.cell_width_px, cb.cell_height_px) = prev;
            return Err(err);
        }

        self.csi_observer.reset_regions(rows);
        self.refresh_primary_scrollback_stats();
        self.force_full_damage = true;
        self.bump_generation();
        Ok(())
    }

    /// Drains any pending events emitted outside `feed_bytes` (e.g. DEC mode `2048` in-band size
    /// report emitted during [`Self::resize`]).
    pub fn drain_pending_events(&mut self, out_events: &mut Vec<VtEvent>) {
        out_events.append(&mut self.cb_mut().pending_events);
    }

    /// Performs a full terminal reset (RIS), clearing screen, scrollback, modes, title, and CWD.
    pub fn reset(&mut self) {
        // SAFETY: `self.raw` is live; no `CallbackState` reference held across FFI.
        unsafe { sys::ghostty_terminal_reset(self.raw) };
        let rows = self.cb().rows;
        {
            let cb = self.cb_mut();
            cb.title = None;
            cb.cwd = None;
            cb.cwd_host.clear();
            cb.osc_agent_signal = None;
            cb.last_program_status = None;
            cb.last_progress = None;
            cb.last_session_resume = None;
            cb.sync_hold_started_ms = None;
            cb.cursor_shape = CursorShape::Block;
            cb.pending_events.clear();
        }
        self.csi_observer.reset_all(rows);
        self.refresh_primary_scrollback_stats();
        self.force_full_damage = true;
        self.bump_generation();
    }

    /// Feeds raw PTY bytes into the terminal at `now_ms = 0` (convenience wrapper).
    pub fn feed_bytes(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>) {
        self.feed_bytes_at(data, mode, 0, out_events);
    }

    /// Feeds raw PTY bytes with an explicit deterministic caller timestamp `now_ms`.
    ///
    /// - [`FeedMode::Live`]: emits query replies (`PtyWrite`), `Bell`, `ClipboardStore`,
    ///   `DesktopNotification`, and `ResizeWindow`.
    /// - [`FeedMode::Replay`]: updates grid, title, CWD, modes, and agent status while suppressing
    ///   all outbound PTY replies, BEL, clipboard writes, notifications, and resize requests.
    pub fn feed_bytes_at(
        &mut self,
        data: &[u8],
        mode: FeedMode,
        now_ms: u64,
        out_events: &mut Vec<VtEvent>,
    ) {
        let replay = matches!(mode, FeedMode::Replay);
        if !replay {
            let _ = self.flush_expired_sync_update(now_ms, DEFAULT_SYNC_UPDATE_TIMEOUT_MS);
        }
        if data.is_empty() {
            out_events.append(&mut self.cb_mut().pending_events);
            return;
        }

        let (mut shape, rows) = {
            let cb = self.cb_mut();
            cb.replay_mode = replay;
            cb.current_now_ms = now_ms;
            (cb.cursor_shape, cb.rows)
        };
        self.csi_observer.observe(data, rows, &mut shape);
        self.cb_mut().cursor_shape = shape;

        // SAFETY: `self.raw` is live; `data` is valid for `data.len()` bytes; no `CallbackState`
        // reference is held across FFI; callbacks never re-enter `ghostty_terminal_vt_write`.
        unsafe { sys::ghostty_terminal_vt_write(self.raw, data.as_ptr(), data.len()) };

        if replay && self.is_synchronized_update_active() {
            self.clear_sync_mode();
        }

        {
            let cb = self.cb_mut();
            out_events.append(&mut cb.pending_events);
            cb.replay_mode = false;
        }

        self.refresh_primary_scrollback_stats();
        if !self.is_synchronized_update_active() {
            self.bump_generation();
        }
    }

    /// Returns whether DEC mode 2026 synchronized output hold is currently active.
    #[must_use]
    pub fn is_synchronized_update_active(&self) -> bool {
        self.cb().sync_hold_started_ms.is_some()
            || self.get_mode(sys::GHOSTTY_MODE_SYNCHRONIZED_OUTPUT)
    }

    /// Flushes a held DEC 2026 synchronized update if `now_ms - started_ms >= timeout_ms`.
    pub fn flush_expired_sync_update(&mut self, now_ms: u64, timeout_ms: u64) -> bool {
        let Some(started_ms) = self.cb().sync_hold_started_ms else {
            return false;
        };
        if now_ms.saturating_sub(started_ms) >= timeout_ms {
            self.force_flush_sync_update();
            return true;
        }
        false
    }

    /// Unconditionally ends any active DEC 2026 synchronized update hold.
    pub fn force_flush_sync_update(&mut self) {
        if self.is_synchronized_update_active() {
            self.clear_sync_mode();
            self.force_full_damage = true;
            self.bump_generation();
        }
    }

    fn clear_sync_mode(&mut self) {
        self.cb_mut().sync_hold_started_ms = None;
        let cfg = sys::GhosttyTerminalModeConfig {
            mode: sys::GHOSTTY_MODE_SYNCHRONIZED_OUTPUT,
            value: false,
        };
        // SAFETY: `GHOSTTY_TERMINAL_OPT_MODE` expects `*const GhosttyTerminalModeConfig`.
        let _ = unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_MODE,
                (&raw const cfg).cast::<c_void>(),
            )
        };
    }

    /// Returns all active terminal modes mapped onto OwO's [`TermModes`] bitflags.
    #[must_use]
    pub fn modes(&self) -> TermModes {
        let mut out = TermModes::empty();
        let mode_map = [
            (sys::GHOSTTY_MODE_CURSOR_KEYS, TermModes::APP_CURSOR),
            (sys::GHOSTTY_MODE_KEYPAD_KEYS, TermModes::APP_KEYPAD),
            (sys::GHOSTTY_MODE_CURSOR_VISIBLE, TermModes::SHOW_CURSOR),
            (
                sys::GHOSTTY_MODE_BRACKETED_PASTE,
                TermModes::BRACKETED_PASTE,
            ),
            (sys::GHOSTTY_MODE_FOCUS_EVENT, TermModes::FOCUS_IN_OUT),
            (
                sys::GHOSTTY_MODE_MOUSE_EVENT_NORMAL,
                TermModes::MOUSE_REPORT_CLICK,
            ),
            (
                sys::GHOSTTY_MODE_MOUSE_EVENT_X10,
                TermModes::MOUSE_REPORT_CLICK,
            ),
            (sys::GHOSTTY_MODE_MOUSE_EVENT_BUTTON, TermModes::MOUSE_DRAG),
            (sys::GHOSTTY_MODE_MOUSE_EVENT_ANY, TermModes::MOUSE_MOTION),
            (sys::GHOSTTY_MODE_MOUSE_FORMAT_SGR, TermModes::SGR_MOUSE),
            (
                sys::GHOSTTY_MODE_MOUSE_ALTERNATE_SCROLL,
                TermModes::ALTERNATE_SCROLL,
            ),
            (sys::GHOSTTY_MODE_WRAPAROUND, TermModes::LINE_WRAP),
            (sys::GHOSTTY_MODE_ORIGIN, TermModes::ORIGIN),
            (sys::GHOSTTY_MODE_INSERT, TermModes::INSERT),
            (
                sys::GHOSTTY_MODE_SYNCHRONIZED_OUTPUT,
                TermModes::SYNCHRONIZED_OUTPUT,
            ),
            (
                sys::GHOSTTY_MODE_GRAPHEME_CLUSTER,
                TermModes::GRAPHEME_CLUSTER,
            ),
        ];
        for (raw_mode, flag) in mode_map {
            if self.get_mode(raw_mode) {
                out |= flag;
            }
        }
        if self.in_alt() {
            out |= TermModes::ALT_SCREEN;
        }

        let kitty = self.kitty_keyboard_flags();
        if (kitty & sys::GHOSTTY_KITTY_KEY_DISAMBIGUATE) != 0 {
            out |= TermModes::DISAMBIGUATE_ESC_CODES;
        }
        if (kitty & sys::GHOSTTY_KITTY_KEY_REPORT_EVENTS) != 0 {
            out |= TermModes::REPORT_EVENT_TYPES;
        }
        if (kitty & sys::GHOSTTY_KITTY_KEY_REPORT_ALTERNATES) != 0 {
            out |= TermModes::REPORT_ALTERNATE_KEYS;
        }
        if (kitty & sys::GHOSTTY_KITTY_KEY_REPORT_ALL) != 0 {
            out |= TermModes::REPORT_ALL_KEYS_AS_ESC;
        }
        if (kitty & sys::GHOSTTY_KITTY_KEY_REPORT_ASSOCIATED) != 0 {
            out |= TermModes::REPORT_ASSOCIATED_TEXT;
        }
        out
    }

    #[must_use]
    pub fn kitty_keyboard_flags(&self) -> u8 {
        self.get_val::<sys::GhosttyKittyKeyFlags>(sys::GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn modify_other_keys_state_2(&self) -> bool {
        self.get_val::<bool>(sys::GHOSTTY_TERMINAL_DATA_MODIFY_OTHER_KEYS_STATE_2)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn cursor_at_prompt(&self) -> bool {
        self.get_val::<bool>(sys::GHOSTTY_TERMINAL_DATA_CURSOR_AT_PROMPT)
            .unwrap_or(false)
    }

    /// Returns the current cursor snapshot (position, visibility, DECSCUSR shape, wide-cell flag).
    #[must_use]
    pub fn cursor(&self) -> CursorState {
        let cb = self.cb();
        let col = self
            .get_val::<u16>(sys::GHOSTTY_TERMINAL_DATA_CURSOR_X)
            .unwrap_or(0)
            .min(cb.cols.saturating_sub(1));
        let row = self
            .get_val::<u16>(sys::GHOSTTY_TERMINAL_DATA_CURSOR_Y)
            .unwrap_or(0)
            .min(cb.rows.saturating_sub(1));
        let visible = self
            .get_val::<bool>(sys::GHOSTTY_TERMINAL_DATA_CURSOR_VISIBLE)
            .unwrap_or(true);
        let shape = cb.cursor_shape;
        let wide = self.is_active_cell_wide(col, row);
        let blinking = self.get_mode(sys::GHOSTTY_MODE_CURSOR_BLINKING);
        CursorState {
            row,
            col,
            shape,
            visible: visible && shape != CursorShape::Hidden,
            wide,
            blinking,
        }
    }

    /// Lines scrolled back from the bottom (`0` when pinned to live active area).
    #[must_use]
    pub fn scroll_offset(&self) -> usize {
        if self.in_alt() {
            return 0;
        }
        let sb = self.scrollbar();
        sb.total.saturating_sub(sb.len).saturating_sub(sb.offset) as usize
    }

    /// Number of retained scrollback history lines on the primary screen.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        if self.in_alt() {
            self.primary_scrollback_len
        } else {
            self.get_val::<usize>(sys::GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS)
                .unwrap_or(0)
        }
    }

    /// Scrollback byte usage (`0` when no scrollback lines are retained, matching Seam 1 contract).
    ///
    /// For total Ghostty primary page resident memory (including the active screen page), see
    /// [`Self::primary_resident_bytes`].
    #[must_use]
    pub fn scrollback_bytes(&self) -> usize {
        if self.scrollback_len() == 0 {
            0
        } else {
            self.primary_resident_bytes
        }
    }

    /// Total resident byte footprint of primary screen pages (bounded by `4 MiB` + ~1 page granularity).
    #[must_use]
    pub fn primary_resident_bytes(&self) -> usize {
        self.primary_resident_bytes
    }

    /// Configured scrollback byte ceiling (defaults to `4 MiB`).
    #[must_use]
    pub fn scrollback_max_bytes(&self) -> usize {
        self.scrollback_max_bytes
    }

    /// Updates the scrollback memory ceiling in bytes and trims existing history if smaller.
    pub fn set_scrollback_max_bytes(&mut self, max_bytes: usize) -> Result<(), VtError> {
        // SAFETY: `GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES` expects `*const size_t`.
        check_result(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&raw const max_bytes).cast::<c_void>(),
            )
        })?;
        self.scrollback_max_bytes = max_bytes;
        self.refresh_primary_scrollback_stats();
        Ok(())
    }

    /// Scrolls the viewport by `delta` lines using OwO Seam 1 sign convention:
    /// positive `delta` scrolls UP into history, negative `delta` scrolls DOWN toward live bottom.
    pub fn scroll_lines(&mut self, delta: isize) {
        if self.in_alt() || delta == 0 {
            return;
        }
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
            value: sys::GhosttyTerminalScrollViewportValue {
                delta: delta.saturating_neg(),
            },
        };
        self.scroll_viewport(behavior);
    }

    /// Pins the viewport back to the bottom (live active area).
    pub fn scroll_to_bottom(&mut self) {
        if self.scroll_offset() == 0 {
            return;
        }
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM,
            value: sys::GhosttyTerminalScrollViewportValue { delta: 0 },
        };
        self.scroll_viewport(behavior);
    }

    /// Jumps across semantic `OSC 133` prompt marks (negative = previous prompt, positive = next prompt).
    pub fn scroll_prompts(&mut self, delta_prompts: isize) {
        if self.in_alt() || delta_prompts == 0 {
            return;
        }
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA_PROMPT,
            value: sys::GhosttyTerminalScrollViewportValue {
                delta_prompt: delta_prompts,
            },
        };
        self.scroll_viewport(behavior);
    }

    fn scroll_viewport(&mut self, behavior: sys::GhosttyTerminalScrollViewport) {
        let prev = self.scroll_offset();
        // SAFETY: `self.raw` is live; `behavior` is initialized for its tag.
        let _ = unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) };
        if self.scroll_offset() != prev {
            self.bump_generation();
        }
    }

    /// Erases retained scrollback history while keeping the active screen intact.
    ///
    /// Parser-state-safe: toggles `GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES` to `0` and restores
    /// the configured cap without injecting escape bytes into an in-flight VT stream.
    pub fn clear_scrollback(&mut self) -> Result<(), VtError> {
        if self.in_alt() {
            return Ok(());
        }
        let zero = 0usize;
        let restore = self.scrollback_max_bytes;
        // SAFETY: `SCROLLBACK_MAX_BYTES` expects `*const size_t`.
        unsafe {
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&raw const zero).cast::<c_void>(),
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&raw const restore).cast::<c_void>(),
            ))?;
        }
        self.scroll_to_bottom();
        self.refresh_primary_scrollback_stats();
        self.force_full_damage = true;
        self.bump_generation();
        Ok(())
    }

    /// Clears scrollback, resets `DECOM`/`DECSTBM`, erases the active screen, and homes the cursor
    /// to `(0, 0)` (matching Seam 1 `TerminalVt::clear_scrollback` / `Cmd+K` clear).
    ///
    /// Parser-state-safe: checks `GHOSTTY_TERMINAL_DATA_VT_GROUND` and cancels any unfinished
    /// control sequence with `CAN` (`0x18`) under `replay_mode = true` before resetting margins
    /// and erasing the display.
    pub fn clear_screen_and_scrollback(&mut self) -> Result<(), VtError> {
        if self.in_alt() {
            return Ok(());
        }
        self.force_flush_sync_update();
        if self.in_alt() {
            return Ok(());
        }
        let at_ground = self
            .get_val::<bool>(sys::GHOSTTY_TERMINAL_DATA_VT_GROUND)
            .unwrap_or(true);
        let (prev_replay, rows) = {
            let cb = self.cb_mut();
            let prev = cb.replay_mode;
            cb.replay_mode = true;
            (prev, cb.rows)
        };

        // End any open OSC 133 prompt/input state, disable DECLRMM (`?69l`), and scroll active
        // rows into scrollback before clearing scrollback so stale `row.semantic_prompt` flags
        // never linger after Cmd+Opt+K.
        let prefix = if at_ground { "" } else { "\x18" };
        let clear_seq =
            format!("{prefix}\x1b[?6l\x1b[?69l\x1b[r\x1b]133;D\x07\x1b[{rows}S\x1b[2J\x1b[H");
        // SAFETY: `self.raw` is live; no `CallbackState` ref held across FFI; `replay_mode` suppresses side effects.
        unsafe {
            sys::ghostty_terminal_vt_write(self.raw, clear_seq.as_ptr(), clear_seq.len())
        };

        {
            let cb = self.cb_mut();
            cb.replay_mode = prev_replay;
            cb.pending_events.clear();
        }
        let clear_res = self.clear_scrollback();
        self.csi_observer.state = VtParseState::Ground;
        self.csi_observer.primary_scroll_region = (0, rows.saturating_sub(1));
        self.refresh_primary_scrollback_stats();
        self.force_full_damage = true;
        self.bump_generation();
        clear_res
    }

    /// Updates the default foreground, background, cursor, and 16-color ANSI palette (also used
    /// by Ghostty when answering `OSC 10/11/12/4` color queries).
    pub fn set_palette(&mut self, palette: VtPalette) -> Result<(), VtError> {
        if self.palette == palette {
            return Ok(());
        }
        self.apply_palette_to_c(palette)?;
        self.palette = palette;
        self.force_full_damage = true;
        self.bump_generation();
        Ok(())
    }

    #[must_use]
    pub fn palette(&self) -> VtPalette {
        self.palette
    }

    fn apply_palette_to_c(&mut self, palette: VtPalette) -> Result<(), VtError> {
        let fg = palette.fg.to_raw();
        let bg = palette.bg.to_raw();
        let cursor = palette.cursor.to_raw();
        let full_256: [sys::GhosttyColorRgb; 256] = std::array::from_fn(|i| {
            if i < 16 {
                palette.ansi[i].to_raw()
            } else {
                resolve_xterm_256_color(i as u8).to_raw()
            }
        });
        // SAFETY: Each option matches the exact pointer type in `<ghostty/vt/terminal.h>`.
        unsafe {
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                (&raw const fg).cast::<c_void>(),
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                (&raw const bg).cast::<c_void>(),
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                (&raw const cursor).cast::<c_void>(),
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                full_256.as_ptr().cast::<c_void>(),
            ))?;
        }
        Ok(())
    }

    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.cb().title.as_deref()
    }

    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.cb().cwd.as_deref()
    }

    #[must_use]
    pub fn cwd_host(&self) -> &str {
        &self.cb().cwd_host
    }

    #[must_use]
    pub fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
        self.cb().osc_agent_signal
    }

    #[must_use]
    pub fn last_program_status(&self) -> Option<&ProgramStatus> {
        self.cb().last_program_status.as_ref()
    }

    #[must_use]
    pub fn last_progress(&self) -> Option<ProgressReport> {
        self.cb().last_progress
    }

    #[must_use]
    pub fn last_session_resume(&self) -> Option<&SessionResume> {
        self.cb().last_session_resume.as_ref()
    }

    #[must_use]
    pub fn bell_count(&self) -> u64 {
        self.cb().bell_count
    }

    /// Borrows this terminal's single owned [`GhosttyRenderState`] snapshot handle.
    #[must_use]
    pub fn render_state(&self) -> &GhosttyRenderState {
        &self.render_state
    }

    /// Returns the [`Self::generation`] at which [`Self::render_state`] was last synchronized.
    #[must_use]
    pub fn render_state_synced_generation(&self) -> Option<u64> {
        self.render_state_synced_gen
    }

    /// Forces the next [`Self::sync_render_state`] or [`Self::take_damage`] call to refresh the
    /// owned [`GhosttyRenderState`] even when [`Self::generation`] did not change, unless a DEC
    /// 2026 sync hold is active.
    pub fn invalidate_render_state(&mut self) {
        if !self.is_synchronized_update_active() {
            self.render_state_synced_gen = None;
            self.last_damage_generation = None;
        }
    }

    /// Marks the entire viewport dirty so the next [`Self::take_damage`] reports [`VtDamage::Full`].
    pub fn mark_full_damage(&mut self) {
        self.force_full_damage = true;
    }

    /// Refreshes the owned [`GhosttyRenderState`] from `self` while respecting DEC 2026 sync
    /// holds and preserving accumulated per-row dirty flags until [`Self::take_damage`].
    ///
    /// Returns `true` when [`Self::render_state`] is synced to [`Self::generation`].
    pub fn sync_render_state(&mut self) -> bool {
        if self.is_synchronized_update_active() {
            return false;
        }
        if self.render_state_synced_gen == Some(self.generation) {
            return true;
        }
        if self.render_state.update_raw(self.raw).is_ok() {
            self.render_state_dirty = true;
            self.render_state_synced_gen = Some(self.generation);
            if let Ok(cur) = self.render_state.cursor() {
                self.cb_mut().cursor_shape = cur.shape;
            }
            true
        } else {
            false
        }
    }

    /// Drains and resets accumulated viewport damage via the single owned [`GhosttyRenderState`].
    ///
    /// While DEC 2026 synchronized output hold is active, returns empty partial damage without
    /// draining Ghostty's dirty bits so dirty rows remain intact once `\x1b[?2026l` arrives.
    pub fn take_damage(&mut self) -> VtDamage {
        if self.is_synchronized_update_active() {
            return VtDamage::Partial(Vec::new());
        }
        if !self.render_state_dirty
            && !self.force_full_damage
            && self.last_damage_generation == Some(self.generation)
            && self.render_state_synced_gen == Some(self.generation)
        {
            return VtDamage::Partial(Vec::new());
        }
        let update_ok = self.sync_render_state();
        let damage = if self.force_full_damage || !update_ok {
            self.force_full_damage = false;
            VtDamage::Full
        } else {
            self.render_state
                .collect_damage()
                .unwrap_or(VtDamage::Full)
        };
        let _ = self.render_state.clean();
        self.render_state_dirty = false;
        self.last_damage_generation = Some(self.generation);
        damage
    }

    /// Single-pass zero-copy visitation of every cell across all 0-based visible rows
    /// (`0..self.rows()`), caching the live 256-color palette and scratch buffers once per pass.
    pub fn visit_visible_rows(&self, f: &mut dyn FnMut(usize, CellView<'_>)) {
        let rows = self.cb().rows;
        if rows == 0 {
            return;
        }
        let live_pal = self.live_palette_256();
        let active_sel = self.active_selection();
        let mut scratch = RowVisitScratch::default();
        for vis_row in 0..rows {
            let vis_row_usize = usize::from(vis_row);
            self.visit_grid_row_with(
                sys::GHOSTTY_POINT_TAG_VIEWPORT,
                u32::from(vis_row),
                &live_pal,
                active_sel.as_ref(),
                &mut scratch,
                &mut |cell| f(vis_row_usize, cell),
            );
        }
    }

    /// Zero-copy visitation of every cell in 0-based visible row `vis_row`.
    pub fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
        if vis_row >= usize::from(self.cb().rows) {
            return;
        }
        let Ok(row_u32) = u32::try_from(vis_row) else {
            return;
        };
        self.visit_grid_row(sys::GHOSTTY_POINT_TAG_VIEWPORT, row_u32, f);
    }

    /// Zero-copy visitation of every cell in absolute row `abs_row` (`0..total_row_count()`).
    pub fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool {
        if abs_row >= self.total_row_count() {
            return false;
        }
        let Ok(row_u32) = u32::try_from(abs_row) else {
            return false;
        };
        let tag = if self.in_alt() {
            sys::GHOSTTY_POINT_TAG_ACTIVE
        } else {
            sys::GHOSTTY_POINT_TAG_SCREEN
        };
        self.visit_grid_row(tag, row_u32, f);
        true
    }

    #[must_use]
    pub fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize> {
        if vis_row >= usize::from(self.cb().rows) {
            return None;
        }
        if self.in_alt() {
            Some(vis_row)
        } else {
            let sb = self.scrollbar();
            Some((sb.offset as usize).saturating_add(vis_row))
        }
    }

    #[must_use]
    pub fn total_row_count(&self) -> usize {
        if self.in_alt() {
            usize::from(self.cb().rows)
        } else {
            self.get_val::<usize>(sys::GHOSTTY_TERMINAL_DATA_TOTAL_ROWS)
                .unwrap_or_else(|| usize::from(self.cb().rows))
        }
    }

    /// Returns the reflow-safe `OSC 133` semantic prompt state for absolute row `abs_row`.
    #[must_use]
    pub fn row_semantic_prompt_at_abs(&self, abs_row: usize) -> RowSemanticPrompt {
        if self.in_alt() || abs_row >= self.total_row_count() {
            return RowSemanticPrompt::None;
        }
        let Ok(row_u32) = u32::try_from(abs_row) else {
            return RowSemanticPrompt::None;
        };
        let mut gref = sys::GhosttyGridRef::default();
        let pt = sys::GhosttyPoint::new(sys::GHOSTTY_POINT_TAG_SCREEN, 0, row_u32);
        // SAFETY: `self.raw` is live; `gref` does not outlive this call.
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt, &mut gref) }
            != sys::GHOSTTY_SUCCESS
        {
            return RowSemanticPrompt::None;
        }
        let mut row: sys::GhosttyRow = 0;
        // SAFETY: `gref` is valid for `self.raw`.
        if unsafe { sys::ghostty_grid_ref_row(&gref, &mut row) } != sys::GHOSTTY_SUCCESS {
            return RowSemanticPrompt::None;
        }
        let mut raw: sys::GhosttyRowSemanticPrompt = sys::GHOSTTY_ROW_SEMANTIC_NONE;
        // SAFETY: `GHOSTTY_ROW_DATA_SEMANTIC_PROMPT` writes `GhosttyRowSemanticPrompt` (`c_int`).
        if unsafe {
            sys::ghostty_row_get(
                row,
                sys::GHOSTTY_ROW_DATA_SEMANTIC_PROMPT,
                (&raw mut raw).cast::<c_void>(),
            )
        } != sys::GHOSTTY_SUCCESS
        {
            return RowSemanticPrompt::None;
        }
        RowSemanticPrompt::from_raw(raw)
    }

    /// Returns the validated OSC-8 hyperlink at absolute row `abs_row` and column `col`.
    ///
    /// ABI note (`<ghostty/vt/grid_ref.h>` v1.1.0): `libghostty-vt` v1.1.0 exposes the hyperlink
    /// URI (`ghostty_grid_ref_hyperlink_uri`) without a separate OSC-8 `id=` getter, so `id`
    /// mirrors `uri`.
    #[must_use]
    pub fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget> {
        if abs_row >= self.total_row_count() || col >= usize::from(self.cb().cols) {
            return None;
        }
        let row_u32 = u32::try_from(abs_row).ok()?;
        let col_u16 = u16::try_from(col).ok()?;
        let tag = if self.in_alt() {
            sys::GHOSTTY_POINT_TAG_ACTIVE
        } else {
            sys::GHOSTTY_POINT_TAG_SCREEN
        };
        let mut gref = sys::GhosttyGridRef::default();
        let pt = sys::GhosttyPoint::new(tag, col_u16, row_u32);
        // SAFETY: `self.raw` is live; `gref` does not outlive this call.
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt, &mut gref) }
            != sys::GHOSTTY_SUCCESS
        {
            return None;
        }
        let mut buf = Vec::new();
        let uri = read_validated_hyperlink(&gref, &mut buf)?.to_owned();
        Some(HyperlinkTarget {
            id: uri.clone(),
            uri,
        })
    }

    /// Returns up to `max_lines` most recent primary scrollback lines (oldest to newest).
    #[must_use]
    pub fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String> {
        if self.in_alt() || max_lines == 0 {
            return Vec::new();
        }
        let sb = self.scrollback_len();
        let count = sb.min(max_lines);
        let start_row = sb.saturating_sub(count);
        let mut out = Vec::with_capacity(count);
        let mut scratch = RowVisitScratch::default();
        for row in start_row..sb {
            if let Ok(row_u32) = u32::try_from(row) {
                out.push(self.format_grid_row_with(
                    sys::GHOSTTY_POINT_TAG_SCREEN,
                    row_u32,
                    None,
                    &mut scratch,
                ));
            }
        }
        out
    }

    /// Returns trimmed text of 0-based active row `row`.
    #[must_use]
    pub fn line_text(&self, row: u16) -> Option<String> {
        if row >= self.cb().rows {
            return None;
        }
        let mut scratch = RowVisitScratch::default();
        Some(self.format_grid_row_with(
            sys::GHOSTTY_POINT_TAG_ACTIVE,
            u32::from(row),
            None,
            &mut scratch,
        ))
    }

    /// Returns active screen lines, preserving trailing spaces up to `cursor().col` on the cursor
    /// row (matching Seam 1 `TerminalVt::visible_lines` contract).
    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        let cur = self.cursor();
        let rows = self.cb().rows;
        let mut out = Vec::with_capacity(usize::from(rows));
        let mut scratch = RowVisitScratch::default();
        for r in 0..rows {
            let min_cursor_col = (r == cur.row).then_some(usize::from(cur.col));
            out.push(self.format_grid_row_with(
                sys::GHOSTTY_POINT_TAG_ACTIVE,
                u32::from(r),
                min_cursor_col,
                &mut scratch,
            ));
        }
        out
    }

    // ---- Selection APIs (`selection.h`) ----

    /// Builds a lifetime-checked linear or rectangular selection between `start` and `end`.
    pub fn select_simple(
        &self,
        start: GridPoint,
        end: GridPoint,
        rectangle: bool,
    ) -> Result<Selection<'_>, VtError> {
        let mut raw_sel = sys::GhosttySelection {
            start: sys::GhosttyGridRef::default(),
            end: sys::GhosttyGridRef::default(),
            rectangle,
        };
        // SAFETY: Resolving grid refs on live `self.raw`; wrapped in `Selection<'_>` bound to `&self`.
        check_result(unsafe {
            sys::ghostty_terminal_grid_ref(self.raw, start.to_raw(), &mut raw_sel.start)
        })?;
        check_result(unsafe {
            sys::ghostty_terminal_grid_ref(self.raw, end.to_raw(), &mut raw_sel.end)
        })?;
        Ok(Selection::new(self, raw_sel))
    }

    /// Derives a word selection at `point` using Ghostty's word boundary rules.
    pub fn select_word(&self, point: GridPoint) -> Result<Option<Selection<'_>>, VtError> {
        let mut gref = sys::GhosttyGridRef::default();
        // SAFETY: `self.raw` is live.
        check_result(unsafe {
            sys::ghostty_terminal_grid_ref(self.raw, point.to_raw(), &mut gref)
        })?;
        let opts = sys::GhosttyTerminalSelectWordOptions {
            size: std::mem::size_of::<sys::GhosttyTerminalSelectWordOptions>(),
            ref_: gref,
            boundary_codepoints: ptr::null(),
            boundary_codepoints_len: 0,
        };
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: Sized struct initialized with exact `size_of`; `gref` is valid for `self.raw`.
        let rc = unsafe { sys::ghostty_terminal_select_word(self.raw, &opts, &mut raw_sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        check_result(rc)?;
        Ok(Some(Selection::new(self, raw_sel)))
    }

    /// Derives a line selection at `point` (optionally bounded by `OSC 133` prompt marks).
    pub fn select_line(
        &self,
        point: GridPoint,
        semantic_prompt_boundary: bool,
    ) -> Result<Option<Selection<'_>>, VtError> {
        let mut gref = sys::GhosttyGridRef::default();
        // SAFETY: `self.raw` is live.
        check_result(unsafe {
            sys::ghostty_terminal_grid_ref(self.raw, point.to_raw(), &mut gref)
        })?;
        let opts = sys::GhosttyTerminalSelectLineOptions {
            size: std::mem::size_of::<sys::GhosttyTerminalSelectLineOptions>(),
            ref_: gref,
            whitespace: ptr::null(),
            whitespace_len: 0,
            semantic_prompt_boundary,
        };
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: Sized struct initialized with exact `size_of`; `gref` is valid for `self.raw`.
        let rc = unsafe { sys::ghostty_terminal_select_line(self.raw, &opts, &mut raw_sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        check_result(rc)?;
        Ok(Some(Selection::new(self, raw_sel)))
    }

    /// Derives a selection covering all selectable terminal content.
    pub fn select_all(&self) -> Result<Option<Selection<'_>>, VtError> {
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: `self.raw` is live.
        let rc = unsafe { sys::ghostty_terminal_select_all(self.raw, &mut raw_sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        check_result(rc)?;
        Ok(Some(Selection::new(self, raw_sel)))
    }

    /// Derives a selection covering the `OSC 133` command output block containing `point`.
    pub fn select_command_output(
        &self,
        point: GridPoint,
    ) -> Result<Option<Selection<'_>>, VtError> {
        let mut gref = sys::GhosttyGridRef::default();
        // SAFETY: `self.raw` is live.
        check_result(unsafe {
            sys::ghostty_terminal_grid_ref(self.raw, point.to_raw(), &mut gref)
        })?;
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: `gref` is valid for `self.raw`.
        let rc = unsafe { sys::ghostty_terminal_select_output(self.raw, &gref, &mut raw_sel) };
        if rc == sys::GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        check_result(rc)?;
        Ok(Some(Selection::new(self, raw_sel)))
    }

    /// Installs an active tracked selection on the terminal from two grid points.
    pub fn set_active_selection(
        &mut self,
        start: GridPoint,
        end: GridPoint,
        rectangle: bool,
    ) -> Result<(), VtError> {
        let mut raw_sel = sys::GhosttySelection {
            start: sys::GhosttyGridRef::default(),
            end: sys::GhosttyGridRef::default(),
            rectangle,
        };
        // SAFETY: Resolving grid refs and immediately installing tracked copy into `self.raw`.
        check_result(unsafe {
            sys::ghostty_terminal_grid_ref(self.raw, start.to_raw(), &mut raw_sel.start)
        })?;
        check_result(unsafe {
            sys::ghostty_terminal_grid_ref(self.raw, end.to_raw(), &mut raw_sel.end)
        })?;
        check_result(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SELECTION,
                (&raw const raw_sel).cast::<c_void>(),
            )
        })?;
        self.bump_generation();
        Ok(())
    }

    /// Clears the terminal's active selection.
    pub fn clear_active_selection(&mut self) {
        // SAFETY: NULL clears the active selection.
        let _ = unsafe {
            sys::ghostty_terminal_set(self.raw, sys::GHOSTTY_TERMINAL_OPT_SELECTION, ptr::null())
        };
        self.bump_generation();
    }

    /// Returns the active selection as a lifetime-checked [`Selection<'_>`], if any.
    #[must_use]
    pub fn active_selection(&self) -> Option<Selection<'_>> {
        let raw_sel: sys::GhosttySelection = self.get_val(sys::GHOSTTY_TERMINAL_DATA_SELECTION)?;
        Some(Selection::new(self, raw_sel))
    }

    // ---- Kitty Graphics APIs (`kitty_graphics.h`) ----

    /// Returns a lifetime-checked view of the active screen's Kitty graphics storage.
    #[must_use]
    pub fn kitty_graphics(&self) -> Option<KittyGraphics<'_>> {
        let mut raw_kg: sys::GhosttyKittyGraphics = ptr::null_mut();
        // SAFETY: Out-pointer matches `GhosttyKittyGraphics*`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&raw mut raw_kg).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS && !raw_kg.is_null() {
            Some(KittyGraphics::new(self, raw_kg))
        } else {
            None
        }
    }

    /// Advances playing Kitty graphics animations to caller-provided deterministic `now_ms`.
    pub fn kitty_graphics_animation_tick(&mut self, now_ms: u64) -> Option<u64> {
        let mut raw_kg: sys::GhosttyKittyGraphics = ptr::null_mut();
        // SAFETY: `&mut self` guarantees no `KittyGraphicsImage<'a>` borrows are alive during mutation.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&raw mut raw_kg).cast::<c_void>(),
            )
        };
        if rc != sys::GHOSTTY_SUCCESS || raw_kg.is_null() {
            return None;
        }
        let mut next_ms = 0u64;
        // SAFETY: `raw_kg` is live and exclusively accessed through `&mut self`.
        let tick_rc =
            unsafe { sys::ghostty_kitty_graphics_animation_tick(raw_kg, now_ms, &mut next_ms) };
        if tick_rc == sys::GHOSTTY_SUCCESS {
            self.bump_generation();
            Some(next_ms)
        } else {
            None
        }
    }

    /// Queries the Kitty graphics host-file/shm medium sandbox posture (must always be sandboxed).
    #[must_use]
    pub fn kitty_graphics_sandbox_status(&self) -> KittySandboxStatus {
        let file_enabled = self
            .get_val::<bool>(sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_FILE)
            .unwrap_or(false);
        let temp_dir = self
            .get_val::<sys::GhosttyString>(sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_TEMP_FILE)
            .unwrap_or_default();
        let shm_enabled = self
            .get_val::<bool>(sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_SHARED_MEM)
            .unwrap_or(false);
        KittySandboxStatus {
            file_medium_enabled: file_enabled,
            temp_file_medium_enabled: temp_dir.len > 0,
            shared_mem_medium_enabled: shm_enabled,
        }
    }

    #[must_use]
    pub fn kitty_graphics_storage_limit(&self) -> u64 {
        self.get_val::<u64>(sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_STORAGE_LIMIT)
            .unwrap_or(0)
    }

    pub fn set_kitty_graphics_storage_limit(&mut self, limit_bytes: u64) -> Result<(), VtError> {
        // SAFETY: Option expects `*const uint64_t`.
        check_result(unsafe {
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
                (&raw const limit_bytes).cast::<c_void>(),
            )
        })
    }

    // ---- Internal helpers ----

    fn get_val<T: Default>(&self, key: sys::GhosttyTerminalData) -> Option<T> {
        let mut val = T::default();
        // SAFETY: Caller matches `T` to `key` per `<ghostty/vt/terminal.h>`.
        let rc =
            unsafe { sys::ghostty_terminal_get(self.raw, key, (&raw mut val).cast::<c_void>()) };
        (rc == sys::GHOSTTY_SUCCESS).then_some(val)
    }

    fn in_alt(&self) -> bool {
        self.get_val::<sys::GhosttyTerminalScreen>(sys::GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN)
            .is_some_and(|s| s == sys::GHOSTTY_TERMINAL_SCREEN_ALTERNATE)
    }

    fn get_mode(&self, mode: sys::GhosttyMode) -> bool {
        let mut cfg = sys::GhosttyTerminalModeConfig { mode, value: false };
        // SAFETY: `GHOSTTY_TERMINAL_DATA_MODE` reads `cfg.mode` and writes `cfg.value`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_MODE,
                (&raw mut cfg).cast::<c_void>(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && cfg.value
    }

    fn scrollbar(&self) -> sys::GhosttyTerminalScrollbar {
        self.get_val(sys::GHOSTTY_TERMINAL_DATA_SCROLLBAR)
            .unwrap_or_default()
    }

    fn live_palette_256(&self) -> [sys::GhosttyColorRgb; 256] {
        #[cfg(test)]
        self.live_palette_fetches
            .set(self.live_palette_fetches.get().saturating_add(1));
        let mut pal = [sys::GhosttyColorRgb::default(); 256];
        // SAFETY: `GHOSTTY_TERMINAL_DATA_COLOR_PALETTE` writes `[GhosttyColorRgb; 256]`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_COLOR_PALETTE,
                pal.as_mut_ptr().cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            pal
        } else {
            std::array::from_fn(|i| {
                if i < 16 {
                    self.palette.ansi[i].to_raw()
                } else {
                    resolve_xterm_256_color(i as u8).to_raw()
                }
            })
        }
    }

    fn refresh_primary_scrollback_stats(&mut self) {
        if !self.in_alt() {
            if let Some(sb_rows) = self.get_val::<usize>(sys::GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS)
            {
                self.primary_scrollback_len = sb_rows;
            }
        }
        let mut mem = sys::GhosttyTerminalMemoryUsage::default();
        // SAFETY: Sized struct initialized with exact `size_of::<GhosttyTerminalMemoryUsage>()`.
        if unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_MEMORY_USAGE,
                (&raw mut mem).cast::<c_void>(),
            )
        } == sys::GHOSTTY_SUCCESS
        {
            self.primary_resident_bytes = mem.primary_resident_bytes as usize;
        }
    }

    fn is_active_cell_wide(&self, col: u16, row: u16) -> bool {
        let mut gref = sys::GhosttyGridRef::default();
        let pt = sys::GhosttyPoint::new(sys::GHOSTTY_POINT_TAG_ACTIVE, col, u32::from(row));
        // SAFETY: `self.raw` is live; `gref` does not escape.
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt, &mut gref) }
            != sys::GHOSTTY_SUCCESS
        {
            return false;
        }
        let mut raw_cell: sys::GhosttyCell = 0;
        // SAFETY: `gref` is valid.
        if unsafe { sys::ghostty_grid_ref_cell(&gref, &mut raw_cell) } != sys::GHOSTTY_SUCCESS {
            return false;
        }
        cell_width_from_raw(raw_cell) == 2
    }

    fn visit_grid_row(
        &self,
        tag: sys::GhosttyPointTag,
        row_y: u32,
        f: &mut dyn FnMut(CellView<'_>),
    ) {
        let live_pal = self.live_palette_256();
        let active_sel = self.active_selection();
        let mut scratch = RowVisitScratch::default();
        self.visit_grid_row_with(tag, row_y, &live_pal, active_sel.as_ref(), &mut scratch, f);
    }

    fn visit_grid_row_with(
        &self,
        tag: sys::GhosttyPointTag,
        row_y: u32,
        live_pal: &[sys::GhosttyColorRgb; 256],
        active_sel: Option<&Selection<'_>>,
        scratch: &mut RowVisitScratch,
        f: &mut dyn FnMut(CellView<'_>),
    ) {
        let cols = usize::from(self.cb().cols);

        let mut row_wrapped = false;
        let mut row_has_hyperlinks = false;
        let mut first_ref = sys::GhosttyGridRef::default();
        let pt0 = sys::GhosttyPoint::new(tag, 0, row_y);
        // SAFETY: `self.raw` is live.
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt0, &mut first_ref) }
            == sys::GHOSTTY_SUCCESS
        {
            let mut raw_row: sys::GhosttyRow = 0;
            // SAFETY: `first_ref` is valid for this call.
            if unsafe { sys::ghostty_grid_ref_row(&first_ref, &mut raw_row) }
                == sys::GHOSTTY_SUCCESS
            {
                // SAFETY: Out-pointers match `bool*`.
                unsafe {
                    let _ = sys::ghostty_row_get(
                        raw_row,
                        sys::GHOSTTY_ROW_DATA_WRAP,
                        (&raw mut row_wrapped).cast::<c_void>(),
                    );
                    let _ = sys::ghostty_row_get(
                        raw_row,
                        sys::GHOSTTY_ROW_DATA_HYPERLINK,
                        (&raw mut row_has_hyperlinks).cast::<c_void>(),
                    );
                }
            }
        } else {
            return;
        }

        for col_idx in 0..cols {
            let col = col_idx as u16;
            let pt = sys::GhosttyPoint::new(tag, col, row_y);
            let mut gref = first_ref;
            let valid = if col_idx == 0 {
                true
            } else {
                // SAFETY: `self.raw` is live; `gref` does not escape the loop body.
                let rc = unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt, &mut gref) };
                rc == sys::GHOSTTY_SUCCESS
            };
            if !valid {
                f(CellView {
                    col,
                    width: 1,
                    ch: ' ',
                    zerowidth: &[],
                    attrs: CellAttrs::default(),
                    resolved_fg: None,
                    resolved_bg: None,
                    hyperlink_uri: None,
                    selected: false,
                });
                continue;
            }

            let mut raw_cell: sys::GhosttyCell = 0;
            let mut style = sys::GhosttyStyle::default();
            // SAFETY: `gref` is valid for this loop iteration.
            unsafe {
                let _ = sys::ghostty_grid_ref_cell(&gref, &mut raw_cell);
                let _ = sys::ghostty_grid_ref_style(&gref, &mut style);
            }

            let width = cell_width_from_raw(raw_cell);
            let soft_wrap = row_wrapped && (col_idx + 1 == cols);
            let attrs = decode_cell_attrs(raw_cell, &style, soft_wrap);

            let resolved_fg = attrs.fg.map(|c| resolve_vt_color(c, live_pal));
            let resolved_bg = attrs.bg.map(|c| resolve_vt_color(c, live_pal));

            let (ch, zw_slice) = read_graphemes_with(
                &mut scratch.stack_cps,
                &mut scratch.heap_cps,
                &mut scratch.zw_buf,
                |ptr, cap, len| {
                    // SAFETY: `gref` is valid; `ptr` holds `cap` `u32` elements.
                    unsafe { sys::ghostty_grid_ref_graphemes(&gref, ptr, cap, len) }
                },
            );

            let hyperlink_uri = if row_has_hyperlinks {
                let mut has_link = false;
                // SAFETY: Out-pointer matches `bool*`.
                let rc = unsafe {
                    sys::ghostty_cell_get(
                        raw_cell,
                        sys::GHOSTTY_CELL_DATA_HAS_HYPERLINK,
                        (&raw mut has_link).cast::<c_void>(),
                    )
                };
                if rc == sys::GHOSTTY_SUCCESS && has_link {
                    read_validated_hyperlink(&gref, &mut scratch.uri_buf)
                } else {
                    None
                }
            } else {
                None
            };

            let selected = active_sel.is_some_and(|sel| {
                let mut inside = false;
                // SAFETY: `sel` and `self.raw` are valid for `&self`.
                let rc = unsafe {
                    sys::ghostty_terminal_selection_contains(self.raw, sel.raw(), pt, &mut inside)
                };
                rc == sys::GHOSTTY_SUCCESS && inside
            });

            f(CellView {
                col,
                width,
                ch,
                zerowidth: zw_slice,
                attrs,
                resolved_fg,
                resolved_bg,
                hyperlink_uri,
                selected,
            });
        }
    }

    fn format_grid_row_with(
        &self,
        tag: sys::GhosttyPointTag,
        row_y: u32,
        preserve_up_to_col: Option<usize>,
        scratch: &mut RowVisitScratch,
    ) -> String {
        let cols = usize::from(self.cb().cols);
        let mut first_ref = sys::GhosttyGridRef::default();
        let pt0 = sys::GhosttyPoint::new(tag, 0, row_y);
        // SAFETY: `self.raw` is live; `first_ref` does not escape this call.
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt0, &mut first_ref) }
            != sys::GHOSTTY_SUCCESS
        {
            return String::new();
        }

        let mut out = String::with_capacity(cols);
        let mut last_non_space_end = 0usize;
        let mut preserve_byte_len = 0usize;

        for col_idx in 0..cols {
            let col = col_idx as u16;
            let mut gref = first_ref;
            let valid = if col_idx == 0 {
                true
            } else {
                let pt = sys::GhosttyPoint::new(tag, col, row_y);
                // SAFETY: `self.raw` is live; `gref` does not escape the loop body.
                let rc = unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt, &mut gref) };
                rc == sys::GHOSTTY_SUCCESS
            };
            if !valid {
                out.push(' ');
                if preserve_up_to_col.is_some_and(|min_col| col_idx < min_col) {
                    preserve_byte_len = out.len();
                }
                continue;
            }

            let mut raw_cell: sys::GhosttyCell = 0;
            // SAFETY: `gref` is valid for this loop iteration.
            let _ = unsafe { sys::ghostty_grid_ref_cell(&gref, &mut raw_cell) };
            let width = cell_width_from_raw(raw_cell);
            if width == 0 {
                continue;
            }

            let (ch, zw_slice) = read_graphemes_with(
                &mut scratch.stack_cps,
                &mut scratch.heap_cps,
                &mut scratch.zw_buf,
                |ptr, cap, len| {
                    // SAFETY: `gref` is valid; `ptr` holds `cap` `u32` elements.
                    unsafe { sys::ghostty_grid_ref_graphemes(&gref, ptr, cap, len) }
                },
            );

            out.push(ch);
            for &z in zw_slice {
                out.push(z);
            }
            if ch != ' ' || !zw_slice.is_empty() {
                last_non_space_end = col_idx.saturating_add(usize::from(width));
            }
            if preserve_up_to_col.is_some_and(|min_col| col_idx < min_col) {
                preserve_byte_len = out.len();
            }
        }

        match preserve_up_to_col {
            Some(min_col) if min_col > last_non_space_end => {
                out.truncate(preserve_byte_len);
            }
            _ => {
                let trimmed_len = out.trim_end().len();
                out.truncate(trimmed_len);
            }
        }
        out
    }
}

impl Drop for GhosttyTerminal {
    fn drop(&mut self) {
        // SAFETY: Clear `USERDATA` and free `GhosttyTerminal` strictly before reclaiming the
        // `NonNull<CallbackState>` allocation created by `Box::into_raw`.
        unsafe {
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_USERDATA,
                ptr::null(),
            );
            sys::ghostty_terminal_free(self.raw);
            drop(Box::from_raw(self.callbacks.as_ptr()));
        }
    }
}

fn resolve_vt_color(color: VtColor, live_palette: &[sys::GhosttyColorRgb; 256]) -> Rgb {
    match color {
        VtColor::Rgb(rgb) => rgb,
        VtColor::Indexed(idx) => Rgb::from_raw(live_palette[usize::from(idx)]),
    }
}

// ---- FFI Callback Trampolines (non-reentrant, panic-trapped) ----

unsafe fn ghostty_string_to_str<'a>(s: sys::GhosttyString) -> &'a str {
    if s.ptr.is_null() || s.len == 0 {
        return "";
    }
    // SAFETY: Borrowed string valid for the callback duration.
    let bytes = unsafe { std::slice::from_raw_parts(s.ptr, s.len) };
    std::str::from_utf8(bytes).unwrap_or("")
}

unsafe fn with_state(userdata: *mut c_void, f: impl FnOnce(&mut CallbackState)) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` is the `NonNull<CallbackState>` pointer owned by `GhosttyTerminal`,
    // with no Rust references alive across the synchronous C FFI call.
    let state = unsafe { &mut *userdata.cast::<CallbackState>() };
    let _ = catch_unwind(AssertUnwindSafe(|| f(state)));
}

unsafe extern "C" fn cb_write_pty(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if data.is_null() || len == 0 {
        return;
    }
    // SAFETY: `data` is valid for `len` bytes during this callback; `userdata` is `CallbackState`.
    unsafe {
        with_state(userdata, |state| {
            if state.replay_mode {
                return;
            }
            let bytes = std::slice::from_raw_parts(data, len).to_vec();
            state.pending_events.push(VtEvent::PtyWrite(bytes));
        });
    }
}

unsafe extern "C" fn cb_bell(_terminal: sys::GhosttyTerminal, userdata: *mut c_void) {
    // SAFETY: `userdata` points to `CallbackState`.
    unsafe {
        with_state(userdata, |state| {
            if state.replay_mode {
                return;
            }
            state.bell_count = state.bell_count.saturating_add(1);
            state.pending_events.push(VtEvent::Bell);
        });
    }
}

unsafe extern "C" fn cb_title_changed(terminal: sys::GhosttyTerminal, userdata: *mut c_void) {
    // SAFETY: `terminal` and `userdata` are valid for this synchronous callback.
    unsafe {
        with_state(userdata, |state| {
            let mut s = sys::GhosttyString::default();
            if sys::ghostty_terminal_get(
                terminal,
                sys::GHOSTTY_TERMINAL_DATA_TITLE,
                (&raw mut s).cast::<c_void>(),
            ) == sys::GHOSTTY_SUCCESS
            {
                let next = if s.len == 0 || s.ptr.is_null() {
                    None
                } else {
                    let bytes = std::slice::from_raw_parts(s.ptr, s.len);
                    Some(String::from_utf8_lossy(bytes).into_owned())
                };
                state.title = next.clone();
                state.pending_events.push(VtEvent::TitleChanged(next));
            }
        });
    }
}

unsafe extern "C" fn cb_pwd_changed(terminal: sys::GhosttyTerminal, userdata: *mut c_void) {
    // SAFETY: `terminal` and `userdata` are valid for this synchronous callback.
    unsafe {
        with_state(userdata, |state| {
            let mut s = sys::GhosttyString::default();
            if sys::ghostty_terminal_get(
                terminal,
                sys::GHOSTTY_TERMINAL_DATA_PWD,
                (&raw mut s).cast::<c_void>(),
            ) != sys::GHOSTTY_SUCCESS
            {
                return;
            }
            if s.len == 0 || s.ptr.is_null() {
                state.cwd = None;
                state.cwd_host.clear();
                return;
            }
            let raw_str = ghostty_string_to_str(s);
            if let Some((path, host)) = parse_osc7_cwd(raw_str) {
                state.cwd = Some(path.clone());
                state.cwd_host = host.clone();
                state
                    .pending_events
                    .push(VtEvent::CwdChanged { path, host });
            }
        });
    }
}

unsafe extern "C" fn cb_size(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    out_size: *mut sys::GhosttySizeReportSize,
) -> bool {
    if userdata.is_null() || out_size.is_null() {
        return false;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `userdata` is `CallbackState` and `out_size` is valid writable storage.
        let state = unsafe { &*userdata.cast::<CallbackState>() };
        if state.replay_mode {
            return false;
        }
        // SAFETY: `out_size` is non-null.
        unsafe {
            (*out_size).rows = state.rows;
            (*out_size).columns = state.cols;
            (*out_size).cell_width = state.cell_width_px;
            (*out_size).cell_height = state.cell_height_px;
        }
        true
    }))
    .unwrap_or(false)
}

unsafe extern "C" fn cb_unknown_sequence(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    sequence: *const sys::GhosttyTerminalUnknownSequence,
) {
    if sequence.is_null() {
        return;
    }
    // SAFETY: `sequence` is borrowed for the callback duration; `userdata` is `CallbackState`.
    unsafe {
        with_state(userdata, |state| {
            let seq = &*sequence;
            if seq.tag != sys::GHOSTTY_TERMINAL_UNKNOWN_SEQUENCE_OSC {
                return;
            }
            let osc = seq.value.osc;
            if osc.truncated || osc.content.ptr.is_null() || osc.content.len == 0 {
                return;
            }
            let payload = ghostty_string_to_str(osc.content);
            if let Some(resume) = parse_osc_session_resume(payload) {
                if resume.clear {
                    state.last_session_resume = None;
                } else {
                    state.last_session_resume = Some(resume.clone());
                }
                state.pending_events.push(VtEvent::SessionResume(resume));
                return;
            }
            if let Some(parsed) = parse_osc_program_status(payload) {
                state.record_program_status(ProgramStatus::from_osc(parsed));
            }
        });
    }
}

unsafe extern "C" fn cb_clipboard_write(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    write: *const sys::GhosttyClipboardWrite,
) {
    if write.is_null() {
        return;
    }
    // SAFETY: `write` is valid for the callback duration; `userdata` is `CallbackState`.
    unsafe {
        let req = &*write;
        let mut allowed = false;
        with_state(userdata, |state| {
            if state.replay_mode {
                return;
            }
            if req.contents.is_null() || req.contents_len == 0 {
                state
                    .pending_events
                    .push(VtEvent::ClipboardStore(String::new()));
                allowed = true;
                return;
            }
            let items = std::slice::from_raw_parts(req.contents, req.contents_len);
            let preferred = items
                .iter()
                .find(|item| ghostty_string_to_str(item.mime).starts_with("text/plain"))
                .or_else(|| items.first());
            if let Some(entry) = preferred {
                let text = if entry.data.ptr.is_null() || entry.data.len == 0 {
                    String::new()
                } else {
                    let bytes = std::slice::from_raw_parts(entry.data.ptr, entry.data.len);
                    String::from_utf8_lossy(bytes).into_owned()
                };
                state.pending_events.push(VtEvent::ClipboardStore(text));
            }
            allowed = true;
        });

        if let Some(reply_fn) = req.reply {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let reply = sys::GhosttyClipboardWriteReply {
                    size: std::mem::size_of::<sys::GhosttyClipboardWriteReply>(),
                    result: if allowed {
                        sys::GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS
                    } else {
                        sys::GHOSTTY_CLIPBOARD_WRITE_RESULT_DENIED
                    },
                    remember: false,
                };
                reply_fn(write, &reply);
            }));
        }
    }
}

unsafe extern "C" fn cb_clipboard_read(
    _terminal: sys::GhosttyTerminal,
    _userdata: *mut c_void,
    read: *const sys::GhosttyClipboardRead,
) {
    if read.is_null() {
        return;
    }
    // Fail-closed on OSC 52 `?` / OSC 5522 clipboard reads (matches OwO Mux `Osc52::OnlyCopy`).
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `read` is valid for the callback duration; sized reply struct has exact size.
        unsafe {
            if let Some(reply_fn) = (*read).reply {
                let reply = sys::GhosttyClipboardReadReply {
                    size: std::mem::size_of::<sys::GhosttyClipboardReadReply>(),
                    result: sys::GHOSTTY_CLIPBOARD_READ_RESULT_DENIED,
                    contents: ptr::null(),
                    contents_len: 0,
                    available: ptr::null(),
                    available_len: 0,
                    remember: false,
                };
                reply_fn(read, &reply);
            }
        }
    }));
}

unsafe extern "C" fn cb_desktop_notification(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    notification: *const sys::GhosttyTerminalDesktopNotification,
) {
    if notification.is_null() {
        return;
    }
    // SAFETY: `notification` is borrowed for the callback duration.
    unsafe {
        with_state(userdata, |state| {
            if state.replay_mode {
                return;
            }
            let notif = &*notification;
            let title = ghostty_string_to_str(notif.title).to_owned();
            let body = ghostty_string_to_str(notif.body).to_owned();
            state
                .pending_events
                .push(VtEvent::DesktopNotification(DesktopNotification {
                    title,
                    body,
                }));
        });
    }
}

unsafe extern "C" fn cb_progress_report(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const sys::GhosttyTerminalProgressReport,
) {
    if report.is_null() {
        return;
    }
    // SAFETY: `report` is borrowed for the callback duration.
    unsafe {
        with_state(userdata, |state| {
            let r = &*report;
            let Some(pstate) = ProgressState::from_raw(r.state) else {
                return;
            };
            let progress = u8::try_from(r.progress).ok().filter(|&p| p <= 100);
            let parsed = ProgressReport {
                state: pstate,
                progress,
            };
            state.last_progress = if pstate == ProgressState::Remove {
                None
            } else {
                Some(parsed)
            };
            state.pending_events.push(VtEvent::ProgressReport(parsed));
        });
    }
}

unsafe extern "C" fn cb_program_status(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const sys::GhosttyTerminalProgramStatus,
) {
    if report.is_null() {
        return;
    }
    // SAFETY: `report` and its strings are borrowed for the callback duration.
    unsafe {
        with_state(userdata, |state| {
            let r = &*report;
            let Some(pstate) = ProgramStatusState::from_raw(r.state) else {
                return;
            };
            let status = ProgramStatus {
                state: pstate,
                kind: ProgramStatusKind::from_raw(r.kind),
                progress: u8::try_from(r.progress).ok().filter(|&p| p <= 100),
                id: sanitize_osc_text_field(
                    ghostty_string_to_str(r.id),
                    MAX_TELEMETRY_SHORT_FIELD_BYTES,
                ),
                app: sanitize_osc_text_field(ghostty_string_to_str(r.app), MAX_OSC_APP_BYTES),
                title: sanitize_osc_text_field(
                    ghostty_string_to_str(r.title),
                    MAX_OSC_TITLE_BYTES,
                ),
                message: sanitize_osc_text_field(
                    ghostty_string_to_str(r.message),
                    MAX_TELEMETRY_MESSAGE_BYTES,
                ),
            };
            state.record_program_status(status);
        });
    }
}

unsafe extern "C" fn cb_semantic_prompt(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    event: *const sys::GhosttyTerminalSemanticPrompt,
) {
    if event.is_null() {
        return;
    }
    // SAFETY: `event` and its strings are borrowed for the callback duration.
    unsafe {
        with_state(userdata, |state| {
            let ev = &*event;
            let Some(kind) = SemanticPromptKind::from_raw(ev.kind) else {
                return;
            };
            let cmd = ghostty_string_to_str(ev.command);
            let err = ghostty_string_to_str(ev.error);
            let parsed = SemanticPromptEvent {
                kind,
                prompt_style: SemanticPromptStyle::from_raw(ev.prompt_kind),
                exit_code: ev.has_exit_code.then_some(ev.exit_code),
                command: (!cmd.is_empty()).then(|| cmd.to_owned()),
                error: (!err.is_empty()).then(|| err.to_owned()),
            };
            state.pending_events.push(VtEvent::SemanticPrompt(parsed));
        });
    }
}

unsafe extern "C" fn cb_render_hold(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    held: bool,
) {
    // SAFETY: `userdata` points to `CallbackState`.
    unsafe {
        with_state(userdata, |state| {
            if held {
                let _ = state
                    .sync_hold_started_ms
                    .get_or_insert(state.current_now_ms);
            } else {
                state.sync_hold_started_ms = None;
            }
        });
    }
}

unsafe extern "C" fn cb_reset(_terminal: sys::GhosttyTerminal, userdata: *mut c_void) {
    // SAFETY: `userdata` points to `CallbackState`.
    unsafe {
        with_state(userdata, |state| {
            state.title = None;
            state.cwd = None;
            state.cwd_host.clear();
            state.osc_agent_signal = None;
            state.last_program_status = None;
            state.last_progress = None;
            state.last_session_resume = None;
            state.sync_hold_started_ms = None;
            state.cursor_shape = CursorShape::Block;
            state.pending_events.push(VtEvent::TitleChanged(None));
        });
    }
}

unsafe extern "C" fn cb_resize_window(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    request: *const sys::GhosttyTerminalResizeWindow,
) {
    if request.is_null() {
        return;
    }
    // SAFETY: `request` is borrowed for the callback duration.
    unsafe {
        with_state(userdata, |state| {
            if state.replay_mode {
                return;
            }
            let req = &*request;
            if req.tag == sys::GHOSTTY_TERMINAL_RESIZE_WINDOW_GRID {
                let grid = req.value.grid;
                state.pending_events.push(VtEvent::ResizeWindow {
                    cols: grid.columns,
                    rows: grid.rows,
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_state::RenderDirty;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OwnedCell {
        row: usize,
        col: u16,
        width: u8,
        ch: char,
        zerowidth: Vec<char>,
        attrs: CellAttrs,
        resolved_fg: Option<Rgb>,
        resolved_bg: Option<Rgb>,
        hyperlink_uri: Option<String>,
        selected: bool,
    }

    fn capture_cell(row: usize, cell: CellView<'_>) -> OwnedCell {
        OwnedCell {
            row,
            col: cell.col,
            width: cell.width,
            ch: cell.ch,
            zerowidth: cell.zerowidth.to_vec(),
            attrs: cell.attrs,
            resolved_fg: cell.resolved_fg,
            resolved_bg: cell.resolved_bg,
            hyperlink_uri: cell.hyperlink_uri.map(str::to_owned),
            selected: cell.selected,
        }
    }

    #[test]
    fn visit_visible_rows_caches_palette_once_and_matches_per_row_visit_and_render_state(
    ) -> Result<(), VtError> {
        let mut term = GhosttyTerminal::new(32, 12)?;
        let mut events = Vec::new();
        term.feed_bytes(
            concat!(
                "\x1b[?2027h",
                "\x1b]4;1;rgb:12/34/56\x07",
                "\x1b[31;48;5;196;1;3;4:3;58:2:255:80:120mRed\x1b[0m ",
                "\x1b[38;2;10;20;30;48;2;40;50;60;7mInv\x1b[0m ",
                "\x1b[42m   \x1b[0m\r\n",
                "\x1b]8;;https://owo.dev/docs\x07link\x1b]8;;\x07 ",
                "e\u{0301} \u{4E2D} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}\r\n",
                "01234567890123456789012345678901wrapped_tail\r\n",
            )
            .as_bytes(),
            FeedMode::Live,
            &mut events,
        );

        term.live_palette_fetches.set(0);
        let mut by_single_pass = Vec::new();
        term.visit_visible_rows(&mut |row, cell| {
            by_single_pass.push(capture_cell(row, cell));
        });
        assert_eq!(
            term.live_palette_fetches.get(),
            1,
            "visit_visible_rows must fetch live_palette_256() strictly once per visible-grid pass"
        );

        let mut by_per_row = Vec::new();
        for r in 0..usize::from(term.rows()) {
            term.visit_visible_row(r, &mut |cell| {
                by_per_row.push(capture_cell(r, cell));
            });
        }
        assert_eq!(by_single_pass, by_per_row);

        let mut rs = GhosttyRenderState::new()?;
        rs.update(&mut term)?;
        let mut by_render_state = Vec::new();
        rs.visit_visible_rows(Some(&term), &mut |row, cell| {
            by_render_state.push(capture_cell(row, cell));
        })?;
        // Compare all fields that Seam 1 exposes (col, width, ch, zerowidth, attrs, hyperlink_uri).
        assert_eq!(by_render_state.len(), by_per_row.len());
        for (rs_cell, direct_cell) in by_render_state.iter().zip(by_per_row.iter()) {
            assert_eq!(
                (
                    rs_cell.row,
                    rs_cell.col,
                    rs_cell.width,
                    rs_cell.ch,
                    &rs_cell.zerowidth,
                    rs_cell.attrs,
                    &rs_cell.hyperlink_uri,
                ),
                (
                    direct_cell.row,
                    direct_cell.col,
                    direct_cell.width,
                    direct_cell.ch,
                    &direct_cell.zerowidth,
                    direct_cell.attrs,
                    &direct_cell.hyperlink_uri,
                ),
                "render_state cell mismatch at row {} col {}",
                direct_cell.row,
                direct_cell.col
            );
        }
        Ok(())
    }

    #[test]
    fn format_grid_row_preserves_graphemes_wide_cells_cursor_spaces_and_skips_palette_copy(
    ) -> Result<(), VtError> {
        let mut term = GhosttyTerminal::new(24, 6)?;
        let mut events = Vec::new();
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        term.feed_bytes(
            format!(
                "\x1b[?2027hscroll0\r\nscroll1\r\nscroll2\r\nscroll3\r\nscroll4\r\nscroll5\r\n\
                 rowA e\u{0301} \u{4E2D} {family}\r\nprompt>   "
            )
            .as_bytes(),
            FeedMode::Live,
            &mut events,
        );

        term.live_palette_fetches.set(0);
        let lines = term.visible_lines();
        let line0 = term.line_text(0);
        let tail = term.recent_scrollback_tail(3);
        assert_eq!(
            term.live_palette_fetches.get(),
            0,
            "format_grid_row paths must not copy live_palette_256()"
        );

        assert_eq!(line0.as_deref(), Some("scroll2"));
        assert_eq!(tail, vec!["scroll0", "scroll1"]);
        // Active screen rows: scroll2, scroll3, scroll4, scroll5, rowA..., "prompt>   " (cursor at col 10).
        assert_eq!(lines[4], format!("rowA e\u{0301} \u{4E2D} {family}"));
        assert_eq!(lines[5], "prompt>   ");

        // Pre-sized row buffer does not reallocate on ASCII rows.
        let mut scratch = RowVisitScratch::default();
        let ascii_row =
            term.format_grid_row_with(sys::GHOSTTY_POINT_TAG_ACTIVE, 0, None, &mut scratch);
        assert_eq!(ascii_row, "scroll2");
        assert!(ascii_row.capacity() >= usize::from(term.cols()));
        Ok(())
    }

    #[test]
    fn render_state_consecutive_updates_dirty_row_behavior() -> Result<(), VtError> {
        let mut term = GhosttyTerminal::new(24, 8)?;
        let mut rs = GhosttyRenderState::new()?;
        let mut events = Vec::new();

        term.feed_bytes(b"init", FeedMode::Live, &mut events);
        rs.update(&mut term)?;
        rs.clean()?;
        assert_eq!(rs.dirty(), RenderDirty::Clean);

        // Two consecutive updates on different rows WITHOUT an intervening clean():
        term.feed_bytes(b"\x1b[2;1Hrow1", FeedMode::Live, &mut events);
        rs.update(&mut term)?;
        term.feed_bytes(b"\x1b[5;1Hrow4", FeedMode::Live, &mut events);
        rs.update(&mut term)?;

        let mut dirty_rows = Vec::new();
        {
            let mut iter = rs.row_iterator()?;
            while let Some(y) = iter.next_dirty() {
                dirty_rows.push(y);
            }
        }
        assert!(
            dirty_rows.contains(&1) && dirty_rows.contains(&4),
            "expected consecutive updates before clean() to preserve dirty rows 1 and 4, got {dirty_rows:?} (dirty={:?})",
            rs.dirty()
        );
        Ok(())
    }

    #[test]
    fn owned_render_state_sync_preserves_dirty_rows_and_freezes_during_dec_2026_523(
    ) -> Result<(), VtError> {
        let mut term = GhosttyTerminal::new(24, 8)?;
        let mut events = Vec::new();

        assert_eq!(term.render_state_synced_generation(), None);
        assert!(term.sync_render_state());
        assert_eq!(term.render_state_synced_generation(), Some(term.generation()));
        assert_eq!(term.take_damage(), VtDamage::Full);
        assert_eq!(term.take_damage(), VtDamage::Partial(Vec::new()));

        // Two consecutive feeds + sync_render_state() calls must accumulate both dirty rows
        // until take_damage() drains them on the single owned render_state handle.
        term.feed_bytes(b"\x1b[2;1Hrow1", FeedMode::Live, &mut events);
        assert!(term.sync_render_state());
        term.feed_bytes(b"\x1b[6;1Hrow5", FeedMode::Live, &mut events);
        assert!(term.sync_render_state());
        let damage = term.take_damage();
        assert!(
            matches!(
                &damage,
                VtDamage::Partial(lines)
                    if lines.iter().any(|l| l.row == 1) && lines.iter().any(|l| l.row == 5)
            ),
            "expected rows 1 and 5 in partial damage, got {damage:?}"
        );
        assert_eq!(term.take_damage(), VtDamage::Partial(Vec::new()));

        // DEC 2026 hold freezes render_state at pre-BSU generation and preserves dirty rows until ESU.
        let pre_gen = term.render_state_synced_generation();
        term.feed_bytes(b"\x1b[?2026h\x1b[8;1Hrow7", FeedMode::Live, &mut events);
        assert!(term.is_synchronized_update_active());
        assert!(!term.sync_render_state());
        term.invalidate_render_state();
        assert_eq!(term.render_state_synced_generation(), pre_gen);
        assert_eq!(term.take_damage(), VtDamage::Partial(Vec::new()));

        term.feed_bytes(b"\x1b[?2026l", FeedMode::Live, &mut events);
        assert!(!term.is_synchronized_update_active());
        assert!(term.sync_render_state());
        let esu_damage = term.take_damage();
        assert!(
            matches!(
                &esu_damage,
                VtDamage::Partial(lines) if lines.iter().any(|l| l.row == 7)
            ),
            "expected row 7 in partial damage after ESU, got {esu_damage:?}"
        );

        // invalidate_render_state() followed directly by take_damage() must re-sync render_state.
        term.invalidate_render_state();
        assert_eq!(term.render_state_synced_generation(), None);
        let _ = term.take_damage();
        assert_eq!(term.render_state_synced_generation(), Some(term.generation()));

        // mark_full_damage forces VtDamage::Full even without a generation bump.
        term.mark_full_damage();
        assert_eq!(term.take_damage(), VtDamage::Full);
        assert_eq!(term.take_damage(), VtDamage::Partial(Vec::new()));
        Ok(())
    }
}
