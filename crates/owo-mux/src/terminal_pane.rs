//! VT100 terminal screen buffer & `stream.open` `socketpair` PTY I/O pane
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§3, 9).
//!
//! Connects directly to a local `AF_UNIX` `socketpair` FD handed off by `owod` `stream.open`
//! (`0%` hub CPU on the data path, strictly zero IP networking for Zone B1 compliance).

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;

use owo_ctl::agent_profile::AgentActivitySignal;
use owo_ctl::LayoutRect;

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::pty_transport::{PtyTransport, PTY_MAX_POLL_READ_BYTES};
use crate::render_target::{
    classify_glyph_fallback, push_pixel_scrollbar, render_glyph_fallback, CellGridStyle, ColorRgba,
    GlyphFallback, PixelScrollbarParams, Rect, RenderScene, SceneQuad, SceneText, TextAlign,
    Z_PANEL, PIXEL_SCROLLBAR_WIDTH,
};
pub use crate::terminal_input::{TerminalModifiers, TerminalMouseAction, TerminalMouseButton};
pub use crate::terminal_vt::{
    parse_osc7_cwd, resolve_terminal_color, validate_hyperlink_uri, AlacrittyVt, CellAttrs,
    CellView, CursorShape, CursorState, FeedMode, HyperlinkTarget, TermModes, TerminalColor,
    TerminalError, TerminalVt, UnderlineStyle, VtDamage, VtEvent, VtLineDamage, VtPaletteRgb,
    MAX_VIEWER_SCROLLBACK_BYTES, MAX_VIEWER_SCROLLBACK_LINES,
};
use crate::DisplayMode;

/// Exact height of the standalone `.v16-telemetry.v16-frame` strip in logical points.
pub const TELEMETRY_STRIP_HEIGHT: f64 = 30.0;

/// Exact backdrop-visible vertical gap between `.v16-main.v16-frame` and `.v16-telemetry.v16-frame`.
pub const TELEMETRY_STRIP_GAP: f64 = 8.0;

/// Cap on queued automated terminal query replies (`PtyWrite` / color / size) to prevent
/// unbounded memory growth if a noisy/detached PTY spams DSR/OSC queries.
const MAX_PENDING_PTY_WRITES: usize = 64 * 1024;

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

/// Owned snapshot of a single character cell inside the VT100 terminal grid,
/// materialized on demand from [`TerminalVt::visit_visible_row`] (zero persistent shadow grid).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: Option<TerminalColor>,
    pub bg: Option<TerminalColor>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub underline_style: UnderlineStyle,
    pub underline_color: Option<TerminalColor>,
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
            underline_style: UnderlineStyle::None,
            underline_color: None,
            strikethrough: false,
            hidden: false,
            inverse: false,
            wide_continuation: false,
            soft_wrap: false,
            hyperlink_id: None,
        }
    }
}

