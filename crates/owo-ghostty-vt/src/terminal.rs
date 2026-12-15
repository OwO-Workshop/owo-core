//! Safe `!Send + !Sync` RAII [`GhosttyTerminal`] wrapper over `<ghostty/vt/terminal.h>`.
//!
//! Aligns 1:1 with `crates/owo-mux/src/terminal_vt.rs` (Seam 1) while preserving zero-overhead
//! access to native `libghostty-vt` v1.1.0 features (`GhosttyRenderState`, `selection.h`,
//! `search.h`, `kitty_graphics.h`, `OSC 133`, `OSC 7501`, `OSC 21337`, DEC `2026`, Mode `2027`).

use std::ffi::c_void;
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

use owo_ctl::agent_profile::AgentActivitySignal;

use crate::kitty_graphics::{KittyGraphics, KittySandboxStatus};
use crate::osc::{
    parse_osc7_cwd, parse_unknown_osc_agent_signal, DesktopNotification, ProgramStatus,
    ProgramStatusKind, ProgramStatusState, ProgressReport, ProgressState, SemanticPromptEvent,
    SemanticPromptKind, SemanticPromptStyle, MAX_OSC_PAYLOAD_BYTES,
};
use crate::render_state::{
    cell_width_from_raw, decode_cell_attrs, read_validated_hyperlink, GhosttyRenderState,
};
use crate::selection::{format_terminal_text, Selection};
use crate::sys;
use crate::{
    check_result, resolve_xterm_256_color, CellAttrs, CellView, CursorShape, CursorState, FeedMode,
    GridPoint, GridPointSpace, HyperlinkTarget, Rgb, TermModes, VtColor, VtDamage, VtError,
    VtEvent, VtPalette,
};

/// Default scrollback memory ceiling per terminal session (`4 MiB`, `CHARTER.md` §10.6).
pub const DEFAULT_SCROLLBACK_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default logical cell dimensions used for XTWINOPS `CSI 14/16 t` and Kitty pixel sizing.
pub const DEFAULT_CELL_WIDTH_PX: u32 = 8;
pub const DEFAULT_CELL_HEIGHT_PX: u32 = 21;

/// Default DEC 2026 synchronized-output watchdog hold timeout (ms) on caller-supplied `Clock`.
pub const DEFAULT_SYNC_UPDATE_TIMEOUT_MS: u64 = 150;

/// Heap-allocated callback state pinned at a stable address for `GHOSTTY_TERMINAL_OPT_USERDATA`.
///
/// Safety invariants:
/// - Never re-enters `ghostty_terminal_vt_write` from any callback.
/// - Every `extern "C"` trampoline catches panics before crossing the FFI boundary.
/// - `GhosttyTerminal::drop` clears `USERDATA` and frees `GhosttyTerminal` before this `Box` drops.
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
    prompt_events: Vec<SemanticPromptEvent>,
    bell_count: u64,
    sync_hold_started_ms: Option<u64>,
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
            prompt_events: Vec::new(),
            bell_count: 0,
            sync_hold_started_ms: None,
            pending_events: Vec::new(),
        }
    }
}