impl TerminalCell {
    fn from_view(view: CellView<'_>, hyperlink_id: Option<NonZeroU32>) -> Self {
        Self {
            ch: view.ch,
            fg: view.attrs.fg,
            bg: view.attrs.bg,
            bold: view.attrs.bold,
            dim: view.attrs.dim,
            italic: view.attrs.italic,
            underline: view.attrs.underline.is_underlined(),
            underline_style: view.attrs.underline,
            underline_color: view.attrs.underline_color,
            strikethrough: view.attrs.strikethrough,
            hidden: view.attrs.hidden,
            inverse: view.attrs.inverse,
            wide_continuation: view.width == 0,
            soft_wrap: view.attrs.soft_wrap,
            hyperlink_id,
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

/// Terminal screen buffer facade backed by a Seam 1 [`TerminalVt`] engine (`AlacrittyVt`)
/// with zero `viewport_cache` or `scrollback_cache` shadow mirrors.
#[derive(Debug)]
pub struct Vt100Screen {
    vt: AlacrittyVt,
    pending_pty_writes: VecDeque<u8>,
    pending_clipboard_store: Option<String>,
    selection: Option<TerminalSelection>,
}

impl Vt100Screen {
    /// Creates an infallible default `80x24` VT100 screen grid.
    #[must_use]
    pub fn default_80x24() -> Self {
        Self {
            vt: AlacrittyVt::default_80x24(),
            pending_pty_writes: VecDeque::new(),
            pending_clipboard_store: None,
            selection: None,
        }
    }

    /// Creates a blank VT100 screen grid (`cols >= 1`, `rows >= 1`).
    pub fn new(cols: u16, rows: u16) -> Result<Self, TerminalError> {
        Ok(Self {
            vt: AlacrittyVt::new(cols, rows)?,
            pending_pty_writes: VecDeque::new(),
            pending_clipboard_store: None,
            selection: None,
        })
    }

    /// Borrow the underlying Seam 1 [`TerminalVt`] implementation.
    #[must_use]
    pub const fn vt(&self) -> &AlacrittyVt {
        &self.vt
    }

    /// Mutably borrow the underlying Seam 1 [`TerminalVt`] implementation.
    pub fn vt_mut(&mut self) -> &mut AlacrittyVt {
        &mut self.vt
    }

    #[must_use]
    pub fn cols(&self) -> u16 {
        self.vt.cols()
    }

    /// Returns the latest native OSC `21337`/`7501` agent status notification observed on this PTY.
    #[must_use]
    pub fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
        self.vt.osc_agent_signal()
    }

    #[must_use]
    pub fn rows(&self) -> u16 {
        self.vt.rows()
    }

    /// Monotonic generation bumped once per committed grid/viewport mutation.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.vt.generation()
    }

    /// Drains and resets accumulated viewport damage from the VT engine.
    pub fn take_damage(&mut self) -> VtDamage {
        self.vt.take_damage()
    }

    #[must_use]
    pub fn cursor(&self) -> (u16, u16) {
        let cur = self.vt.cursor();
        (cur.row, cur.col)
    }

    /// Full OwO-owned cursor snapshot (position, shape, visibility, wide-cell span).
    #[must_use]
    pub fn cursor_state(&self) -> CursorState {
        self.vt.cursor()
    }

    /// Active OwO-owned terminal mode bitflags (`APP_CURSOR`, `ALT_SCREEN`, `KITTY_KEYBOARD_PROTOCOL`,
    /// `FOCUS_IN_OUT`, `MOUSE_MODE`, `SGR_MOUSE`, `BRACKETED_PASTE`, etc.).
    #[must_use]
    pub fn term_mode(&self) -> TermModes {
        self.vt.modes()
    }

    /// Active DECSCUSR cursor shape (`Block`, `Beam`, `Underline`, `HollowBlock`, `Hidden`).
    #[must_use]
    pub fn cursor_shape(&self) -> CursorShape {
        self.vt.cursor().shape
    }

    /// Updates the RGB color palette used to answer OSC 10/11/12/4 color queries.
    pub fn set_theme_colors(&mut self, theme: &ResolvedTheme) {
        self.vt.set_palette(VtPaletteRgb::from_theme(theme));
    }

    /// Returns `true` while a `?2026h` synchronized update frame is actively buffered.
    #[must_use]
    pub fn is_synchronized_update_active(&self) -> bool {
        self.vt.is_synchronized_update_active()
    }

    /// Flushes a `?2026h` synchronized update if its safety deadline (`150ms`) has elapsed.
    pub fn flush_expired_sync_update(&mut self) -> bool {
        let was_alt = self.in_alternate_screen();
        let prev_history = self.scrollback_len();
        let mut events = Vec::new();
        let flushed = self.vt.flush_expired_sync_update(&mut events);
        if flushed {
            self.apply_vt_events(events);
            self.reconcile_selection_after_mutation(was_alt, prev_history);
        }
        flushed
    }

    /// Immediately flushes any buffered `?2026h` synchronized update bytes to the screen grid.
    pub fn force_flush_sync_update(&mut self) {
        let was_alt = self.in_alternate_screen();
        let prev_history = self.scrollback_len();
        let mut events = Vec::new();
        self.vt.force_flush_sync_update(&mut events);
        self.apply_vt_events(events);
        self.reconcile_selection_after_mutation(was_alt, prev_history);
    }

    /// Drains all outbound terminal query replies (`PtyWrite`, OSC 10/11, `CSI 14/18 t`)
    /// generated by the VT engine so callers can flush them into the PTY write queue.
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
        self.vt.title()
    }

    pub(crate) fn cwd_host(&self) -> &str {
        self.vt.cwd_host()
    }

    /// Current working directory reported via `OSC 7;file://host/path`.
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.vt.cwd()
    }

    /// Returns the validated OSC-8 hyperlink URI attached to active grid cell `(row, col)`.
    #[must_use]
    pub fn cell_hyperlink(&self, row: u16, col: u16) -> Option<&str> {
        self.vt.active_cell_hyperlink(row, col)
    }

    /// Returns the validated OSC-8 hyperlink identity at absolute row `abs_row` and column `col`
    /// (including scrollback rows outside the viewport).
    pub(crate) fn cell_hyperlink_at_abs(
        &self,
        abs_row: usize,
        col: usize,
    ) -> Option<HyperlinkTarget> {
        self.vt.hyperlink_at_abs(abs_row, col)
    }

    /// Returns the validated OSC-8 hyperlink URI attached to visible viewport cell `(vis_row, col)`.
    #[must_use]
    pub fn viewport_cell_hyperlink(&self, vis_row: usize, col: u16) -> Option<String> {
        self.vt.viewport_cell_hyperlink_owned(vis_row, col)
    }

    #[must_use]
    pub fn bell_count(&self) -> u64 {
        self.vt.bell_count()
    }

    /// Returns `true` while the VT100 alternate screen buffer (`?1049h`/`?1047h`/`?47h`) is active.
    #[must_use]
    pub fn in_alternate_screen(&self) -> bool {
        self.vt.modes().contains(TermModes::ALT_SCREEN)
    }

    /// Returns `true` when DEC private cursor visibility (`?25h`) is enabled.
    #[must_use]
    pub fn cursor_visible(&self) -> bool {
        self.vt.modes().contains(TermModes::SHOW_CURSOR)
    }

    /// Returns `true` when DEC bracketed paste mode (`?2004h`) is enabled.
    #[must_use]
    pub fn bracketed_paste(&self) -> bool {
        self.vt.modes().contains(TermModes::BRACKETED_PASTE)
    }

    /// Returns `true` when X10/VT200 mouse click reporting (`?1000h`) is enabled.
    #[must_use]
    pub fn mouse_x10(&self) -> bool {
        self.vt.modes().contains(TermModes::MOUSE_REPORT_CLICK)
    }

    /// Returns `true` when SGR extended mouse coordinate encoding (`?1006h`) is enabled.
    #[must_use]
    pub fn mouse_sgr(&self) -> bool {
        self.vt.modes().contains(TermModes::SGR_MOUSE)
    }

    /// Returns `true` when any TUI mouse reporting mode (`?1000`/`?1002`/`?1003`) is enabled.
    #[must_use]
    pub fn mouse_reporting_enabled(&self) -> bool {
        self.vt.modes().intersects(TermModes::MOUSE_MODE)
    }

    /// Returns `true` when alternate-screen mouse-wheel translation (`?1007h`) should emit
    /// cursor keys (`ArrowUp`/`ArrowDown`) instead of scrolling local scrollback.
    #[must_use]
    pub fn alternate_scroll_enabled(&self) -> bool {
        let modes = self.vt.modes();
        modes.contains(TermModes::ALT_SCREEN)
            && !modes.intersects(TermModes::MOUSE_MODE)
            && modes.contains(TermModes::ALTERNATE_SCROLL)
    }

    /// Active 0-based inclusive DECSTBM scroll region `(top, bottom)`.
    #[must_use]
    pub fn scroll_region(&self) -> (u16, u16) {
        self.vt.scroll_region()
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
            self.cols(),
            self.rows(),
            self.term_mode(),
        )
    }

    /// Returns the active viewport cell selection, if any.
    #[must_use]
    pub const fn selection(&self) -> Option<TerminalSelection> {
        self.selection
    }

    /// Sets the active viewport cell selection, clamping endpoints to valid coordinates.
    pub fn set_selection(&mut self, selection: TerminalSelection) {
        let max_row = self.vt.total_row_count().saturating_sub(1);
        let max_col = self.cols().saturating_sub(1);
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

    /// Maps a visible viewport row (`0..self.rows()`) to its absolute buffer row index.
    #[must_use]
    pub fn visible_row_to_abs(&self, row_idx: usize) -> Option<usize> {
        self.vt.visible_row_to_abs(row_idx)
    }

    /// Zero-copy visitation of every cell in 0-based visible row `vis_row`.
    pub fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
        self.vt.visit_visible_row(vis_row, f);
    }

    /// Zero-copy visitation of every cell in absolute row `abs_row`.
    pub(crate) fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool {
        self.vt.visit_abs_row(abs_row, f)
    }

    /// Extracts trimmed lines for the active viewport selection, joined by `\n`.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let ((start_row, start_col), (end_row, end_col)) = sel.normalized();
        let max_row = self.vt.total_row_count().saturating_sub(1);
        let first_row = start_row.min(max_row);
        let last_row = end_row.min(max_row);
        let cols = usize::from(self.cols());
        if cols == 0 {
            return None;
        }
        let mut out = String::new();
        let mut content = false;

        for abs_row in first_row..=last_row {
            let c0 = if abs_row == first_row {
                usize::from(start_col).min(cols.saturating_sub(1))
            } else {
                0
            };
            let c1 = if abs_row == last_row {
                usize::from(end_col).min(cols.saturating_sub(1))
            } else {
                cols.saturating_sub(1)
            };
            let mut row_chars: Vec<(u16, u8, char, Vec<char>, bool)> = Vec::with_capacity(cols);
            if !self.vt.visit_abs_row(abs_row, &mut |cell| {
                row_chars.push((
                    cell.col,
                    cell.width,
                    cell.ch,
                    cell.zerowidth.to_vec(),
                    cell.attrs.soft_wrap,
                ));
            }) || row_chars.is_empty()
            {
                continue;
            }
            let row_len = row_chars.len();
            let c0 = c0.min(row_len.saturating_sub(1));
            let c1 = c1.min(row_len.saturating_sub(1));
            let wrapped = abs_row < last_row && row_chars[row_len - 1].4;
            let start = if row_chars[c0].1 == 0 {
                c0.saturating_sub(1)
            } else {
                c0
            };
            let mut raw = String::new();
            for item in &row_chars[start..=c1] {
                if item.1 == 0 {
                    continue;
                }
                raw.push(item.2);
                for &zch in &item.3 {
                    raw.push(zch);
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

    /// Returns up to `max_lines` most recent primary scrollback lines (oldest to newest),
    /// computed on demand directly from the VT grid.
    #[must_use]
    pub fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String> {
        self.vt.recent_scrollback_tail(max_lines)
    }

    /// Materializes primary scrollback lines on demand (zero persistent `scrollback_cache` mirror).
    #[must_use]
    pub fn scrollback(&self) -> VecDeque<String> {
        let len = self.vt.scrollback_len();
        if len == 0 {
            return VecDeque::new();
        }
        self.vt.recent_scrollback_tail(len).into()
    }

    /// Number of retained scrollback lines in the primary history buffer.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        self.vt.scrollback_len()
    }

    /// Approximate retained scrollback memory footprint in bytes (capped at `MAX_VIEWER_SCROLLBACK_BYTES`).
    #[must_use]
    pub fn scrollback_bytes(&self) -> usize {
        self.vt.scrollback_bytes()
    }

    /// Current scrollback viewport offset (`0` = pinned to live bottom, `> 0` = scrolled up).
    #[must_use]
    pub fn scroll_offset(&self) -> usize {
        self.vt.scroll_offset()
    }

    /// Scrolls the viewport up (`delta > 0`) into scrollback or down (`delta < 0`) toward live bottom.
    pub fn scroll_lines(&mut self, delta: isize) {
        self.vt.scroll_lines(delta);
    }

    /// Pins the terminal viewport back to the live bottom (`scroll_offset = 0`).
    pub fn scroll_to_bottom(&mut self) {
        self.vt.scroll_to_bottom();
    }

    /// Clears visible grid contents, saved scrollback history, and selection on the primary
    /// screen, resetting DECSTBM and cursor to `(0, 0)`. No-op while alternate screen is active.
    pub fn clear_scrollback(&mut self) {
        if self.in_alternate_screen() {
            return;
        }
        self.vt.clear_scrollback();
        self.selection = None;
    }

    /// Materializes visible row `row_idx` (`0..self.rows()`) on demand via [`Self::visit_visible_row`].
    #[must_use]
    pub fn viewport_row_cells(&self, row_idx: usize) -> Option<Vec<TerminalCell>> {
        if row_idx >= usize::from(self.rows()) {
            return None;
        }
        let mut out = Vec::with_capacity(usize::from(self.cols()));
        let mut seen_uris: Vec<String> = Vec::new();
        self.vt.visit_visible_row(row_idx, &mut |view| {
            let link_id = view.hyperlink_uri.and_then(|uri| {
                let idx = if let Some(pos) = seen_uris.iter().position(|u| u == uri) {
                    pos
                } else {
                    seen_uris.push(uri.to_owned());
                    seen_uris.len() - 1
                };
                u32::try_from(idx + 1).ok().and_then(NonZeroU32::new)
            });
            out.push(TerminalCell::from_view(view, link_id));
        });
        Some(out)
    }

    /// Materializes all `rows` visible grid rows on demand (zero persistent `viewport_cache` mirror).
    #[must_use]
    pub fn visible_viewport_rows(&self) -> Vec<Vec<TerminalCell>> {
        let rows = usize::from(self.rows());
        let mut out = Vec::with_capacity(rows);
        for r in 0..rows {
            if let Some(row) = self.viewport_row_cells(r) {
                out.push(row);
            }
        }
        out
    }

    #[must_use]
    pub fn line_text(&self, row: u16) -> Option<String> {
        self.vt.line_text(row)
    }

    /// Returns visible screen lines with trailing spaces preserved up to the cursor on the active line.
    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        self.vt.visible_lines()
    }

    /// Resizes the VT100 grid with full reflow and scrollback preservation.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
        self.vt.resize(cols, rows)?;
        if let Some(sel) = self.selection {
            self.set_selection(sel);
        }
        Ok(())
    }

    /// Feeds raw VT100/UTF-8 bytes from a PTY `socketpair` into the VT engine.
    pub fn feed_bytes(&mut self, data: &[u8]) {
        self.feed_bytes_with_mode(data, FeedMode::Live);
    }

    /// Feeds historical scrollback bytes into the VT engine while discarding terminal query
    /// replies (`DSR`/`DA1`/`DA2`/`Kitty`/`OSC 10-12`/`CSI 14-18 t`) and stale `OSC 52` clipboard
    /// writes so session reattach never injects stale replies into live PTY stdin or overwrites clipboard.
    pub fn feed_replay_bytes(&mut self, data: &[u8]) {
        self.feed_bytes_with_mode(data, FeedMode::Replay);
    }

    /// Feeds bytes under an explicit [`FeedMode`] (`Live` or `Replay`).
    pub fn feed_bytes_with_mode(&mut self, data: &[u8], mode: FeedMode) {
        let was_alt = self.in_alternate_screen();
        let prev_history = self.scrollback_len();
        let mut events = Vec::new();
        self.vt.feed_bytes(data, mode, &mut events);
        self.apply_vt_events(events);
        if !self.is_synchronized_update_active() {
            self.reconcile_selection_after_mutation(was_alt, prev_history);
        }
    }

    fn push_pty_reply(&mut self, bytes: &[u8]) {
        if self.pending_pty_writes.len().saturating_add(bytes.len()) <= MAX_PENDING_PTY_WRITES {
            self.pending_pty_writes.extend(bytes);
        }
    }

    fn apply_vt_events(&mut self, events: Vec<VtEvent>) {
        for event in events {
            match event {
                VtEvent::PtyWrite(bytes) => self.push_pty_reply(&bytes),
                VtEvent::ClipboardStore(text) => {
                    self.pending_clipboard_store = Some(text);
                }
                VtEvent::TitleChanged(_)
                | VtEvent::CwdChanged { .. }
                | VtEvent::Bell
                | VtEvent::AgentActivity(_) => {}
            }
        }
    }

    fn reconcile_selection_after_mutation(&mut self, was_alt: bool, prev_history: usize) {
        let now_alt = self.in_alternate_screen();
        if was_alt != now_alt || (!now_alt && self.scrollback_len() < prev_history) {
            self.selection = None;
        }
    }
}