/// Safe `!Send + !Sync` RAII terminal emulator handle backed by static `libghostty-vt` v1.1.0.
pub struct GhosttyTerminal {
    raw: sys::GhosttyTerminal,
    callbacks: Box<CallbackState>,
    internal_render_state: GhosttyRenderState,
    palette: VtPalette,
    scrollback_max_bytes: usize,
    generation: u64,
    force_full_damage: bool,
    cursor_shape: CursorShape,
    decscusr_buf: Vec<u8>,
    primary_scrollback_len: usize,
    primary_scrollback_bytes: usize,
    _not_send_sync: PhantomData<*mut ()>,
}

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

        let internal_render_state = match GhosttyRenderState::new() {
            Ok(rs) => rs,
            Err(err) => {
                // SAFETY: Free newly created terminal on error.
                unsafe { sys::ghostty_terminal_free(raw) };
                return Err(err);
            }
        };

        let callbacks = Box::new(CallbackState::new(cols, rows));
        let mut term = Self {
            raw,
            callbacks,
            internal_render_state,
            palette: VtPalette::default(),
            scrollback_max_bytes: DEFAULT_SCROLLBACK_MAX_BYTES,
            generation: 0,
            force_full_damage: true,
            cursor_shape: CursorShape::Block,
            decscusr_buf: Vec::new(),
            primary_scrollback_len: 0,
            primary_scrollback_bytes: 0,
            _not_send_sync: PhantomData,
        };

        term.install_options()?;
        term.apply_palette_to_c(term.palette)?;
        // Set initial cell pixel geometry so Kitty graphics and XTWINOPS size reports work out of the box.
        // SAFETY: `self.raw` is live; dimensions are validated non-zero.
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

    fn install_options(&mut self) -> Result<(), VtError> {
        let userdata_ptr = ptr::from_mut(self.callbacks.as_mut()).cast::<c_void>();
        let scrollback_cap = self.scrollback_max_bytes;
        let unknown_max = MAX_OSC_PAYLOAD_BYTES;

        // SAFETY: `userdata_ptr` points to heap-allocated `Box<CallbackState>` which stays at a
        // stable address until `Drop` clears `USERDATA` and frees `self.raw`. Function-pointer
        // options pass the function pointer itself as `*const c_void` per `<ghostty/vt/types.h>`.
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

            let on_write_pty: sys::GhosttyTerminalWritePtyFn = cb_write_pty;
            let on_bell: sys::GhosttyTerminalBellFn = cb_bell;
            let on_title: sys::GhosttyTerminalTitleChangedFn = cb_title_changed;
            let on_pwd: sys::GhosttyTerminalPwdChangedFn = cb_pwd_changed;
            let on_size: sys::GhosttyTerminalSizeFn = cb_size;
            let on_unknown: sys::GhosttyTerminalUnknownSequenceFn = cb_unknown_sequence;
            let on_clip_w: sys::GhosttyTerminalClipboardWriteFn = cb_clipboard_write;
            let on_clip_r: sys::GhosttyTerminalClipboardReadFn = cb_clipboard_read;
            let on_notif: sys::GhosttyTerminalDesktopNotificationFn = cb_desktop_notification;
            let on_progress: sys::GhosttyTerminalProgressReportFn = cb_progress_report;
            let on_prog_status: sys::GhosttyTerminalProgramStatusFn = cb_program_status;
            let on_prompt: sys::GhosttyTerminalSemanticPromptFn = cb_semantic_prompt;
            let on_render_hold: sys::GhosttyTerminalRenderHoldFn = cb_render_hold;
            let on_reset: sys::GhosttyTerminalResetFn = cb_reset;
            let on_resize_win: sys::GhosttyTerminalResizeWindowFn = cb_resize_window;

            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                on_write_pty as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_BELL,
                on_bell as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
                on_title as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
                on_pwd as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SIZE,
                on_size as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_UNKNOWN_SEQUENCE,
                on_unknown as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                on_clip_w as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_CLIPBOARD_READ,
                on_clip_r as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                on_notif as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
                on_progress as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS,
                on_prog_status as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT,
                on_prompt as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                on_render_hold as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_RESET,
                on_reset as *const c_void,
            ))?;
            check_result(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_RESIZE_WINDOW,
                on_resize_win as *const c_void,
            ))?;

            // Enforce Kitty graphics sandbox explicitly (file/temp-file/shm mediums off).
            let off = false;
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,
                (&raw const off).cast::<c_void>(),
            );
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE,
                ptr::null(),
            );
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM,
                (&raw const off).cast::<c_void>(),
            );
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
        self.callbacks.cols
    }

    #[must_use]
    pub fn rows(&self) -> u16 {
        self.callbacks.rows
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Resizes the terminal grid using the current cell pixel geometry.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), VtError> {
        self.resize_with_cell_px(
            cols,
            rows,
            self.callbacks.cell_width_px,
            self.callbacks.cell_height_px,
        )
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
        self.callbacks.cols = cols;
        self.callbacks.rows = rows;
        self.callbacks.cell_width_px = cell_w;
        self.callbacks.cell_height_px = cell_h;

        // SAFETY: `self.raw` is live and dimensions are validated non-zero.
        check_result(unsafe { sys::ghostty_terminal_resize(self.raw, cols, rows, cell_w, cell_h) })?;
        self.refresh_primary_scrollback_stats();
        self.force_full_damage = true;
        self.bump_generation();
        Ok(())
    }

    /// Performs a full terminal reset (RIS), clearing screen, scrollback, modes, title, and CWD.
    pub fn reset(&mut self) {
        // SAFETY: `self.raw` is live.
        unsafe { sys::ghostty_terminal_reset(self.raw) };
        self.callbacks.title = None;
        self.callbacks.cwd = None;
        self.callbacks.cwd_host.clear();
        self.callbacks.osc_agent_signal = None;
        self.callbacks.last_program_status = None;
        self.callbacks.last_progress = None;
        self.callbacks.prompt_events.clear();
        self.callbacks.sync_hold_started_ms = None;
        self.cursor_shape = CursorShape::Block;
        self.decscusr_buf.clear();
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
        if !replay && now_ms > 0 {
            let _ = self.flush_expired_sync_update(now_ms, DEFAULT_SYNC_UPDATE_TIMEOUT_MS, out_events);
        }
        if data.is_empty() {
            return;
        }

        self.callbacks.replay_mode = replay;
        self.callbacks.current_now_ms = now_ms;
        self.callbacks.pending_events.clear();

        self.observe_decscusr(data);

        // SAFETY: `self.raw` is live; `data` is valid for `data.len()` bytes; callbacks never
        // re-enter `ghostty_terminal_vt_write`.
        unsafe { sys::ghostty_terminal_vt_write(self.raw, data.as_ptr(), data.len()) };

        if replay && self.is_synchronized_update_active() {
            self.clear_sync_mode();
        }

        out_events.append(&mut self.callbacks.pending_events);
        self.callbacks.replay_mode = false;

        self.refresh_primary_scrollback_stats();
        if !self.is_synchronized_update_active() {
            self.bump_generation();
        }
    }

    /// Returns whether DEC mode 2026 synchronized output hold is currently active.
    #[must_use]
    pub fn is_synchronized_update_active(&self) -> bool {
        self.callbacks.sync_hold_started_ms.is_some()
            || self.get_mode(sys::GHOSTTY_MODE_SYNCHRONIZED_OUTPUT)
    }

    /// Flushes a held DEC 2026 synchronized update if `now_ms - started_ms >= timeout_ms`.
    pub fn flush_expired_sync_update(
        &mut self,
        now_ms: u64,
        timeout_ms: u64,
        out_events: &mut Vec<VtEvent>,
    ) -> bool {
        let Some(started_ms) = self.callbacks.sync_hold_started_ms else {
            return false;
        };
        if now_ms.saturating_sub(started_ms) >= timeout_ms {
            self.force_flush_sync_update(out_events);
            return true;
        }
        false
    }

    /// Unconditionally ends any active DEC 2026 synchronized update hold.
    pub fn force_flush_sync_update(&mut self, _out_events: &mut Vec<VtEvent>) {
        if self.is_synchronized_update_active() {
            self.clear_sync_mode();
            self.force_full_damage = true;
            self.bump_generation();
        }
    }

    fn clear_sync_mode(&mut self) {
        self.callbacks.sync_hold_started_ms = None;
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
        if self.get_mode(sys::GHOSTTY_MODE_CURSOR_KEYS) {
            out |= TermModes::APP_CURSOR;
        }
        if self.get_mode(sys::GHOSTTY_MODE_KEYPAD_KEYS) {
            out |= TermModes::APP_KEYPAD;
        }
        if self.get_mode(sys::GHOSTTY_MODE_CURSOR_VISIBLE) {
            out |= TermModes::SHOW_CURSOR;
        }
        if self.in_alt() {
            out |= TermModes::ALT_SCREEN;
        }
        if self.get_mode(sys::GHOSTTY_MODE_BRACKETED_PASTE) {
            out |= TermModes::BRACKETED_PASTE;
        }
        if self.get_mode(sys::GHOSTTY_MODE_FOCUS_EVENT) {
            out |= TermModes::FOCUS_IN_OUT;
        }
        if self.get_mode(sys::GHOSTTY_MODE_MOUSE_EVENT_NORMAL)
            || self.get_mode(sys::GHOSTTY_MODE_MOUSE_EVENT_X10)
        {
            out |= TermModes::MOUSE_REPORT_CLICK;
        }
        if self.get_mode(sys::GHOSTTY_MODE_MOUSE_EVENT_BUTTON) {
            out |= TermModes::MOUSE_DRAG;
        }
        if self.get_mode(sys::GHOSTTY_MODE_MOUSE_EVENT_ANY) {
            out |= TermModes::MOUSE_MOTION;
        }
        if self.get_mode(sys::GHOSTTY_MODE_MOUSE_FORMAT_SGR) {
            out |= TermModes::SGR_MOUSE;
        }
        if self.get_mode(sys::GHOSTTY_MODE_MOUSE_ALTERNATE_SCROLL) {
            out |= TermModes::ALTERNATE_SCROLL;
        }
        if self.get_mode(sys::GHOSTTY_MODE_WRAPAROUND) {
            out |= TermModes::LINE_WRAP;
        }
        if self.get_mode(sys::GHOSTTY_MODE_ORIGIN) {
            out |= TermModes::ORIGIN;
        }
        if self.get_mode(sys::GHOSTTY_MODE_INSERT) {
            out |= TermModes::INSERT;
        }
        if self.get_mode(sys::GHOSTTY_MODE_SYNCHRONIZED_OUTPUT) {
            out |= TermModes::SYNCHRONIZED_OUTPUT;
        }
        if self.get_mode(sys::GHOSTTY_MODE_GRAPHEME_CLUSTER) {
            out |= TermModes::GRAPHEME_CLUSTER;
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
        let mut flags: sys::GhosttyKittyKeyFlags = 0;
        // SAFETY: Out-pointer matches `uint8_t*`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS,
                (&raw mut flags).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            flags
        } else {
            0
        }
    }

    #[must_use]
    pub fn modify_other_keys_state_2(&self) -> bool {
        let mut active = false;
        // SAFETY: Out-pointer matches `bool*`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_MODIFY_OTHER_KEYS_STATE_2,
                (&raw mut active).cast::<c_void>(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && active
    }

    #[must_use]
    pub fn cursor_at_prompt(&self) -> bool {
        let mut at_prompt = false;
        // SAFETY: Out-pointer matches `bool*`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_AT_PROMPT,
                (&raw mut at_prompt).cast::<c_void>(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && at_prompt
    }

    /// Returns the current cursor snapshot (position, visibility, DECSCUSR shape, wide-cell flag).
    #[must_use]
    pub fn cursor(&self) -> CursorState {
        let mut col = 0u16;
        let mut row = 0u16;
        let mut visible = true;
        // SAFETY: Output pointers match C types documented in `<ghostty/vt/terminal.h>`.
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_X,
                (&raw mut col).cast::<c_void>(),
            );
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_Y,
                (&raw mut row).cast::<c_void>(),
            );
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_VISIBLE,
                (&raw mut visible).cast::<c_void>(),
            );
        }
        let col = col.min(self.callbacks.cols.saturating_sub(1));
        let row = row.min(self.callbacks.rows.saturating_sub(1));
        let wide = self.is_active_cell_wide(col, row);
        let shape = self.cursor_shape;
        CursorState {
            row,
            col,
            shape,
            visible: visible && shape != CursorShape::Hidden,
            wide,
        }
    }

    /// Lines scrolled back from the bottom (`0` when pinned to live active area).
    #[must_use]
    pub fn scroll_offset(&self) -> usize {
        if self.in_alt() {
            return 0;
        }
        let sb = self.scrollbar();
        sb.total
            .saturating_sub(sb.len)
            .saturating_sub(sb.offset) as usize
    }

    /// Number of retained scrollback history lines on the primary screen.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        if self.in_alt() {
            self.primary_scrollback_len
        } else {
            let mut sb_rows = 0usize;
            // SAFETY: Out-pointer matches `size_t*`.
            let rc = unsafe {
                sys::ghostty_terminal_get(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS,
                    (&raw mut sb_rows).cast::<c_void>(),
                )
            };
            if rc == sys::GHOSTTY_SUCCESS {
                sb_rows
            } else {
                0
            }
        }
    }

    /// Resident byte footprint of primary screen pages (bounded by `4 MiB` + ~1 page granularity).
    #[must_use]
    pub fn scrollback_bytes(&self) -> usize {
        self.primary_scrollback_bytes
    }

    /// Configured scrollback byte ceiling (defaults to `4 MiB`).
    #[must_use]
    pub fn scrollback_max_bytes(&self) -> usize {
        self.scrollback_max_bytes
    }

    /// Scrolls the viewport by `delta` lines using OwO Seam 1 sign convention:
    /// positive `delta` scrolls UP into history, negative `delta` scrolls DOWN toward live bottom.
    pub fn scroll_lines(&mut self, delta: isize) {
        if self.in_alt() || delta == 0 {
            return;
        }
        let prev = self.scroll_offset();
        // Ghostty uses negative delta = up, positive delta = down.
        let ghostty_delta = delta.saturating_neg();
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
            value: sys::GhosttyTerminalScrollViewportValue {
                delta: ghostty_delta,
            },
        };
        // SAFETY: `self.raw` is live; `behavior` is initialized for `DELTA`.
        let _ = unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) };
        if self.scroll_offset() != prev {
            self.bump_generation();
        }
    }

    /// Scrolls directly to the top of scrollback history.
    pub fn scroll_to_top(&mut self) {
        if self.in_alt() {
            return;
        }
        let prev = self.scroll_offset();
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_TOP,
            value: sys::GhosttyTerminalScrollViewportValue { delta: 0 },
        };
        // SAFETY: `self.raw` is live.
        let _ = unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) };
        if self.scroll_offset() != prev {
            self.bump_generation();
        }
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
        // SAFETY: `self.raw` is live.
        let _ = unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) };
        self.bump_generation();
    }

    /// Jumps across semantic `OSC 133` prompt marks (negative = previous prompt, positive = next prompt).
    pub fn scroll_prompts(&mut self, delta_prompts: isize) {
        if self.in_alt() || delta_prompts == 0 {
            return;
        }
        let prev = self.scroll_offset();
        let behavior = sys::GhosttyTerminalScrollViewport {
            tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA_PROMPT,
            value: sys::GhosttyTerminalScrollViewportValue {
                delta_prompt: delta_prompts,
            },
        };
        // SAFETY: `self.raw` is live.
        let _ = unsafe { sys::ghostty_terminal_scroll_viewport(self.raw, behavior) };
        if self.scroll_offset() != prev {
            self.bump_generation();
        }
    }

    /// Erases retained scrollback history while keeping the active screen intact.
    ///
    /// Parser-state-safe: toggles `GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES` to `0` and restores
    /// the configured cap without injecting escape bytes into an in-flight VT stream.
    pub fn clear_scrollback(&mut self) {
        if self.in_alt() {
            return;
        }
        let zero = 0usize;
        let restore = self.scrollback_max_bytes;
        // SAFETY: `SCROLLBACK_MAX_BYTES` expects `*const size_t`.
        unsafe {
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&raw const zero).cast::<c_void>(),
            );
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&raw const restore).cast::<c_void>(),
            );
        }
        self.scroll_to_bottom();
        self.refresh_primary_scrollback_stats();
        self.force_full_damage = true;
        self.bump_generation();
    }

    /// Clears both retained scrollback history and the active screen (matching `Cmd+K` clear).
    pub fn clear_screen_and_scrollback(&mut self) {
        if self.in_alt() {
            return;
        }
        let mut discarded = Vec::new();
        self.force_flush_sync_update(&mut discarded);
        self.clear_scrollback();
        // SAFETY: `self.raw` is live; erase active display + home cursor.
        let clear_seq = b"\x1b[2J\x1b[H";
        unsafe { sys::ghostty_terminal_vt_write(self.raw, clear_seq.as_ptr(), clear_seq.len()) };
        self.refresh_primary_scrollback_stats();
        self.force_full_damage = true;
        self.bump_generation();
    }

    /// Updates the default foreground, background, cursor, and 16-color ANSI palette (also used
    /// by Ghostty when answering `OSC 10/11/12/4` color queries).
    pub fn set_palette(&mut self, palette: VtPalette) {
        if self.palette == palette {
            return;
        }
        self.palette = palette;
        let _ = self.apply_palette_to_c(palette);
        self.force_full_damage = true;
        self.bump_generation();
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
        self.callbacks.title.as_deref()
    }

    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.callbacks.cwd.as_deref()
    }

    #[must_use]
    pub fn cwd_host(&self) -> &str {
        &self.callbacks.cwd_host
    }

    #[must_use]
    pub fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
        self.callbacks.osc_agent_signal
    }

    #[must_use]
    pub fn last_program_status(&self) -> Option<&ProgramStatus> {
        self.callbacks.last_program_status.as_ref()
    }

    #[must_use]
    pub fn last_progress(&self) -> Option<ProgressReport> {
        self.callbacks.last_progress
    }

    #[must_use]
    pub fn semantic_prompt_events(&self) -> &[SemanticPromptEvent] {
        &self.callbacks.prompt_events
    }

    #[must_use]
    pub fn bell_count(&self) -> u64 {
        self.callbacks.bell_count
    }

    /// Drains and resets accumulated viewport damage via the internal [`GhosttyRenderState`].
    pub fn take_damage(&mut self) -> VtDamage {
        // SAFETY: `self.internal_render_state` and `self.raw` are owned by `&mut self`.
        let update_ok = self.internal_render_state.update_raw(self.raw).is_ok();
        if update_ok {
            if let Ok(cur) = self.internal_render_state.cursor() {
                self.cursor_shape = cur.shape;
            }
        }
        let damage = if self.force_full_damage || !update_ok {
            self.force_full_damage = false;
            VtDamage::Full
        } else {
            self.internal_render_state
                .collect_damage()
                .unwrap_or(VtDamage::Full)
        };
        let _ = self.internal_render_state.clean();
        damage
    }

    /// Zero-copy visitation of every cell in 0-based visible row `vis_row`.
    pub fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
        if vis_row >= usize::from(self.callbacks.rows) {
            return;
        }
        self.visit_grid_row(sys::GHOSTTY_POINT_TAG_VIEWPORT, vis_row as u32, f);
    }

    /// Zero-copy visitation of every cell in absolute row `abs_row` (`0..total_row_count()`).
    pub fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool {
        if abs_row >= self.total_row_count() {
            return false;
        }
        let tag = if self.in_alt() {
            sys::GHOSTTY_POINT_TAG_ACTIVE
        } else {
            sys::GHOSTTY_POINT_TAG_SCREEN
        };
        self.visit_grid_row(tag, abs_row as u32, f);
        true
    }

    #[must_use]
    pub fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize> {
        if vis_row >= usize::from(self.callbacks.rows) {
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
            usize::from(self.callbacks.rows)
        } else {
            let mut total = 0usize;
            // SAFETY: Out-pointer matches `size_t*`.
            let rc = unsafe {
                sys::ghostty_terminal_get(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_DATA_TOTAL_ROWS,
                    (&raw mut total).cast::<c_void>(),
                )
            };
            if rc == sys::GHOSTTY_SUCCESS {
                total
            } else {
                usize::from(self.callbacks.rows)
            }
        }
    }

    /// Returns the validated OSC-8 hyperlink at absolute row `abs_row` and column `col`.
    #[must_use]
    pub fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget> {
        if abs_row >= self.total_row_count() || col >= usize::from(self.callbacks.cols) {
            return None;
        }
        let tag = if self.in_alt() {
            sys::GHOSTTY_POINT_TAG_ACTIVE
        } else {
            sys::GHOSTTY_POINT_TAG_SCREEN
        };
        let mut gref = sys::GhosttyGridRef::default();
        let pt = sys::GhosttyPoint::new(tag, col as u16, abs_row as u32);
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
        for row in start_row..sb {
            out.push(self.format_grid_row(sys::GHOSTTY_POINT_TAG_SCREEN, row as u32));
        }
        out
    }

    /// Returns trimmed text of 0-based active row `row`.
    #[must_use]
    pub fn line_text(&self, row: u16) -> Option<String> {
        if row >= self.callbacks.rows {
            return None;
        }
        Some(self.format_grid_row(sys::GHOSTTY_POINT_TAG_ACTIVE, u32::from(row)))
    }

    /// Returns trimmed text lines of the active screen area.
    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        (0..self.callbacks.rows)
            .map(|r| self.format_grid_row(sys::GHOSTTY_POINT_TAG_ACTIVE, u32::from(r)))
            .collect()
    }

    /// Formats the active screen as plain UTF-8 text via Ghostty's formatter.
    pub fn format_plain(&self, unwrap: bool, trim: bool) -> Result<String, VtError> {
        format_terminal_text(self.raw, None, unwrap, trim)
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
            sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_SELECTION,
                ptr::null(),
            )
        };
        self.bump_generation();
    }

    /// Returns the active selection as a lifetime-checked [`Selection<'_>`], if any.
    #[must_use]
    pub fn active_selection(&self) -> Option<Selection<'_>> {
        let mut raw_sel = sys::GhosttySelection::default();
        // SAFETY: Out-pointer matches `GhosttySelection*`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_SELECTION,
                (&raw mut raw_sel).cast::<c_void>(),
            )
        };
        (rc == sys::GHOSTTY_SUCCESS).then(|| Selection::new(self, raw_sel))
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
    ///
    /// Returns `Some(next_ms)` when an animation is playing and needs a future redraw at `next_ms`,
    /// or `None` when no animation is active.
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
        let mut file_enabled = false;
        let mut shm_enabled = false;
        let mut temp_dir = sys::GhosttyString::default();
        // SAFETY: Output pointers match C types documented in `<ghostty/vt/terminal.h>`.
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_FILE,
                (&raw mut file_enabled).cast::<c_void>(),
            );
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_TEMP_FILE,
                (&raw mut temp_dir).cast::<c_void>(),
            );
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_SHARED_MEM,
                (&raw mut shm_enabled).cast::<c_void>(),
            );
        }
        KittySandboxStatus {
            file_medium_enabled: file_enabled,
            temp_file_medium_enabled: temp_dir.len > 0,
            shared_mem_medium_enabled: shm_enabled,
        }
    }

    #[must_use]
    pub fn kitty_graphics_storage_limit(&self) -> u64 {
        let mut limit = 0u64;
        // SAFETY: Out-pointer matches `uint64_t*`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_STORAGE_LIMIT,
                (&raw mut limit).cast::<c_void>(),
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            limit
        } else {
            0
        }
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

    /// Resolves a cell's screen/viewport coordinates for diagnostics and tests.
    #[must_use]
    pub fn convert_point(
        &self,
        point: GridPoint,
        target: GridPointSpace,
    ) -> Option<(u16, u32)> {
        let mut gref = sys::GhosttyGridRef::default();
        // SAFETY: `self.raw` is live.
        if unsafe { sys::ghostty_terminal_grid_ref(self.raw, point.to_raw(), &mut gref) }
            != sys::GHOSTTY_SUCCESS
        {
            return None;
        }
        let mut coord = sys::GhosttyPointCoordinate::default();
        // SAFETY: `gref` was just resolved on `self.raw`.
        if unsafe {
            sys::ghostty_terminal_point_from_grid_ref(self.raw, &gref, target.to_raw(), &mut coord)
        } == sys::GHOSTTY_SUCCESS
        {
            Some((coord.x, coord.y))
        } else {
            None
        }
    }

    // ---- Internal helpers ----

    fn in_alt(&self) -> bool {
        let mut screen: sys::GhosttyTerminalScreen = sys::GHOSTTY_TERMINAL_SCREEN_PRIMARY;
        // SAFETY: Out-pointer matches `GhosttyTerminalScreen*`.
        let rc = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
                (&raw mut screen).cast::<c_void>(),
            )
        };
        rc == sys::GHOSTTY_SUCCESS && screen == sys::GHOSTTY_TERMINAL_SCREEN_ALTERNATE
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
        let mut sb = sys::GhosttyTerminalScrollbar::default();
        // SAFETY: Out-pointer matches `GhosttyTerminalScrollbar*`.
        let _ = unsafe {
            sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                (&raw mut sb).cast::<c_void>(),
            )
        };
        sb
    }

    fn refresh_primary_scrollback_stats(&mut self) {
        if !self.in_alt() {
            let mut sb_rows = 0usize;
            // SAFETY: Out-pointer matches `size_t*`.
            if unsafe {
                sys::ghostty_terminal_get(
                    self.raw,
                    sys::GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS,
                    (&raw mut sb_rows).cast::<c_void>(),
                )
            } == sys::GHOSTTY_SUCCESS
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
            self.primary_scrollback_bytes = mem.primary_resident_bytes as usize;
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
        let cols = usize::from(self.callbacks.cols);
        let mut stack_cps = [0u32; 16];
        let mut heap_cps: Vec<u32> = Vec::new();
        let mut zw_buf: Vec<char> = Vec::new();
        let mut uri_buf: Vec<u8> = Vec::new();

        // Check row soft-wrap once via column 0.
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

        let active_sel = self.active_selection();

        for col_idx in 0..cols {
            let col = col_idx as u16;
            let mut gref = sys::GhosttyGridRef::default();
            let pt = sys::GhosttyPoint::new(tag, col, row_y);
            // SAFETY: `self.raw` is live; `gref` does not escape the loop body.
            if unsafe { sys::ghostty_terminal_grid_ref(self.raw, pt, &mut gref) }
                != sys::GHOSTTY_SUCCESS
            {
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

            let resolved_fg = attrs.fg.map(|c| resolve_vt_color(c, &self.palette));
            let resolved_bg = attrs.bg.map(|c| resolve_vt_color(c, &self.palette));

            let (ch, zw_slice) =
                read_grid_ref_graphemes(&gref, &mut stack_cps, &mut heap_cps, &mut zw_buf);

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
                    read_validated_hyperlink(&gref, &mut uri_buf)
                } else {
                    None
                }
            } else {
                None
            };

            let selected = active_sel.as_ref().is_some_and(|sel| {
                let mut inside = false;
                // SAFETY: `sel` and `self.raw` are valid for `&self`.
                let rc = unsafe {
                    sys::ghostty_terminal_selection_contains(
                        self.raw,
                        sel.raw(),
                        pt,
                        &mut inside,
                    )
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

    fn format_grid_row(&self, tag: sys::GhosttyPointTag, row_y: u32) -> String {
        let mut line = String::new();
        self.visit_grid_row(tag, row_y, &mut |cell| {
            if cell.width == 0 {
                return;
            }
            line.push(cell.ch);
            for &z in cell.zerowidth {
                line.push(z);
            }
        });
        line.trim_end().to_owned()
    }

    /// Tracks DECSCUSR (`CSI Ps SP q`) across chunk boundaries without touching Ghostty dirty bits.
    fn observe_decscusr(&mut self, data: &[u8]) {
        for &b in data {
            if self.decscusr_buf.is_empty() {
                if b == 0x1b {
                    self.decscusr_buf.push(b);
                }
                continue;
            }
            if self.decscusr_buf.len() == 1 {
                if b == b'[' {
                    self.decscusr_buf.push(b);
                } else if b == b'c' {
                    self.cursor_shape = CursorShape::Block;
                    self.decscusr_buf.clear();
                } else if b == 0x1b {
                    self.decscusr_buf.clear();
                    self.decscusr_buf.push(0x1b);
                } else {
                    self.decscusr_buf.clear();
                }
                continue;
            }
            if self.decscusr_buf.len() >= 12 {
                self.decscusr_buf.clear();
                continue;
            }
            self.decscusr_buf.push(b);
            if b == b'q' {
                let len = self.decscusr_buf.len();
                if len >= 4 && self.decscusr_buf[len - 2] == b' ' {
                    let param = &self.decscusr_buf[2..len - 2];
                    let ps = if param.is_empty() {
                        Some(0u8)
                    } else if param.len() == 1 && param[0].is_ascii_digit() {
                        Some(param[0] - b'0')
                    } else {
                        None
                    };
                    if let Some(code) = ps {
                        self.cursor_shape = match code {
                            0..=2 => CursorShape::Block,
                            3 | 4 => CursorShape::Underline,
                            5 | 6 => CursorShape::Beam,
                            _ => self.cursor_shape,
                        };
                    }
                }
                self.decscusr_buf.clear();
            } else if !b.is_ascii_digit() && b != b' ' {
                self.decscusr_buf.clear();
                if b == 0x1b {
                    self.decscusr_buf.push(0x1b);
                }
            }
        }
    }
}

impl Drop for GhosttyTerminal {
    fn drop(&mut self) {
        // SAFETY: Clear userdata and free `GhosttyTerminal` before `self.callbacks` Box drops.
        unsafe {
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_USERDATA,
                ptr::null(),
            );
            sys::ghostty_terminal_free(self.raw);
        }
    }
}

fn resolve_vt_color(color: VtColor, palette: &VtPalette) -> Rgb {
    match color {
        VtColor::Rgb(rgb) => rgb,
        VtColor::Indexed(idx) if idx < 16 => palette.ansi[usize::from(idx)],
        VtColor::Indexed(idx) => resolve_xterm_256_color(idx),
    }
}

fn read_grid_ref_graphemes<'b>(
    gref: &sys::GhosttyGridRef,
    stack_cps: &mut [u32; 16],
    heap_cps: &mut Vec<u32>,
    zw_buf: &'b mut Vec<char>,
) -> (char, &'b [char]) {
    zw_buf.clear();
    let mut written = 0usize;
    // SAFETY: `stack_cps` is valid for `stack_cps.len()` `u32` elements.
    let rc = unsafe {
        sys::ghostty_grid_ref_graphemes(gref, stack_cps.as_mut_ptr(), stack_cps.len(), &mut written)
    };
    let slice: &[u32] = if rc == sys::GHOSTTY_SUCCESS {
        &stack_cps[..written.min(stack_cps.len())]
    } else if rc == sys::GHOSTTY_OUT_OF_SPACE && written > 0 {
        heap_cps.resize(written, 0);
        let mut written2 = 0usize;
        // SAFETY: `heap_cps` has exact `written` capacity.
        let rc2 = unsafe {
            sys::ghostty_grid_ref_graphemes(gref, heap_cps.as_mut_ptr(), heap_cps.len(), &mut written2)
        };
        if rc2 == sys::GHOSTTY_SUCCESS {
            &heap_cps[..written2.min(heap_cps.len())]
        } else {
            &[]
        }
    } else {
        &[]
    };

    let mut chars = slice.iter().filter_map(|&cp| char::from_u32(cp));
    let Some(first) = chars.next() else {
        return (' ', &[]);
    };
    zw_buf.extend(chars);
    (first, zw_buf.as_slice())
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
    // SAFETY: `userdata` is a valid `&mut CallbackState` owned by `GhosttyTerminal` for the
    // synchronous duration of `ghostty_terminal_vt_write`.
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
                state.pending_events.push(VtEvent::CwdChanged { path, host });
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
            if let Some(sig) = parse_unknown_osc_agent_signal(payload) {
                state.osc_agent_signal = Some(sig);
                state.pending_events.push(VtEvent::AgentActivity(sig));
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
                allowed = false;
                return;
            }
            allowed = true;
            if req.contents.is_null() || req.contents_len == 0 {
                state.pending_events.push(VtEvent::ClipboardStore(String::new()));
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
        });

        if let Some(reply_fn) = req.reply {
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
                id: ghostty_string_to_str(r.id).to_owned(),
                app: ghostty_string_to_str(r.app).to_owned(),
                title: ghostty_string_to_str(r.title).to_owned(),
                message: ghostty_string_to_str(r.message).to_owned(),
            };
            if status.state == ProgramStatusState::Clear {
                state.osc_agent_signal = None;
                state.last_program_status = None;
            } else {
                if let Some(sig) = status.to_agent_signal() {
                    state.osc_agent_signal = Some(sig);
                    state.pending_events.push(VtEvent::AgentActivity(sig));
                }
                state.last_program_status = Some(status.clone());
            }
            state.pending_events.push(VtEvent::ProgramStatus(status));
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
            if state.prompt_events.len() >= 256 {
                state.prompt_events.remove(0);
            }
            state.prompt_events.push(parsed.clone());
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
                state.sync_hold_started_ms = Some(state.current_now_ms);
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
            state.sync_hold_started_ms = None;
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