/// Interactive VT100 terminal pane backed by an `owod` `stream.open` `AF_UNIX` `socketpair`.
#[derive(Debug)]
pub struct PtyStreamTerminal {
    session_id: String,
    session_name: String,
    screen: Vt100Screen,
    transport: PtyTransport,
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
            transport: PtyTransport::new(),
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
            transport: PtyTransport::new(),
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
            transport: PtyTransport::new(),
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
            transport: PtyTransport::new(),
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

    /// Borrow the underlying [`PtyTransport`].
    #[must_use]
    pub const fn transport(&self) -> &PtyTransport {
        &self.transport
    }

    /// Mutably borrow the underlying [`PtyTransport`].
    pub fn transport_mut(&mut self) -> &mut PtyTransport {
        &mut self.transport
    }

    /// Attaches a `stream.open` `socketpair` `UnixStream` in non-blocking mode for raw VT100 I/O.
    pub fn attach_stream(&mut self, stream: UnixStream) -> Result<(), TerminalError> {
        self.transport.attach(stream)?;
        let palette = self.screen.vt().palette();
        let mut fresh = Vt100Screen::new(self.screen.cols(), self.screen.rows())?;
        fresh.vt_mut().set_palette(palette);
        self.screen = fresh;
        Ok(())
    }

    pub fn detach_stream(&mut self) {
        self.transport.detach();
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

    /// Clears visible grid contents, saved scrollback history, and selection on the primary
    /// screen, resetting DECSTBM and cursor to `(0, 0)`. No-op while alternate screen is active.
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
        self.transport.pending_outbound_len()
    }

    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.transport.is_attached()
    }

    /// Returns the raw Unix file descriptor of the attached PTY `socketpair`, if any.
    #[must_use]
    pub fn attached_fd(&self) -> Option<i32> {
        self.transport.attached_fd()
    }

    #[must_use]
    pub const fn link_state(&self) -> SessionLinkState {
        self.transport.link_state()
    }

    pub fn set_link_state(&mut self, state: SessionLinkState) {
        self.transport.set_link_state(state);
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
            self.transport.enqueue_outbound(&replies);
        }
    }

    /// Drains as many queued outbound bytes as the non-blocking PTY socket accepts without
    /// ever dropping unwritten bytes on `WouldBlock`.
    pub fn flush_outbound(&mut self) -> Result<usize, TerminalError> {
        self.transport.flush_outbound()
    }

    /// Enqueues interactive user keystrokes or pastes into the non-truncating outbound PTY queue
    /// and flushes immediately while preserving any `WouldBlock` remainder for subsequent polls.
    pub fn send_input(&mut self, bytes: &[u8]) -> Result<usize, TerminalError> {
        if !self.transport.is_attached() {
            return Err(TerminalError::NotAttached);
        }
        self.enqueue_screen_pty_replies();
        self.transport.send(bytes)
    }

    /// Drains all currently readable bytes from the non-blocking `socketpair` into one coalesced
    /// buffer before feeding the VT engine once (eliminating per-chunk rebuild amplification),
    /// flushes expired `?2026` synchronized updates, and writes back queued outbound bytes and
    /// `PtyWrite` terminal query replies.
    pub fn poll_output(&mut self) -> Result<usize, TerminalError> {
        if !self.transport.is_attached() {
            let flushed_sync = self.screen.flush_expired_sync_update();
            return Ok(usize::from(flushed_sync));
        }
        self.enqueue_screen_pty_replies();
        if self.transport.pending_outbound_len() > 0 {
            let _ = self.transport.flush_outbound()?;
            if !self.transport.is_attached() {
                return Ok(0);
            }
        }

        let mut coalesced = Vec::new();
        let drain_res = self
            .transport
            .drain_readable(&mut coalesced, PTY_MAX_POLL_READ_BYTES);
        let total = coalesced.len();
        if !coalesced.is_empty() {
            self.screen.feed_bytes(&coalesced);
        }
        let flushed_sync = self.screen.flush_expired_sync_update();

        drain_res?;
        if self.transport.is_attached() {
            self.enqueue_screen_pty_replies();
            if self.transport.pending_outbound_len() > 0 {
                let _ = self.transport.flush_outbound()?;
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
        self.telemetry.link_offline || self.transport.link_state() != SessionLinkState::Connected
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
                    self.transport.link_state(),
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
    has_hyperlink: bool,
}

fn effective_cell_style(
    view: &CellView<'_>,
    is_solid_block_cursor: bool,
    theme: &ResolvedTheme,
) -> ResolvedCellStyle {
    let t = &theme.tokens;
    let attrs = &view.attrs;
    let underline = attrs.underline.is_underlined();
    let has_hyperlink = view.hyperlink_uri.is_some();
    if is_solid_block_cursor {
        return ResolvedCellStyle {
            fg: contrast_on(t.accent),
            bg: None,
            bold: attrs.bold,
            dim: false,
            italic: attrs.italic,
            underline,
            strikethrough: attrs.strikethrough,
            has_hyperlink,
        };
    }
    let default_fg = if has_hyperlink { t.accent } else { t.text };
    let base_fg = attrs
        .fg
        .map_or(default_fg, |c| resolve_terminal_color(c, theme));
    let base_bg = attrs.bg.map(|c| resolve_terminal_color(c, theme));
    if attrs.inverse {
        ResolvedCellStyle {
            fg: base_bg.unwrap_or(t.term_bg),
            bg: Some(base_fg),
            bold: attrs.bold,
            dim: attrs.dim,
            italic: attrs.italic,
            underline,
            strikethrough: attrs.strikethrough,
            has_hyperlink,
        }
    } else {
        ResolvedCellStyle {
            fg: base_fg,
            bg: base_bg,
            bold: attrs.bold,
            dim: attrs.dim,
            italic: attrs.italic,
            underline,
            strikethrough: attrs.strikethrough,
            has_hyperlink,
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

struct ActiveRun {
    start_col: usize,
    end_col: usize,
    style: ResolvedCellStyle,
    hyperlink_uri: Option<String>,
    text: String,
    fallback_quad_cols: Vec<(usize, char)>,
    /// Tracks the byte length and end column of the last non-blank character in a plain run
    /// so trailing unstyled spaces are trimmed without allocating a shadow row buffer.
    trimmed_text_len: usize,
    trimmed_end_col: usize,
}

impl ActiveRun {
    fn flush(
        self,
        row_idx: usize,
        row_y: f64,
        grid_x: f64,
        grid_right: f64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let has_underline = self.style.underline || self.hyperlink_uri.is_some();
        let preserve_trailing_spaces = self.style.bg.is_some()
            || has_underline
            || self.style.strikethrough
            || self.hyperlink_uri.is_some();
        let effective_end_col = if preserve_trailing_spaces {
            self.end_col
        } else {
            self.trimmed_end_col
        };
        if effective_end_col <= self.start_col {
            return;
        }
        let run_x = grid_x + (self.start_col as f64) * TERM_CELL_WIDTH;
        let raw_w = ((effective_end_col - self.start_col) as f64) * TERM_CELL_WIDTH;
        let clipped_w = raw_w.min((grid_right - run_x).max(0.0));

        if let Some(bg_color) = self.style.bg {
            if clipped_w > 0.0 {
                scene.push_quad(
                    SceneQuad::new(
                        format!("term_bg_{row_idx}_{}", self.start_col),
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

        for (fcol, fch) in self.fallback_quad_cols {
            let fx = grid_x + (fcol as f64) * TERM_CELL_WIDTH;
            let fw = TERM_CELL_WIDTH.min((grid_right - fx).max(0.0));
            if fw > 0.0 {
                let _ = render_glyph_fallback(
                    fch,
                    Rect::new(fx, row_y, fw, TERM_LINE_HEIGHT),
                    self.style.fg,
                    &format!("term_glyph_{row_idx}_{fcol}"),
                    Z_PANEL,
                    scene,
                );
            }
        }

        let mut text = self.text;
        if !preserve_trailing_spaces && self.trimmed_text_len < text.len() {
            text.truncate(self.trimmed_text_len);
        }
        if text.chars().any(|c| c != ' ') || has_underline || self.style.strikethrough {
            let grid_style = CellGridStyle::new(TERM_CELL_WIDTH as f32)
                .with_italic(self.style.italic)
                .with_dim(self.style.dim)
                .with_underline(has_underline)
                .with_strikethrough(self.style.strikethrough);
            scene.push_text(
                SceneText::cell_grid(
                    format!("term_run_{row_idx}_{}", self.start_col),
                    Rect::new(run_x, row_y, clipped_w.max(1.0), TERM_LINE_HEIGHT),
                    text,
                    TERM_FONT_SIZE,
                    self.style.bold,
                    self.style.fg,
                    grid_style,
                )
                .with_z_layer(Z_PANEL),
            );
        }

        if let Some(uri) = self.hyperlink_uri {
            if clipped_w > 0.0 {
                let mut extra = serde_json::Map::new();
                extra.insert("uri".into(), serde_json::Value::String(uri));
                hit_rects.push(LayoutRect {
                    id: format!("term_link_{row_idx}_{}", self.start_col),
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
    let cur_state = screen.cursor_state();
    let cur_row = cur_state.row.min(screen.rows().saturating_sub(1));
    let cur_col = cur_state.col.min(screen.cols().saturating_sub(1));
    let live_cursor = screen.scroll_offset() == 0;
    let cursor_shape = cur_state.shape;
    let show_cursor = live_cursor && cur_state.visible && cursor_shape != CursorShape::Hidden;
    let solid_block_cursor = viewport_focused && cursor_shape == CursorShape::Block;

    let is_empty_buffer = live_cursor
        && !screen.in_alternate_screen()
        && screen.scrollback_len() == 0
        && {
            let mut empty = true;
            for idx in 0..row_count {
                screen.visit_visible_row(idx, &mut |c| {
                    if empty
                        && (c.ch != ' '
                            || c.attrs.fg.is_some()
                            || c.attrs.bg.is_some()
                            || c.attrs.bold
                            || c.attrs.dim
                            || c.attrs.italic
                            || c.attrs.underline.is_underlined()
                            || c.attrs.strikethrough
                            || c.attrs.inverse
                            || c.hyperlink_uri.is_some())
                    {
                        empty = false;
                    }
                });
                if !empty {
                    break;
                }
            }
            empty
        };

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

        let is_cursor_row = show_cursor && row_idx == usize::from(cur_row);
        let cursor_col_idx = usize::from(cur_col);
        let cursor_is_wide = is_cursor_row && cur_state.wide;

        let mut active_run: Option<ActiveRun> = None;
        screen.visit_visible_row(row_idx, &mut |cell| {
            let col = usize::from(cell.col);
            let cell_x = grid_x + (col as f64) * TERM_CELL_WIDTH;
            if cell_x >= grid_right {
                return;
            }
            let is_cur = solid_block_cursor
                && is_cursor_row
                && (col == cursor_col_idx || (cursor_is_wide && col == cursor_col_idx + 1));
            let style = effective_cell_style(&cell, is_cur, theme);

            let style_matches = active_run.as_ref().is_some_and(|run| {
                run.style == style && run.hyperlink_uri.as_deref() == cell.hyperlink_uri
            });
            if !style_matches {
                if let Some(prev) = active_run.take() {
                    prev.flush(row_idx, row_y, grid_x, grid_right, scene, hit_rects);
                }
                // Never start a text run on an orphaned wide continuation spacer.
                if cell.width == 0 {
                    return;
                }
                active_run = Some(ActiveRun {
                    start_col: col,
                    end_col: col,
                    style,
                    hyperlink_uri: cell.hyperlink_uri.map(str::to_owned),
                    text: String::new(),
                    fallback_quad_cols: Vec::new(),
                    trimmed_text_len: 0,
                    trimmed_end_col: col,
                });
            }

            if let Some(run) = active_run.as_mut() {
                run.end_col = col + 1;
                if cell.width == 0 {
                    run.trimmed_end_col = col + 1;
                    return;
                }
                if cell.attrs.hidden {
                    run.text.push(' ');
                    if cell.width == 2 {
                        run.text.push(' ');
                    }
                    return;
                }
                match classify_glyph_fallback(cell.ch) {
                    GlyphFallback::RenderedQuads => {
                        run.fallback_quad_cols.push((col, cell.ch));
                        run.text.push(' ');
                        run.trimmed_text_len = run.text.len();
                        run.trimmed_end_col = col + usize::from(cell.width.max(1));
                    }
                    GlyphFallback::Substitute(sub) => {
                        run.text.push(sub);
                        if sub != ' ' {
                            run.trimmed_text_len = run.text.len();
                            run.trimmed_end_col = col + usize::from(cell.width.max(1));
                        }
                    }
                    GlyphFallback::Native => {
                        run.text.push(cell.ch);
                        for &zch in cell.zerowidth {
                            run.text.push(zch);
                        }
                        if cell.ch != ' ' || !cell.zerowidth.is_empty() {
                            run.trimmed_text_len = run.text.len();
                            run.trimmed_end_col = col + usize::from(cell.width.max(1));
                        }
                    }
                }
            }
        });
        if let Some(prev) = active_run.take() {
            prev.flush(row_idx, row_y, grid_x, grid_right, scene, hit_rects);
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
            .viewport_row_cells(0)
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
