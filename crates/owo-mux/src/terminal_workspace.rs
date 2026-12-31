//! Terminal session workspace: one [`TerminalSession`] per PTY, owned by [`TerminalWorkspace`].
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§3, 9).
//!
//! Connects directly to a local `AF_UNIX` `socketpair` FD handed off by `owod` `stream.open`
//! (`0%` hub CPU on the data path, strictly zero IP networking for Zone B1 compliance).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use owo_ctl::LayoutRect;

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::pty_pool::{PtyPoolHandle, PtyWorkerPool, SessionSlot};
pub use crate::pty_transport::{
    MAX_FRAMED_REPLAY_BYTES, PTY_REPLAY_HEADER_LEN, PTY_REPLAY_HEADER_MAGIC,
    PTY_REPLAY_HEADER_VERSION, ReplayFrameDecoder,
};
use crate::pty_transport::{PTY_MAX_POLL_READ_BYTES, PtyTransport};
use crate::raster::{TerminalCellMetrics, terminal_pixel_dims_with_metrics};
use crate::render_target::{
    ColorRgba, PIXEL_SCROLLBAR_WIDTH, PixelScrollbarParams, Rect, RenderScene, SceneQuad,
    SceneText, TextAlign, Z_PANEL, push_pixel_scrollbar,
};
use crate::terminal_input::{
    TerminalKey, TerminalKeyEventKind, encode_focus_event, encode_key_event, is_appkit_function_pua,
};
pub use crate::terminal_input::{TerminalModifiers, TerminalMouseAction, TerminalMouseButton};
use crate::terminal_link::{link_at_slot, same_link_target_slot};
use crate::terminal_surface::{
    OwOMetalSurface, SurfaceScrollAction, grid_dims_for_content_rect, main_frame_rect,
    sanitize_pane, telemetry_frame_rect,
};
use crate::terminal_vt::{
    CellView, FeedMode, GhosttyVt, TermModes, UnderlineStyle, VtEvent, sanitize_terminal_title,
    vt_palette_from_theme,
};
pub use crate::terminal_vt::{
    MAX_VIEWER_SCROLLBACK_BYTES, ProgramStatus, ProgramStatusKind, ProgramStatusState,
    ProgressReport, ProgressState, Rgb, SemanticPromptEvent, SemanticPromptKind, SessionResume,
    TerminalColor, TerminalError, parse_osc7_cwd, validate_hyperlink_uri,
};

/// Cap on queued automated terminal query replies (`PtyWrite` / color / size) to prevent
/// unbounded memory growth if a noisy/detached PTY spams DSR/OSC queries.
const MAX_PENDING_PTY_WRITES: usize = 64 * 1024;

/// Maximum Unicode scalar characters retained for OSC 0/2/133/7501 dynamic activity titles.
const MAX_TERMINAL_TITLE_CHARS: usize = 96;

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
/// materialized on demand from [`GhosttyVt::visit_visible_row`] (zero persistent shadow grid).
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
        }
    }
}

impl TerminalCell {
    fn from_view(view: CellView<'_>) -> Self {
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
        }
    }
}

/// Structured PTY resize request ready for `service.call("ptyd", "session_resize", ...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeRequest {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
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
fn format_pty_paste(text: &str, bracketed: bool) -> Vec<u8> {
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

pub(crate) use crate::terminal_surface::contrast_on;
pub use crate::terminal_surface::{TerminalRenderOptions, TerminalSelection};

/// Interactive VT100 terminal session backed by an `owod` `stream.open` `AF_UNIX` `socketpair`.
#[derive(Debug)]
pub struct TerminalSession {
    session_id: String,
    session_name: String,
    surface: OwOMetalSurface,
    pending_pty_writes: VecDeque<u8>,
    pending_clipboard_store: Option<String>,
    pending_cwd_change: Option<(String, String)>,
    active_command: Option<String>,
    title_signal_dirty: bool,
    transport: PtyTransport,
    replay_decoder: ReplayFrameDecoder,
    pool_handle: Option<PtyPoolHandle>,
    last_seen_bg_gen: u64,
    last_resize: Option<ResizeRequest>,
    telemetry: TelemetryStripData,
    cpu_cluster_pcts: Option<(u8, u8)>,
    show_agent_gauges: bool,
}

impl TerminalSession {
    fn from_vt(session_id: impl Into<String>, vt: GhosttyVt) -> Self {
        let session_id = session_id.into();
        Self {
            session_name: session_id.clone(),
            session_id,
            surface: OwOMetalSurface::new(vt),
            pending_pty_writes: VecDeque::new(),
            pending_clipboard_store: None,
            pending_cwd_change: None,
            active_command: None,
            title_signal_dirty: false,
            transport: PtyTransport::new(),
            replay_decoder: ReplayFrameDecoder::Live,
            pool_handle: None,
            last_seen_bg_gen: 0,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            cpu_cluster_pcts: None,
            show_agent_gauges: false,
        }
    }

    fn blank_vt(session_id: impl Into<String>, cols: u16, rows: u16) -> Self {
        match GhosttyVt::new(cols, rows) {
            Ok(vt) => Self::from_vt(session_id, vt),
            Err(_) => Self::from_vt(session_id, GhosttyVt::default_80x24()),
        }
    }

    fn reset_vt_preserving_view(&mut self) -> Result<(), TerminalError> {
        let palette = self.surface.with_vt(GhosttyVt::palette);
        let grid_rect = self.surface.grid_content_rect();
        let metrics = self.surface.cell_metrics();
        let cols = self.cols();
        let rows = self.rows();
        self.surface = OwOMetalSurface::new(GhosttyVt::new(cols, rows)?);
        self.surface.with_vt_mut(|vt| vt.set_palette(palette));
        self.surface.set_grid_content_rect(grid_rect);
        self.surface.set_cell_metrics(metrics);
        self.pending_pty_writes.clear();
        self.pending_clipboard_store = None;
        self.pending_cwd_change = None;
        self.active_command = None;
        self.title_signal_dirty = false;
        Ok(())
    }

    /// Executes `f` while holding the underlying [`GhosttyVt`] mutex once.
    pub fn with_vt<R>(&self, f: impl FnOnce(&GhosttyVt) -> R) -> R {
        self.surface.with_vt(f)
    }

    /// Executes `f` while holding the underlying [`GhosttyVt`] mutex once.
    pub fn with_vt_mut<R>(&mut self, f: impl FnOnce(&mut GhosttyVt) -> R) -> R {
        self.surface.with_vt_mut(f)
    }

    /// Creates an infallible default `80x24` terminal session for initial shell boot.
    #[must_use]
    fn default_80x24(session_id: impl Into<String>) -> Self {
        let session_id = session_id.into();
        let mut session = Self::blank_vt(session_id.clone(), 80, 24);
        session.feed_bytes(
            format!(
                "$ owo session attach {session_id}\r\n[OK] attached via stream.open socketpair (0% hub CPU)\r\n$ "
            )
            .as_bytes(),
        );
        session
    }

    pub fn new(session_id: impl Into<String>, cols: u16, rows: u16) -> Result<Self, TerminalError> {
        let session_id = session_id.into();
        let mut session = Self::from_vt(session_id.clone(), GhosttyVt::new(cols, rows)?);
        session.feed_bytes(
            format!(
                "$ owo session attach {session_id}\r\n[OK] attached via stream.open socketpair (0% hub CPU)\r\n$ "
            )
            .as_bytes(),
        );
        Ok(session)
    }

    /// Creates a completely blank `80x24` terminal session for live mode (`OwO-Workshop/owo-core-v2#95`)
    /// with zero seeded demo lines, streaming 100% real `owo-ptyd` bytes once attached.
    #[must_use]
    fn default_empty_80x24(session_id: impl Into<String>) -> Self {
        Self::blank_vt(session_id, 80, 24)
    }

    /// Creates a completely blank `cols x rows` terminal session for live mode with zero seeded lines.
    pub fn new_empty(
        session_id: impl Into<String>,
        cols: u16,
        rows: u16,
    ) -> Result<Self, TerminalError> {
        Ok(Self::from_vt(session_id, GhosttyVt::new(cols, rows)?))
    }

    /// Borrows the Seam 2 [`OwOMetalSurface`] owning viewport interaction state.
    #[must_use]
    pub const fn surface(&self) -> &OwOMetalSurface {
        &self.surface
    }

    /// Mutably borrows the Seam 2 [`OwOMetalSurface`].
    pub fn surface_mut(&mut self) -> &mut OwOMetalSurface {
        &mut self.surface
    }

    /// Attaches a `stream.open` `socketpair` `UnixStream` in non-blocking mode for raw VT100 I/O.
    #[cfg(test)]
    fn attach_stream(&mut self, stream: UnixStream) -> Result<(), TerminalError> {
        self.attach_stream_with_decoder(stream, ReplayFrameDecoder::Live)
    }

    /// Attaches a `stream.open` `socketpair` `UnixStream` with an explicit [`ReplayFrameDecoder`]
    /// (`pty-framed.<session_id>` `OWOR` v1 replay boundary or legacy raw stream).
    pub fn attach_stream_with_decoder(
        &mut self,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
    ) -> Result<(), TerminalError> {
        if let Some(handle) = self.pool_handle.take() {
            handle.detach();
        }
        self.transport.attach(stream)?;
        self.reset_vt_preserving_view()?;
        self.replay_decoder = decoder;
        self.last_seen_bg_gen = 0;
        Ok(())
    }

    /// Attaches `stream` + `decoder` to a [`PtyWorkerPool`] shard, feeding `initial_bytes`
    /// either through `decoder` (`initial_is_raw_replay == false`) or directly in
    /// `FeedMode::Replay` (`initial_is_raw_replay == true`) atomically before shard registration.
    fn attach_stream_pooled_with_initial(
        &mut self,
        pool: &Arc<PtyWorkerPool>,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
        initial_is_raw_replay: bool,
        is_active: bool,
    ) -> Result<(), TerminalError> {
        if let Some(handle) = self.pool_handle.take() {
            handle.detach();
        }
        self.transport.detach();
        self.reset_vt_preserving_view()?;
        let slot = Arc::clone(self.slot());
        let handle = pool.attach_session_with_initial(
            &self.session_id,
            slot,
            stream,
            decoder,
            initial_bytes,
            initial_is_raw_replay,
            is_active,
        )?;
        self.sync_from_slot();
        self.transport.set_link_state(SessionLinkState::Connected);
        self.pool_handle = Some(handle);
        self.replay_decoder = ReplayFrameDecoder::Live;
        self.last_seen_bg_gen = 0;
        Ok(())
    }

    /// Returns the shared [`SessionSlot`] backing this terminal screen.
    #[must_use]
    fn slot(&self) -> &Arc<SessionSlot> {
        self.surface.slot()
    }
    /// Reassemble only actual soft wraps, including adjacent off-screen scrollback rows.
    #[must_use]
    pub fn link_at(&self, row: u16, col: u16) -> Option<String> {
        link_at_slot(self.slot(), row, col)
    }
    /// Returns `true` when visible cells `a` and `b` land on the same link target.
    #[must_use]
    pub fn same_link_target(&self, a: (u16, u16), b: (u16, u16)) -> bool {
        same_link_target_slot(self.slot(), a, b)
    }
    /// Drains queued [`VtEvent`]s emitted by a [`PtyWorkerPool`] shard, refreshes cached metadata,
    /// and reconciles viewport selection/search state.
    fn sync_from_slot(&mut self) {
        let mut events = Vec::new();
        self.surface.slot().drain_events(&mut events);
        if !events.is_empty() {
            self.apply_vt_events(events);
        }
        let changes = self.surface.reconcile_external_vt_mutation();
        if changes.title_or_status_changed {
            self.title_signal_dirty = true;
        }
        if changes.cwd_changed && self.pending_cwd_change.is_none() {
            if let Some(cwd) = self.surface.cwd().map(str::to_owned) {
                let host = self.surface.cwd_host().to_owned();
                self.pending_cwd_change = Some((cwd, host));
            }
        }
    }
    #[must_use]
    fn cols(&self) -> u16 {
        self.surface.with_vt(GhosttyVt::cols)
    }
    /// Returns the latest structured Rex `OSC 7501` / `OSC 21337` program status report, if active.
    #[must_use]
    fn last_program_status(&self) -> Option<&ProgramStatus> {
        self.surface.last_program_status()
    }
    /// Returns the latest validated `OSC 7577` session resume metadata, if active.
    #[must_use]
    #[cfg(test)]
    fn last_session_resume(&self) -> Option<&SessionResume> {
        self.surface.last_session_resume()
    }
    #[must_use]
    fn rows(&self) -> u16 {
        self.surface.with_vt(GhosttyVt::rows)
    }
    #[must_use]
    #[cfg(test)]
    fn cursor(&self) -> (u16, u16) {
        let cur = self.surface.with_vt(GhosttyVt::cursor);
        (cur.row, cur.col)
    }
    /// Returns `true` while a `?2026h` synchronized update frame is actively buffered.
    #[must_use]
    #[cfg(test)]
    fn is_synchronized_update_active(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::is_synchronized_update_active)
    }
    /// Flushes a `?2026h` synchronized update if its safety deadline (`150ms`) has elapsed.
    fn flush_expired_sync_update(&mut self) -> bool {
        let mut events = Vec::new();
        let flushed = self.surface.flush_expired_sync_update(&mut events);
        if flushed {
            self.apply_vt_events(events);
        }
        flushed
    }
    /// Drains all outbound terminal query replies (`PtyWrite`, OSC 10/11, `CSI 14/18 t`)
    /// generated by the VT engine so callers can flush them into the PTY write queue.
    pub fn take_pending_pty_writes(&mut self) -> Vec<u8> {
        self.pending_pty_writes.drain(..).collect()
    }
    /// Returns `true` when terminal query replies are waiting to be written back to the PTY.
    #[must_use]
    fn has_pending_pty_writes(&self) -> bool {
        !self.pending_pty_writes.is_empty()
    }
    /// Drains the latest OSC 52 clipboard payload emitted by the terminal application, if any.
    pub fn take_pending_clipboard_store(&mut self) -> Option<String> {
        self.pending_clipboard_store.take()
    }
    /// Drains the latest OSC 7 `(path, host)` working-directory change emitted by the terminal, if any.
    fn take_pending_cwd_change(&mut self) -> Option<(String, String)> {
        self.pending_cwd_change.take()
    }
    /// Returns `true` (and clears the flag) when an OSC 0/2 title, OSC 7501 status, or OSC 133
    /// command event updated this screen since the previous sync (zero-alloc steady state).
    fn take_pending_title_signal_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.title_signal_dirty, false)
    }
    /// Latest active command string reported via `OSC 133;B/C`, cleared on `OSC 133;A/D` or reset.
    #[must_use]
    pub fn active_command(&self) -> Option<&str> {
        self.active_command.as_deref()
    }
    /// Active `OSC 7501` / `OSC 21337` program status title when non-Clear and non-empty.
    #[must_use]
    fn active_program_title(&self) -> Option<&str> {
        let ps = self.last_program_status()?;
        if ps.state == ProgramStatusState::Clear {
            return None;
        }
        let trimmed = ps.title.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }
    /// Derives a sanitized dynamic activity title from retained OSC signals in precedence order:
    /// active `OSC 7501` `ProgramStatus.title` -> `OSC 0/2` terminal title -> `OSC 133` active command.
    #[must_use]
    #[cfg(test)]
    fn inferred_activity_title(&self) -> Option<String> {
        if let Some(title) = self
            .active_program_title()
            .and_then(|t| sanitize_terminal_title(t, MAX_TERMINAL_TITLE_CHARS))
        {
            return Some(title);
        }
        if let Some(title) = self
            .title()
            .and_then(|t| sanitize_terminal_title(t, MAX_TERMINAL_TITLE_CHARS))
        {
            return Some(title);
        }
        self.active_command
            .as_deref()
            .and_then(|c| sanitize_terminal_title(c, MAX_TERMINAL_TITLE_CHARS))
    }
    #[must_use]
    #[cfg(test)]
    fn title(&self) -> Option<&str> {
        self.surface.title()
    }
    #[cfg(test)]
    fn cwd_host(&self) -> &str {
        self.surface.cwd_host()
    }
    /// Current working directory reported via `OSC 7;file://host/path`.
    #[must_use]
    #[cfg(test)]
    fn cwd(&self) -> Option<&str> {
        self.surface.cwd()
    }
    /// Returns the validated OSC-8 hyperlink URI attached to active grid cell `(row, col)`.
    #[must_use]
    #[cfg(test)]
    fn cell_hyperlink(&self, row: u16, col: u16) -> Option<String> {
        self.surface.with_vt(|vt| {
            if row >= vt.rows() || col >= vt.cols() {
                return None;
            }
            let abs_row =
                vt.total_row_count().saturating_sub(usize::from(vt.rows())) + usize::from(row);
            vt.hyperlink_at_abs(abs_row, usize::from(col))
                .map(|h| h.uri)
        })
    }
    /// Returns `true` when DEC bracketed paste mode (`?2004h`) is enabled.
    #[must_use]
    fn bracketed_paste(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::BRACKETED_PASTE)
    }
    /// Returns `true` when X10/VT200 mouse click reporting (`?1000h`) is enabled.
    #[must_use]
    #[cfg(test)]
    fn mouse_x10(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::MOUSE_REPORT_CLICK)
    }
    /// Returns `true` when SGR extended mouse coordinate encoding (`?1006h`) is enabled.
    #[must_use]
    #[cfg(test)]
    fn mouse_sgr(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::SGR_MOUSE)
    }
    /// Returns `true` when any TUI mouse reporting mode (`?1000`/`?1002`/`?1003`) is enabled.
    #[must_use]
    #[cfg(test)]
    fn mouse_reporting_enabled(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .intersects(TermModes::MOUSE_MODE)
    }
    /// Active 0-based inclusive DECSTBM scroll region `(top, bottom)`.
    #[must_use]
    #[cfg(test)]
    fn scroll_region(&self) -> (u16, u16) {
        self.surface.with_vt(GhosttyVt::scroll_region)
    }
    /// Encodes a mouse event at 0-based grid `(col_0, row_0)` for the PTY when mouse reporting is active.
    #[must_use]
    #[cfg(test)]
    fn encode_mouse_event(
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
    #[cfg(test)]
    fn encode_mouse_event_with_mods(
        &self,
        button: TerminalMouseButton,
        action: TerminalMouseAction,
        mods: TerminalModifiers,
        col_0: u16,
        row_0: u16,
    ) -> Option<Vec<u8>> {
        let (cols, rows, modes) = self
            .surface
            .with_vt(|vt| (vt.cols(), vt.rows(), vt.modes()));
        crate::terminal_input::encode_mouse_event(
            button, action, mods, col_0, row_0, cols, rows, modes,
        )
    }
    /// Returns the active viewport cell selection, if any.
    #[must_use]
    #[cfg(test)]
    fn selection(&self) -> Option<TerminalSelection> {
        self.surface.selection()
    }
    /// Sets the active viewport cell selection, clamping endpoints to valid coordinates.
    #[cfg(test)]
    fn set_selection(&mut self, selection: TerminalSelection) {
        self.surface.set_selection(selection);
    }
    /// Clears the active viewport cell selection.
    fn clear_selection(&mut self) {
        self.surface.clear_selection();
    }
    /// Materializes visible row `row_idx` (`0..self.rows()`) on demand via `GhosttyVt::visit_visible_row`.
    #[must_use]
    pub fn viewport_row_cells(&self, row_idx: usize) -> Option<Vec<TerminalCell>> {
        self.surface.with_vt(|vt| {
            if row_idx >= usize::from(vt.rows()) {
                return None;
            }
            let mut out = Vec::with_capacity(usize::from(vt.cols()));
            vt.visit_visible_row(row_idx, &mut |view| {
                out.push(TerminalCell::from_view(view));
            });
            Some(out)
        })
    }
    /// Materializes all `rows` visible grid rows on demand via `GhosttyVt::visit_visible_row`.
    #[must_use]
    pub fn visible_viewport_rows(&self) -> Vec<Vec<TerminalCell>> {
        self.surface.with_vt(|vt| {
            let rows = usize::from(vt.rows());
            let cols = usize::from(vt.cols());
            let mut out = Vec::with_capacity(rows);
            for r in 0..rows {
                let mut row = Vec::with_capacity(cols);
                vt.visit_visible_row(r, &mut |view| {
                    row.push(TerminalCell::from_view(view));
                });
                out.push(row);
            }
            out
        })
    }
    #[must_use]
    #[cfg(test)]
    fn line_text(&self, row: u16) -> Option<String> {
        self.surface.with_vt(|vt| vt.line_text(row))
    }
    /// Returns visible screen lines with trailing spaces preserved up to the cursor on the active line.
    #[must_use]
    #[cfg(test)]
    fn visible_lines(&self) -> Vec<String> {
        self.surface.with_vt(GhosttyVt::visible_lines)
    }
    /// Feeds raw VT100/UTF-8 bytes from a PTY `socketpair` into the VT engine.
    pub fn feed_bytes(&mut self, data: &[u8]) {
        self.feed_bytes_with_mode(data, FeedMode::Live);
    }
    fn feed_bytes_with_mode(&mut self, data: &[u8], mode: FeedMode) {
        let mut events = Vec::new();
        self.surface.feed_bytes(data, mode, &mut events);
        self.apply_vt_events(events);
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
                VtEvent::CwdChanged { path, host } => {
                    self.pending_cwd_change = Some((path, host));
                }
                VtEvent::TitleChanged(title) => {
                    if title.is_none() {
                        self.active_command = None;
                    }
                    self.title_signal_dirty = true;
                }
                VtEvent::ProgramStatus(_) => {
                    self.title_signal_dirty = true;
                }
                VtEvent::SemanticPrompt(prompt) => match prompt.kind {
                    SemanticPromptKind::PromptStart | SemanticPromptKind::CommandEnd => {
                        if self.active_command.take().is_some() {
                            self.title_signal_dirty = true;
                        }
                    }
                    SemanticPromptKind::InputStart | SemanticPromptKind::OutputStart => {
                        if let Some(cmd) = prompt
                            .command
                            .as_deref()
                            .and_then(|c| sanitize_terminal_title(c, MAX_TERMINAL_TITLE_CHARS))
                        {
                            if self.active_command.as_deref() != Some(cmd.as_str()) {
                                self.active_command = Some(cmd);
                                self.title_signal_dirty = true;
                            }
                        }
                    }
                },
                VtEvent::Bell
                | VtEvent::AgentActivity(_)
                | VtEvent::ProgressReport(_)
                | VtEvent::SessionResume(_)
                | VtEvent::DesktopNotification(_)
                | VtEvent::ResizeWindow { .. } => {}
            }
        }
    }
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    fn set_session_id(&mut self, session_id: impl Into<String>) {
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
    /// Updates whether this terminal's [`SessionSlot`] is currently visible in a workspace slot.
    fn set_pool_active(&mut self, active: bool) {
        self.slot().set_active(active);
    }
    /// Returns `true` when this terminal's PTY stream is owned by a [`PtyWorkerPool`] shard.
    #[must_use]
    pub const fn is_pooled(&self) -> bool {
        self.pool_handle.is_some()
    }
    fn has_non_empty_content(&self) -> bool {
        self.surface.with_vt(|vt| {
            if vt.scrollback_len() > 0
                || vt.modes().contains(TermModes::ALT_SCREEN)
                || !vt.image_placements().is_empty()
            {
                return true;
            }
            let mut found = false;
            vt.visit_visible_rows(&mut |_, cell| {
                if !found
                    && (cell.ch != ' '
                        || !cell.zerowidth.is_empty()
                        || cell.attrs.fg.is_some()
                        || cell.attrs.bg.is_some()
                        || cell.attrs.bold
                        || cell.attrs.dim
                        || cell.attrs.italic
                        || cell.attrs.underline.is_underlined()
                        || cell.attrs.strikethrough
                        || cell.attrs.inverse
                        || cell.hyperlink_uri.is_some())
                {
                    found = true;
                }
            });
            found
        })
    }
    pub fn detach_stream(&mut self) {
        if let Some(handle) = self.pool_handle.take() {
            handle.detach();
        }
        self.transport.detach();
        self.replay_decoder = ReplayFrameDecoder::Live;
        self.clear_selection();
    }
    /// Returns the exact `grid_content_rect` for `pane` given current offline-banner visibility.
    #[must_use]
    pub fn grid_content_rect(&self, pane: Rect) -> Rect {
        let pane = sanitize_pane(pane);
        terminal_viewport_layout(pane, self.is_offline_banner_visible()).grid_content_rect
    }
    /// Feeds raw bytes from a `pty-framed.<session_id>` stream through the active `OWOR` decoder,
    /// routing the exact replay prefix into `FeedMode::Replay` and trailing live bytes into `FeedMode::Live`.
    pub fn feed_framed_bytes(&mut self, data: &[u8]) -> Result<(), TerminalError> {
        let mut decoder = std::mem::replace(&mut self.replay_decoder, ReplayFrameDecoder::Live);
        let mut chunks: Vec<(FeedMode, Vec<u8>)> = Vec::new();
        let result = decoder.feed(data, &mut |mode, chunk| {
            chunks.push((mode, chunk.to_vec()));
        });
        self.replay_decoder = decoder;
        result?;
        for (mode, chunk) in chunks {
            match mode {
                FeedMode::Replay => self.feed_replay_bytes(&chunk),
                FeedMode::Live => self.feed_bytes(&chunk),
            }
        }
        Ok(())
    }
    /// Updates the RGB palette used by OSC 10/11/12/4 terminal color queries.
    fn set_theme_colors(&mut self, theme: &ResolvedTheme) {
        let palette = vt_palette_from_theme(theme);
        self.surface.with_vt_mut(|vt| vt.set_palette(palette));
    }
    /// Feeds historical scrollback bytes during attach/reattach without emitting terminal query
    /// replies into the live PTY or overwriting the clipboard via stale `OSC 52`.
    pub fn feed_replay_bytes(&mut self, data: &[u8]) {
        self.feed_bytes_with_mode(data, FeedMode::Replay);
    }
    /// Number of queued outbound bytes waiting for socket writability (e.g. during large pastes).
    #[must_use]
    pub fn pending_outbound_len(&self) -> usize {
        if self.pool_handle.is_some() {
            self.slot().pending_outbound_len()
        } else {
            self.transport.pending_outbound_len()
        }
    }
    #[must_use]
    pub fn is_attached(&self) -> bool {
        if self.pool_handle.is_some() {
            self.slot().is_attached()
        } else {
            self.transport.is_attached()
        }
    }
    /// Returns the raw Unix file descriptor of the attached PTY `socketpair`, if any.
    #[must_use]
    pub fn attached_fd(&self) -> Option<i32> {
        if self.pool_handle.is_some() {
            self.slot().attached_fd()
        } else {
            self.transport.attached_fd()
        }
    }
    #[must_use]
    pub fn link_state(&self) -> SessionLinkState {
        if self.pool_handle.is_some() {
            self.slot().link_state()
        } else {
            self.transport.link_state()
        }
    }
    pub fn set_link_state(&mut self, state: SessionLinkState) {
        self.transport.set_link_state(state);
        self.slot().set_link_state(state);
    }
    #[must_use]
    pub const fn telemetry(&self) -> &TelemetryStripData {
        &self.telemetry
    }
    /// Sets explicit Apple Silicon `(p_core_pct, e_core_pct)` cluster percentages for the
    /// telemetry strip `CPU` gauge (overrides live sampler cache for deterministic tests).
    pub fn set_cpu_cluster_pcts(&mut self, pcts: Option<(u8, u8)>) {
        self.cpu_cluster_pcts = pcts;
    }
    /// Updates bottom `#v16Telemetry` values (`None` for `CTX`/`5H`/`7D` silently omits the bar
    /// unless `show_agent_gauges` is enabled).
    pub fn set_telemetry(&mut self, snapshot: TelemetryStripData) {
        self.telemetry = snapshot;
    }
    /// Enables or disables 6-gauge agent telemetry mode (plain shell sessions keep 3 gauges).
    pub fn set_show_agent_gauges(&mut self, show: bool) {
        self.show_agent_gauges = show;
    }
    /// Writes clipboard/pasted text to the attached PTY, framing with `\x1b[200~...\x1b[201~`
    /// (with embedded markers stripped) when bracketed paste mode (`?2004h`) is enabled.
    pub fn send_paste(&mut self, text: &str) -> Result<usize, TerminalError> {
        if text.is_empty() {
            return Ok(0);
        }
        let payload = format_pty_paste(text, self.bracketed_paste());
        self.send_input(&payload)
    }
    fn enqueue_screen_pty_replies(&mut self) {
        if self.has_pending_pty_writes() {
            let replies = self.take_pending_pty_writes();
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
        if self.pool_handle.is_some() {
            if self.has_pending_pty_writes() {
                let replies = self.take_pending_pty_writes();
                if let Some(handle) = self.pool_handle.as_ref() {
                    let _ = handle.send_outbound(&replies)?;
                }
            }
            if let Some(handle) = self.pool_handle.as_ref() {
                return handle.send_outbound(bytes);
            }
        }
        if !self.transport.is_attached() {
            return Err(TerminalError::NotAttached);
        }
        self.enqueue_screen_pty_replies();
        self.transport.send(bytes)
    }
    /// Syncs output & events produced asynchronously by a [`PtyWorkerPool`] shard without doing
    /// any socket reads or VT parsing on Thread 1.
    ///
    /// Returns `(active_bytes, bg_bytes, status_changed)`.
    fn sync_pooled_output(&mut self) -> Result<(usize, usize, bool), TerminalError> {
        if self.pool_handle.is_none() {
            return Ok((0, 0, false));
        }
        let slot = Arc::clone(self.slot());
        let active_bytes = slot.take_active_bytes();
        let bg_bytes = slot.take_bg_bytes();
        let active_dirty = slot.take_active_dirty();
        let bg_gen = slot.bg_generation();
        let status_changed = slot.take_status_changed();
        let err_msg = slot.take_error();
        let still_attached = slot.is_attached();

        let needs_sync = active_bytes > 0
            || bg_bytes > 0
            || active_dirty
            || bg_gen != self.last_seen_bg_gen
            || status_changed
            || !still_attached
            || slot.has_pending_events();
        if needs_sync {
            self.last_seen_bg_gen = bg_gen;
            self.sync_from_slot();
        }

        if still_attached && self.has_pending_pty_writes() {
            let replies = self.take_pending_pty_writes();
            if let Some(handle) = self.pool_handle.as_ref() {
                let _ = handle.send_outbound(&replies);
            }
        }

        if !still_attached {
            self.transport
                .set_link_state(SessionLinkState::Disconnected);
            self.pool_handle = None;
        }

        if let Some(msg) = err_msg {
            return Err(TerminalError::Io(io::Error::other(msg)));
        }
        Ok((active_bytes, bg_bytes, status_changed || !still_attached))
    }
    /// Drains all currently readable bytes from the non-blocking `socketpair` into one coalesced
    /// buffer before feeding the VT engine once (eliminating per-chunk rebuild amplification),
    /// flushes expired `?2026` synchronized updates, and writes back queued outbound bytes and
    /// `PtyWrite` terminal query replies.
    pub fn poll_output(&mut self) -> Result<usize, TerminalError> {
        if self.pool_handle.is_some() {
            let (active, bg, _) = self.sync_pooled_output()?;
            return Ok(active.saturating_add(bg));
        }
        if !self.transport.is_attached() {
            let flushed_sync = self.flush_expired_sync_update();
            return Ok(usize::from(flushed_sync));
        }

        // Drain readable PTY bytes before flushing outbound so final unread kernel-buffered
        // output is never lost if a queued outbound write encounters `BrokenPipe`.
        let mut coalesced = Vec::new();
        let drain_res = self
            .transport
            .drain_readable(&mut coalesced, PTY_MAX_POLL_READ_BYTES);
        let total = coalesced.len();
        let mut decode_err = None;
        if !coalesced.is_empty() {
            if let Err(err) = self.feed_framed_bytes(&coalesced) {
                self.transport.detach();
                self.replay_decoder = ReplayFrameDecoder::Live;
                decode_err = Some(err);
            }
        }
        let flushed_sync = self.flush_expired_sync_update();

        if let Some(err) = decode_err {
            return Err(err);
        }
        drain_res?;
        if self.transport.is_attached() {
            self.enqueue_screen_pty_replies();
            if self.transport.pending_outbound_len() > 0 {
                let _ = self.transport.flush_outbound()?;
            }
        }
        Ok(total.max(usize::from(flushed_sync)))
    }
    /// Returns the active font-measured cell metrics for this terminal surface.
    #[must_use]
    const fn cell_metrics(&self) -> TerminalCellMetrics {
        self.surface().cell_metrics()
    }
    /// Updates font-measured cell metrics for hit-testing, cursor geometry, and rendering.
    fn set_cell_metrics(&mut self, metrics: TerminalCellMetrics) {
        self.surface_mut().set_cell_metrics(metrics);
    }
    /// Resizes the VT100 screen grid and records a [`ResizeRequest`] (including pixel dims) for `owo-ptyd`.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<ResizeRequest, TerminalError> {
        self.surface.resize(cols, rows)?;
        let (xpixel, ypixel) = terminal_pixel_dims_with_metrics(cols, rows, self.cell_metrics());
        let req = ResizeRequest {
            session_id: self.session_id.clone(),
            cols,
            rows,
            xpixel,
            ypixel,
        };
        self.last_resize = Some(req.clone());
        Ok(req)
    }
    /// Returns `true` when the offline/reconnecting link banner is shown above the VT100 grid.
    #[must_use]
    fn is_offline_banner_visible(&self) -> bool {
        self.telemetry.link_offline || self.link_state() != SessionLinkState::Connected
    }
    /// Computes the exact VT100 `(cols, rows)` fitting `pane_rect` for this terminal's
    /// current offline banner visibility and active cell metrics.
    #[must_use]
    #[cfg(test)]
    fn grid_for_pane(&self, pane_rect: Rect) -> (u16, u16) {
        terminal_grid_for_pane_with_metrics(
            pane_rect,
            self.is_offline_banner_visible(),
            self.cell_metrics(),
        )
    }
    /// Appends the center terminal scene with explicit viewport focus state so callers can
    /// render a solid cursor + subtle active viewport border when driving the PTY directly,
    /// or a hollow outline cursor when sidebars or overlays hold keyboard focus.
    #[cfg(test)]
    fn append_terminal_scene_with_focus(
        &self,
        pane_rect: Rect,
        theme: &ResolvedTheme,
        viewport_focused: bool,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        self.append_terminal_scene_with_focus_and_blink(
            pane_rect,
            theme,
            viewport_focused,
            true,
            scene,
            hit_rects,
        );
    }
    /// Appends the center terminal scene with explicit viewport focus and deterministic cursor blink phase.
    #[cfg(test)]
    fn append_terminal_scene_with_focus_and_blink(
        &self,
        pane_rect: Rect,
        theme: &ResolvedTheme,
        viewport_focused: bool,
        cursor_blink_visible: bool,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        self.append_terminal_scene_with_options(
            pane_rect,
            theme,
            TerminalRenderOptions {
                viewport_focused,
                cursor_blink_visible,
                empty_placeholder: None,
            },
            scene,
            hit_rects,
        );
    }
    /// Appends the center terminal scene using explicit focus, blink, and empty-status options.
    pub fn append_terminal_scene_with_options(
        &self,
        pane_rect: Rect,
        theme: &ResolvedTheme,
        opts: TerminalRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let chrome = TerminalPaneChromeState::from_terminal(self);
        append_terminal_pane_chrome(
            chrome,
            pane_rect,
            theme,
            opts.viewport_focused,
            scene,
            hit_rects,
            |grid_rect, scene, hit_rects| {
                self.surface().append_surface_scene_in_rect_with_options(
                    grid_rect, opts, theme, scene, hit_rects,
                );
            },
        );
    }
    /// Appends the center terminal scene using `take_damage()` + per-row [`CachedRowDrawList`]
    /// caching (`#463`), rebuilding only dirty + old/new cursor rows on `VtDamage::Partial`.
    pub fn append_terminal_scene_with_options_cached(
        &mut self,
        pane_rect: Rect,
        theme: &ResolvedTheme,
        opts: TerminalRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let chrome = TerminalPaneChromeState::from_terminal(self);
        append_terminal_pane_chrome(
            chrome,
            pane_rect,
            theme,
            opts.viewport_focused,
            scene,
            hit_rects,
            |grid_rect, scene, hit_rects| {
                self.surface_mut()
                    .append_surface_scene_in_rect_with_options_cached(
                        grid_rect, opts, theme, scene, hit_rects,
                    );
            },
        );
    }
}

struct TerminalPaneChromeState {
    show_offline: bool,
    link_state: SessionLinkState,
    in_alt_screen: bool,
    scrollback_len: usize,
    visible_rows: usize,
    scroll_offset: usize,
    telemetry: TelemetryStripData,
    cpu_cluster_pcts: Option<(u8, u8)>,
    show_agent_gauges: bool,
}

impl TerminalPaneChromeState {
    fn from_terminal(term: &TerminalSession) -> Self {
        let (in_alt_screen, scrollback_len, visible_rows, scroll_offset) = term.with_vt(|vt| {
            (
                vt.modes().contains(TermModes::ALT_SCREEN),
                vt.scrollback_len(),
                usize::from(vt.rows()),
                vt.scroll_offset(),
            )
        });
        Self {
            show_offline: term.is_offline_banner_visible(),
            link_state: term.link_state(),
            in_alt_screen,
            scrollback_len,
            visible_rows,
            scroll_offset,
            telemetry: term.telemetry,
            cpu_cluster_pcts: term
                .cpu_cluster_pcts
                .or_else(|| crate::live_data::latest_cpu_cluster_pcts(term.telemetry.cpu_pct)),
            show_agent_gauges: term.show_agent_gauges,
        }
    }
}

fn append_terminal_pane_chrome(
    chrome: TerminalPaneChromeState,
    pane_rect: Rect,
    theme: &ResolvedTheme,
    viewport_focused: bool,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
    emit_grid: impl FnOnce(Rect, &mut RenderScene, &mut Vec<LayoutRect>),
) {
    let t = &theme.tokens;
    let is_pixel = theme.is_pixel();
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
        let main_frame = SceneQuad::v16_frame_for_theme(
            "terminal_main_frame",
            main_rect,
            t.term_bg,
            t.border,
            theme,
        )
        .with_z_layer(Z_PANEL);
        scene.push_quad(main_frame);

        let vp = terminal_viewport_layout(pane, chrome.show_offline);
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
                chrome.link_state,
                theme,
                scene,
                hit_rects,
            );
        }

        if vp.grid_content_rect.width > 0.0 {
            emit_grid(vp.grid_content_rect, scene, hit_rects);
        }
        if !chrome.in_alt_screen
            && chrome.scrollback_len > 0
            && chrome.visible_rows > 0
            && viewport_rect.height > 16.0
        {
            let top_offset = chrome.scrollback_len.saturating_sub(chrome.scroll_offset);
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
                    total: (chrome.scrollback_len + chrome.visible_rows) as f64,
                    visible: chrome.visible_rows as f64,
                    offset: top_offset as f64,
                    border: t.border,
                    thumb: t.border_hi,
                    is_pixel,
                    z_layer: Z_PANEL + 4,
                },
            );
        }
    }

    append_telemetry_strip(
        &chrome.telemetry,
        chrome.cpu_cluster_pcts,
        chrome.show_agent_gauges,
        tele_rect,
        is_pixel,
        theme,
        scene,
        hit_rects,
    );
}

// Fixed 2px inset keeps `terminal_reconnect` hit rect identical across Boring & Fun (§3.4).
const FRAME_CONTENT_INSET: f64 = 2.0;
const OFFLINE_BANNER_HEIGHT: f64 = 28.0;
const OFFLINE_BANNER_MIN_HEIGHT: f64 = 18.0;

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
/// at the supplied [`TerminalCellMetrics`], accounting for the telemetry strip, frame inset,
/// offline banner, and terminal grid padding.
#[must_use]
pub(crate) fn terminal_grid_for_pane_with_metrics(
    pane: Rect,
    show_offline: bool,
    metrics: TerminalCellMetrics,
) -> (u16, u16) {
    let pane = sanitize_pane(pane);
    let vp = terminal_viewport_layout(pane, show_offline);
    crate::terminal_surface::grid_dims_for_content_rect(vp.grid_content_rect, metrics)
}

/// Computes the exact VT100 `(cols, rows)` that fit inside `pane` without clipping
/// at default `13pt` `0xProto` metrics.
#[must_use]
#[cfg(test)]
fn terminal_grid_for_pane(pane: Rect, show_offline: bool) -> (u16, u16) {
    terminal_grid_for_pane_with_metrics(pane, show_offline, TerminalCellMetrics::default())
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

/// Formats the `#v16Telemetry` CPU gauge value text (`P:X% E:Y%` on Apple Silicon clusters,
/// falling back to `{overall}%` when cluster breakdown is unavailable).
#[must_use]
fn format_cpu_cluster_value(overall_pct: u8, cluster_pcts: Option<(u8, u8)>) -> String {
    match cluster_pcts {
        Some((p, e)) => format!("P:{}% E:{}%", p.min(100), e.min(100)),
        None => format!("{}%", overall_pct.min(100)),
    }
}

// Why: telemetry strip paint needs gauges, cluster percents, rect, pixel flag, theme, scene, and hit rects together.
#[allow(clippy::too_many_arguments)]
fn append_telemetry_strip(
    telemetry: &TelemetryStripData,
    cpu_cluster_pcts: Option<(u8, u8)>,
    _show_agent_gauges: bool,
    rect: Rect,
    is_pixel: bool,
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
    let mut bar_quad =
        SceneQuad::v16_frame_for_theme("telemetry_bar", rect, t.panel, t.border, theme)
            .with_z_layer(Z_PANEL);
    bar_quad.kind = "telemetry_bar".into();
    hit_rects.push(bar_quad.to_layout_rect());
    scene.push_quad(bar_quad);
    if is_pixel {
        crate::biome_art::append_biome_frame_texture(scene, theme.biome_art(), rect, Z_PANEL);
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
                let (display_pct, value_text) = if label == "CPU" {
                    if let Some((p, e)) = cpu_cluster_pcts {
                        (
                            p.min(100).max(e.min(100)),
                            format_cpu_cluster_value(pct, Some((p, e))),
                        )
                    } else {
                        (pct, format!("{pct}%"))
                    }
                } else {
                    (pct, format!("{pct}%"))
                };
                let slug = label.to_ascii_lowercase();
                let col = if is_agent {
                    agent_gauge_color(display_pct, base_tone, theme)
                } else {
                    telemetry_gauge_color(display_pct, base_tone, theme)
                };
                (
                    label,
                    slug,
                    value_text,
                    t.text,
                    if display_pct == 0 {
                        0.0
                    } else {
                        f64::from(display_pct) / 100.0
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

/// Default dimensions for a newly created embedded contextual terminal before its viewport is known.
const CONTEXTUAL_DEFAULT_DIMS: (u16, u16) = (40, 16);

/// Inner border inset applied around embedded contextual terminal surfaces.
const EMBEDDED_SURFACE_INSET: f64 = 2.0;

fn embedded_terminal_content_rect(outer: Rect) -> Rect {
    let p = sanitize_pane(outer);
    Rect::new(
        p.x + EMBEDDED_SURFACE_INSET,
        p.y + EMBEDDED_SURFACE_INSET,
        (p.width - EMBEDDED_SURFACE_INSET * 2.0).max(0.0),
        (p.height - EMBEDDED_SURFACE_INSET * 2.0).max(0.0),
    )
}

fn embedded_grid_dims(outer: Rect, metrics: TerminalCellMetrics) -> (u16, u16) {
    let (cols, rows) = grid_dims_for_content_rect(embedded_terminal_content_rect(outer), metrics);
    (cols.max(8), rows.max(4))
}

fn point_in_rect(rect: Rect, pt: (f64, f64), strict: bool) -> bool {
    if strict {
        pt.0 >= rect.x
            && pt.0 < rect.x + rect.width
            && pt.1 >= rect.y
            && pt.1 < rect.y + rect.height
    } else {
        pt.0 >= rect.x
            && pt.0 <= rect.x + rect.width
            && pt.1 >= rect.y
            && pt.1 <= rect.y + rect.height
    }
}

/// Placement slot hosting a visible or interactive terminal inside [`TerminalWorkspace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TerminalSlotId {
    /// Center primary session viewport (`terminal_viewport` / `terminal_pane`).
    Primary,
    /// Right-panel embedded contextual agent viewport (`ctx_agent_terminal`).
    RightPanelContext,
    /// Buddy modal embedded contextual agent viewport (`helper_terminal`).
    BuddyModalContext,
}

/// Visibility and viewport geometry specification for one slot in [`TerminalWorkspace::sync_slots`].
#[derive(Debug, Clone, Copy)]
pub struct SlotViewSpec<'a> {
    /// Target placement slot.
    pub slot: TerminalSlotId,
    /// Contextual surface key bound to an embedded slot (`None` hides the slot; ignored for `Primary`).
    pub context_key: Option<&'a str>,
    /// Outer logical rect of the slot viewport when visible.
    pub outer_rect: Option<Rect>,
    /// Whether this slot's local VT grid should synchronize to `outer_rect` and report resize needs.
    pub sync_grid: bool,
}

/// Result of synchronizing slot visibility and geometry in [`TerminalWorkspace::sync_slots`].
#[derive(Debug, Clone, Default)]
pub struct SlotSyncOutcome {
    /// True when any visible embedded slot resized its local VT grid.
    pub any_local_resize: bool,
    /// Attached contextual slots whose grid dims should be synchronized with `owo-ptyd`.
    pub resized: Vec<ResizeRequest>,
}

/// Immutable read snapshot of one placement slot inside [`TerminalWorkspace`].
pub struct SlotSnapshot<'a> {
    /// Placement slot identifier.
    pub slot: TerminalSlotId,
    /// Live session id currently mounted in this slot, if any.
    pub session_id: Option<&'a str>,
    /// Borrowed [`TerminalSession`] mounted in this slot, if present.
    pub session: Option<&'a TerminalSession>,
    /// Last synced outer logical viewport rect of this slot.
    pub outer_rect: Option<Rect>,
    /// Last synced inner grid content rect of this slot.
    pub content_rect: Option<Rect>,
    /// Whether this slot is currently visible on screen.
    pub visible: bool,
}

impl SlotSnapshot<'_> {
    /// Computes the logical cursor rectangle inside `content_rect` lazily on demand so hot-path
    /// slot lookups never acquire the `GhosttyVt` mutex unnecessarily.
    #[must_use]
    pub fn cursor_viewport_rect(&self) -> Option<Rect> {
        let term = self.session?;
        let rect = self.content_rect?;
        term.surface().cursor_viewport_rect_in_rect(rect)
    }
}

/// Transient UI reset scope executed uniformly across all sessions by [`WorkspaceConfig::ResetTransient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceTransientReset {
    /// Clears hovered hyperlink state across primary and contextual sessions.
    ClearHover,
    /// Ends active pointer selection drags across primary and contextual sessions.
    PointerUp,
    /// Closes open `⌘F` search bars across primary and contextual sessions.
    CloseAllSearches,
    /// Clears active inline IME preedit text across primary and contextual sessions.
    ClearImePreedit,
    /// Clears hover, IME preedit, and transient pointer gestures across all sessions on window blur.
    WindowBlur,
}

/// Workspace-wide broadcast configuration or lifecycle operation for [`TerminalWorkspace::apply_config`].
pub enum WorkspaceConfig<'a> {
    /// Broadcasts resolved theme palette colors to every session and future sessions.
    Theme(&'a ResolvedTheme),
    /// Broadcasts measured cell metrics to every session and future sessions.
    CellMetrics(TerminalCellMetrics),
    /// Broadcasts host CPU/RAM/SSD telemetry to every session and future sessions.
    HostTelemetry(TelemetryStripData),
    /// Installs the sharded [`PtyWorkerPool`] used for newly attached streams.
    PtyPool(Arc<PtyWorkerPool>),
    /// Updates default `context_agent.agent` and `context_agent.effort` preferences.
    ContextAgent {
        /// Configured agent preference (`"auto"`, `"off"`, `"claude"`, etc.).
        agent: &'a str,
        /// Configured reasoning/speed effort (`"low"`, `"medium"`, `"high"`).
        effort: &'a str,
    },
    /// Detaches every attached PTY stream across primary and contextual sessions.
    DetachAll,
    /// Resets transient pointer/hover/search/IME state across every session.
    ResetTransient(WorkspaceTransientReset),
    /// Syncs pooled [`SessionSlot`] VT state for every currently visible slot before rendering.
    SyncVisibleFromSlots,
}

/// Stream attachment descriptor for [`TerminalWorkspace::attach_stream`].
pub struct AttachStreamSpec<'a> {
    /// Target session id (`""` targets the active primary session).
    pub session_id: &'a str,
    /// Display name seeded when creating a fresh session entry.
    pub session_name: &'a str,
    /// Framed or live replay decoder for the stream.
    pub decoder: ReplayFrameDecoder,
    /// Pre-drained initial replay/framed bytes fed atomically before shard registration.
    pub initial_bytes: &'a [u8],
    /// Whether `initial_bytes` are raw replay bytes (vs `OWOR` framed bytes).
    pub initial_is_raw_replay: bool,
}

/// Contextual binding and ensure-gating mutation for [`TerminalWorkspace::mutate_contextual`].
#[derive(Debug, Clone, Copy)]
pub enum ContextualOp<'a> {
    /// Checks whether `context_key` should emit a new idempotent `EnsureContextual` RPC right now.
    TryBeginEnsure {
        /// Stable contextual surface key (`print:<device_id>`, `buddy:workspace`, etc.).
        context_key: &'a str,
        /// Current monotonic shell clock in milliseconds for retry-backoff gating.
        now_ms: u64,
        /// Optional current outer viewport rect to compute initial `(cols, rows)`.
        pane_rect: Option<Rect>,
    },
    /// Clears the in-flight ensure marker so a manual reset can re-ensure immediately.
    AllowReensure(&'a str),
    /// Binds `context_key` to live `session_id` with optional explicit `agent_pill`.
    Bind {
        /// Stable contextual surface key.
        context_key: &'a str,
        /// Live `owo-ptyd` session id.
        session_id: &'a str,
        /// Optional resolved `AGENT · EFFORT` pill string.
        agent_pill: Option<&'a str>,
    },
    /// Clears the contextual binding for `context_key`, removing and detaching its session.
    ClearKey(&'a str),
    /// Clears whichever contextual binding maps to `session_id`, removing and detaching its session.
    ClearSession(&'a str),
    /// Records a failed `session_create` ensure for `context_key` with retry backoff deadline.
    FailEnsure {
        /// Stable contextual surface key.
        context_key: &'a str,
        /// Monotonic clock deadline before retrying ensure.
        retry_after_ms: u64,
    },
}

/// Result returned by [`TerminalWorkspace::mutate_contextual`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextualOpResult {
    /// Mutation completed with no additional payload.
    Done,
    /// Ensure was suppressed (`agent == "off"`, already bound, in-flight, or in backoff).
    EnsureSkipped,
    /// Ensure was admitted and marked in-flight with computed geometry and agent preferences.
    EnsureAllowed {
        /// Computed initial column count for `session_create`.
        cols: u16,
        /// Computed initial row count for `session_create`.
        rows: u16,
        /// Configured contextual agent preference.
        agent: String,
        /// Configured contextual effort preference.
        effort: String,
    },
    /// A contextual binding was cleared, returning the removed `session_id` if one existed.
    ClearedSession(Option<String>),
}

/// Combined drain result returned by [`TerminalWorkspace::poll`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspacePollOutcome {
    /// Bytes drained from visible slots (primary + visible contextual slots).
    pub active_bytes: usize,
    /// Bytes drained from hidden primary or hidden contextual sessions.
    pub bg_bytes: usize,
    /// Whether any session changed link/attach/event status.
    pub status_changed: bool,
    /// Pending OSC 52 clipboard store from the active/focused slot, if any.
    pub clipboard_copy: Option<String>,
}

/// Operations on a terminal slot's in-terminal `⌘F` search bar.
#[derive(Debug, Clone, Copy)]
pub enum TerminalSearchOp<'a> {
    /// Opens the search bar.
    Open,
    /// Closes the search bar.
    Close,
    /// Appends text to the current search query.
    Append(&'a str),
    /// Deletes the trailing Unicode scalar character from the search query.
    PopChar,
    /// Clears the search query while leaving the bar open.
    Clear,
    /// Advances to the next match.
    Next,
    /// Moves to the previous match.
    Prev,
}

/// Unified input command routed to any terminal slot via [`TerminalWorkspace::dispatch_slot_input`].
#[derive(Debug)]
pub enum TerminalSlotInput<'a> {
    /// Typed text or pasted clipboard/dropped text.
    Text {
        /// Raw UTF-8 payload.
        text: &'a str,
        /// When `true`, applies bracketed paste framing (`?2004h`).
        is_paste: bool,
        /// Whether Shift is currently held (used by Kitty keyboard encoding).
        shift_held: bool,
        /// Press vs Repeat event kind.
        key_event_kind: TerminalKeyEventKind,
    },
    /// Encoded terminal key event (`Press`, `Repeat`, or `Release`).
    Key {
        /// Canonical terminal key identifier.
        key: TerminalKey,
        /// Active modifier flags.
        mods: TerminalModifiers,
        /// Press, Repeat, or Release event kind.
        kind: TerminalKeyEventKind,
    },
    /// Raw bytes written directly to the PTY after scrolling to bottom and clearing selection.
    RawBytes(&'a [u8]),
    /// `PageUp` / `PageDown`: forwards encoded key in alt-screen or with modifiers, else scrolls viewport.
    PageScroll {
        /// `true` for PageUp, `false` for PageDown.
        is_up: bool,
        /// Active modifier flags.
        mods: TerminalModifiers,
        /// Press or Repeat event kind.
        kind: TerminalKeyEventKind,
        /// Viewport scrollback delta lines when handled locally.
        lines: isize,
    },
    /// Mouse wheel / trackpad scroll at logical coordinate `pt`.
    Scroll {
        /// Pointer coordinates in logical window points.
        pt: (f64, f64),
        /// Horizontal scroll delta.
        dx: f64,
        /// Vertical scroll delta.
        dy: f64,
        /// Active modifier flags.
        mods: TerminalModifiers,
    },
    /// Primary pointer press starting selection capture inside the slot.
    PointerDown {
        /// Pointer coordinates in logical window points.
        pt: (f64, f64),
        /// Active modifier flags.
        mods: TerminalModifiers,
        /// Whether Shift is held to extend an existing selection.
        shift_held: bool,
    },
    /// Pointer drag movement while the slot is selecting.
    PointerDrag {
        /// Pointer coordinates in logical window points.
        pt: (f64, f64),
        /// Active modifier flags.
        mods: TerminalModifiers,
    },
    /// Pointer click (`count >= 1`) updating multi-click or shift-extended selection.
    PointerClick {
        /// Pointer coordinates in logical window points.
        pt: (f64, f64),
        /// Click count (`1`, `2`, `3`).
        count: u8,
        /// Active modifier flags.
        mods: TerminalModifiers,
        /// Whether Shift is held.
        shift_held: bool,
    },
    /// Pointer hover movement updating link highlight (and clearing hover on other slots).
    PointerHover {
        /// Pointer coordinates in logical window points.
        pt: (f64, f64),
    },
    /// Window focus-in (`true`) or focus-out (`false`) `?1004` notification.
    WindowFocus(bool),
    /// In-terminal `⌘F` search bar mutation.
    Search(TerminalSearchOp<'a>),
    /// Selects all visible terminal text.
    SelectAll,
    /// Clears any active selection, reporting [`TerminalSlotInputOutcome::SelectionCleared`] when non-empty.
    ClearSelection,
    /// Clears terminal scrollback (`Cmd+Alt+K`).
    ClearScrollback,
    /// Sets or clears inline IME composition preedit text (`None` clears across every slot).
    SetImePreedit(Option<String>),
}

/// Structured outcome returned by [`TerminalWorkspace::dispatch_slot_input`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalSlotInputOutcome {
    /// Target slot had no bound/attached session or the operation was a no-op.
    NoOp,
    /// Interactive bytes were written directly to an attached PTY.
    PtyWritten {
        /// Number of bytes accepted by the PTY write queue.
        bytes: usize,
    },
    /// Local viewport UI state changed (search, selection, scrollback, hover, IME, etc.).
    LocalChanged,
    /// Pointer scroll resulted in local scrollback, sub-line accumulation, or PTY mouse wheel bytes.
    Scrolled {
        /// New scrollback offset when scrolled locally (`None` on sub-line accumulation or PTY bytes).
        offset: Option<usize>,
        /// `true` when scroll bytes were forwarded to the PTY.
        pty_bytes: bool,
    },
    /// An active non-empty selection was cleared.
    SelectionCleared,
    /// Pointer click completed with optional multi-click count or shift-extend state.
    Clicked {
        /// Multi-click count (`Some(2)` / `Some(3)`) when a word/line selection occurred.
        multi_count: Option<u8>,
        /// `true` when Shift+Click extended an existing selection.
        shift_extended: bool,
    },
    /// Attached PTY write returned an I/O error.
    WriteError(String),
}

/// Rendering descriptor for [`TerminalWorkspace::append_embedded_slot_scene`].
pub struct EmbeddedSlotRender<'a> {
    /// Embedded contextual slot to render (`RightPanelContext` or `BuddyModalContext`).
    pub slot: TerminalSlotId,
    /// Quad ID emitted for the embedded terminal background surface.
    pub bg_id: &'a str,
    /// Base z-layer for the embedded surface (`Z_PANEL` or `Z_MODAL + 1`).
    pub base_z: u8,
    /// Focus, blink, and placeholder options.
    pub opts: TerminalRenderOptions<'a>,
}

#[derive(Debug, Clone, Default)]
struct SlotRecord {
    context_key: Option<String>,
    outer_rect: Option<Rect>,
    content_rect: Option<Rect>,
}

/// Owns every live and parked terminal session (primary and contextual) behind one uniform
/// slot visibility, focus, geometry, pool-wakeup, polling, and input interface.
pub struct TerminalWorkspace {
    sessions: HashMap<String, TerminalSession>,
    active_session_id: String,
    missing_active_fallback: TerminalSession,
    primary_slot: SlotRecord,
    right_panel_slot: SlotRecord,
    buddy_modal_slot: SlotRecord,
    context_agent_pref: String,
    context_agent_effort: String,
    contextual_ensure_keys: HashSet<String>,
    contextual_pty_by_key: BTreeMap<String, String>,
    contextual_pill_by_key: BTreeMap<String, String>,
    contextual_ensure_backoff_until: HashMap<String, u64>,
    cell_metrics: TerminalCellMetrics,
    theme_palette: Option<ResolvedTheme>,
    host_telemetry: TelemetryStripData,
    dims: (u16, u16),
    live_workspace: bool,
    clock: crate::clock::MuxClock,
    pty_pool: Option<Arc<PtyWorkerPool>>,
}

impl TerminalWorkspace {
    /// Creates a workspace with one blank or demo session mounted in [`TerminalSlotId::Primary`].
    #[must_use]
    pub fn new(active_session_id: impl Into<String>, live_workspace: bool) -> Self {
        let active_session_id = active_session_id.into();
        let mut session = if live_workspace {
            TerminalSession::default_empty_80x24(active_session_id.clone())
        } else {
            TerminalSession::default_80x24(active_session_id.clone())
        };
        let mut sessions = HashMap::new();
        session.set_pool_active(!active_session_id.is_empty());
        sessions.insert(active_session_id.clone(), session);
        Self {
            sessions,
            active_session_id,
            missing_active_fallback: TerminalSession::default_empty_80x24(""),
            primary_slot: SlotRecord::default(),
            right_panel_slot: SlotRecord::default(),
            buddy_modal_slot: SlotRecord::default(),
            context_agent_pref: "auto".to_owned(),
            context_agent_effort: "low".to_owned(),
            contextual_ensure_keys: HashSet::new(),
            contextual_pty_by_key: BTreeMap::new(),
            contextual_pill_by_key: BTreeMap::new(),
            contextual_ensure_backoff_until: HashMap::new(),
            cell_metrics: TerminalCellMetrics::default(),
            theme_palette: None,
            host_telemetry: TelemetryStripData::default(),
            dims: (80, 24),
            live_workspace,
            clock: crate::clock::MuxClock::uptime(),
            pty_pool: None,
        }
    }

    #[must_use]
    #[cfg(test)]
    fn active_session_id(&self) -> &str {
        &self.active_session_id
    }

    fn slot_record(&self, slot: TerminalSlotId) -> &SlotRecord {
        match slot {
            TerminalSlotId::Primary => &self.primary_slot,
            TerminalSlotId::RightPanelContext => &self.right_panel_slot,
            TerminalSlotId::BuddyModalContext => &self.buddy_modal_slot,
        }
    }

    fn slot_record_mut(&mut self, slot: TerminalSlotId) -> &mut SlotRecord {
        match slot {
            TerminalSlotId::Primary => &mut self.primary_slot,
            TerminalSlotId::RightPanelContext => &mut self.right_panel_slot,
            TerminalSlotId::BuddyModalContext => &mut self.buddy_modal_slot,
        }
    }

    fn primary_slot_is_live(&self) -> bool {
        !self.active_session_id.is_empty()
            || self
                .sessions
                .get("")
                .is_some_and(TerminalSession::is_attached)
    }

    fn slot_session_id(&self, slot: TerminalSlotId) -> Option<&str> {
        match slot {
            TerminalSlotId::Primary => self
                .primary_slot_is_live()
                .then_some(self.active_session_id.as_str()),
            TerminalSlotId::RightPanelContext => self
                .right_panel_slot
                .context_key
                .as_deref()
                .and_then(|key| self.contextual_pty_by_key.get(key))
                .map(String::as_str),
            TerminalSlotId::BuddyModalContext => self
                .buddy_modal_slot
                .context_key
                .as_deref()
                .and_then(|key| self.contextual_pty_by_key.get(key))
                .map(String::as_str),
        }
    }

    fn visible_session_ids(&self) -> [Option<&str>; 3] {
        [
            self.slot_session_id(TerminalSlotId::Primary),
            self.slot_session_id(TerminalSlotId::RightPanelContext),
            self.slot_session_id(TerminalSlotId::BuddyModalContext),
        ]
    }

    fn is_session_visible(&self, session_id: &str) -> bool {
        if session_id.is_empty() && !self.primary_slot_is_live() {
            return false;
        }
        self.visible_session_ids()
            .into_iter()
            .flatten()
            .any(|vis| vis == session_id)
    }

    fn is_contextual_session_id(&self, session_id: &str) -> bool {
        self.contextual_pty_by_key
            .values()
            .any(|sid| sid == session_id)
    }

    fn default_agent_pill(&self) -> String {
        format!(
            "{} · {}",
            self.context_agent_pref.to_ascii_uppercase(),
            self.context_agent_effort.to_ascii_uppercase()
        )
    }

    fn reconcile_pool_activity(&mut self) {
        let primary = self
            .primary_slot_is_live()
            .then(|| self.active_session_id.clone());
        let right = self
            .slot_session_id(TerminalSlotId::RightPanelContext)
            .map(str::to_owned);
        let buddy = self
            .slot_session_id(TerminalSlotId::BuddyModalContext)
            .map(str::to_owned);
        for (id, session) in &mut self.sessions {
            let active = primary.as_deref() == Some(id.as_str())
                || right.as_deref() == Some(id.as_str())
                || buddy.as_deref() == Some(id.as_str());
            session.set_pool_active(active);
        }
    }

    fn restore_active_session(&mut self) {
        if self.sessions.contains_key(&self.active_session_id) {
            return;
        }
        let id = self.active_session_id.clone();
        let mut fresh = self.fresh_session(&id);
        self.apply_shared_defaults(&mut fresh);
        fresh.set_pool_active(!id.is_empty());
        self.sessions.insert(id, fresh);
    }

    /// Borrows the active primary [`TerminalSession`].
    #[must_use]
    pub fn active_session(&self) -> &TerminalSession {
        match self.sessions.get(&self.active_session_id) {
            Some(session) => session,
            None => &self.missing_active_fallback,
        }
    }

    /// Mutably borrows the active primary [`TerminalSession`], restoring it if evicted.
    pub fn active_session_mut(&mut self) -> &mut TerminalSession {
        self.restore_active_session();
        let id = self.active_session_id.clone();
        if self.sessions.contains_key(&id) {
            if let Some(session) = self.sessions.get_mut(&id) {
                return session;
            }
        }
        &mut self.missing_active_fallback
    }

    /// Borrows any primary or contextual [`TerminalSession`] by `session_id`.
    #[must_use]
    pub fn session(&self, session_id: &str) -> Option<&TerminalSession> {
        self.sessions.get(session_id)
    }

    /// Mutably borrows any primary or contextual [`TerminalSession`] by `session_id`.
    pub fn session_mut(&mut self, session_id: &str) -> Option<&mut TerminalSession> {
        self.sessions.get_mut(session_id)
    }

    fn apply_shared_defaults(&self, session: &mut TerminalSession) {
        session.set_cell_metrics(self.cell_metrics);
        if let Some(theme) = self.theme_palette.as_ref() {
            session.set_theme_colors(theme);
        }
        session.set_telemetry(self.host_telemetry);
        session.with_vt_mut(|vt| vt.set_clock(self.clock.clone()));
    }

    fn fresh_session(&self, session_id: &str) -> TerminalSession {
        let created = if self.live_workspace {
            TerminalSession::new_empty(session_id, self.dims.0, self.dims.1)
        } else {
            TerminalSession::new(session_id, self.dims.0, self.dims.1)
        };
        match created {
            Ok(session) => session,
            Err(_) => {
                if self.live_workspace {
                    TerminalSession::default_empty_80x24(session_id)
                } else {
                    TerminalSession::default_80x24(session_id)
                }
            }
        }
    }

    fn ensure_session(&mut self, session_id: &str) -> &mut TerminalSession {
        if !self.sessions.contains_key(session_id) {
            let mut fresh = self.fresh_session(session_id);
            self.apply_shared_defaults(&mut fresh);
            fresh.set_pool_active(self.is_session_visible(session_id));
            self.sessions.insert(session_id.to_owned(), fresh);
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            return session;
        }
        &mut self.missing_active_fallback
    }

    /// Selects `session_id` into [`TerminalSlotId::Primary`] while preserving pool activity
    /// on every visible contextual slot.
    pub fn select_active(&mut self, session_id: &str) -> &mut TerminalSession {
        if !self.sessions.contains_key(session_id) {
            let mut fresh = self.fresh_session(session_id);
            self.apply_shared_defaults(&mut fresh);
            self.sessions.insert(session_id.to_owned(), fresh);
        }
        self.active_session_id = session_id.to_owned();
        self.reconcile_pool_activity();
        if let Some(active) = self.sessions.get_mut(session_id) {
            if let Err(err) = active.sync_pooled_output() {
                eprintln!("owo-mux select_active pooled sync error ({session_id}): {err}");
            }
        }
        self.active_session_mut()
    }

    /// Attaches a live `UnixStream` to a primary or contextual session, sizing contextual
    /// sessions to their slot geometry and activating the [`PtyWorkerPool`] slot automatically
    /// whenever the session occupies any visible slot.
    pub fn attach_stream(
        &mut self,
        stream: UnixStream,
        spec: AttachStreamSpec<'_>,
    ) -> Result<(), TerminalError> {
        let target_id = if spec.session_id.is_empty() {
            self.active_session_id.clone()
        } else {
            spec.session_id.to_owned()
        };
        let is_primary_active = target_id == self.active_session_id;
        let is_contextual = !is_primary_active && self.is_contextual_session_id(&target_id);
        let contextual_outer = if is_contextual {
            self.contextual_outer_rect_for_session(&target_id)
        } else {
            None
        };
        let is_active = is_primary_active || self.is_session_visible(&target_id);
        let pool_opt = self.pty_pool.clone();
        let theme_opt = self.theme_palette.clone();
        let metrics = self.cell_metrics;
        let host_tele = self.host_telemetry;
        let (target_cols, target_rows) = if let Some(outer) = contextual_outer {
            embedded_grid_dims(outer, metrics)
        } else if is_contextual {
            CONTEXTUAL_DEFAULT_DIMS
        } else {
            let active = self.active_session();
            (active.cols(), active.rows())
        };

        let existed = self.sessions.contains_key(&target_id);
        let entry = if is_primary_active {
            self.active_session_mut()
        } else {
            self.ensure_session(&target_id)
        };
        if !existed {
            if !spec.session_name.is_empty() {
                entry.set_session_name(spec.session_name);
            }
            entry.set_telemetry(TelemetryStripData {
                ctx_pct: None,
                five_h_pct: None,
                seven_d_pct: None,
                pace_delta_pct: None,
                cpu_pct: host_tele.cpu_pct,
                ram_pct: host_tele.ram_pct,
                ssd_pct: host_tele.ssd_pct,
                link_offline: false,
            });
        }
        if (!existed && !is_primary_active) || is_contextual {
            if let Err(err) = entry.resize(target_cols, target_rows) {
                eprintln!("owo-mux attach_stream initial resize error ({target_id}): {err}");
            }
            entry.surface_mut().set_cell_metrics(metrics);
            if let Some(outer) = contextual_outer {
                entry
                    .surface_mut()
                    .set_grid_content_rect(embedded_terminal_content_rect(outer));
            }
        }
        if let Some(pool) = pool_opt.as_ref() {
            entry.attach_stream_pooled_with_initial(
                pool,
                stream,
                spec.decoder,
                spec.initial_bytes,
                spec.initial_is_raw_replay,
                is_active,
            )?;
        } else {
            entry.attach_stream_with_decoder(stream, spec.decoder)?;
            if !spec.initial_bytes.is_empty() {
                if spec.initial_is_raw_replay {
                    entry.feed_replay_bytes(spec.initial_bytes);
                } else if let Err(err) = entry.feed_framed_bytes(spec.initial_bytes) {
                    entry.detach_stream();
                    return Err(err);
                }
            }
        }
        if let Some(theme) = theme_opt.as_ref() {
            entry.set_theme_colors(theme);
        }
        let mut tele = *entry.telemetry();
        tele.link_offline = false;
        entry.set_telemetry(tele);
        self.reconcile_pool_activity();
        Ok(())
    }

    fn contextual_outer_rect_for_session(&self, session_id: &str) -> Option<Rect> {
        for slot in [
            TerminalSlotId::BuddyModalContext,
            TerminalSlotId::RightPanelContext,
        ] {
            if self.slot_session_id(slot) == Some(session_id) {
                return self.slot_record(slot).outer_rect;
            }
        }
        None
    }

    fn contextual_outer_rect_for_key(&self, context_key: &str) -> Option<Rect> {
        for slot in [
            TerminalSlotId::BuddyModalContext,
            TerminalSlotId::RightPanelContext,
        ] {
            let rec = self.slot_record(slot);
            if rec.context_key.as_deref() == Some(context_key) {
                return rec.outer_rect;
            }
        }
        None
    }

    /// Synchronizes visibility, context-key mounts, and per-slot viewport geometry across
    /// primary and embedded contextual slots, automatically reconciling [`PtyWorkerPool`] activity.
    ///
    /// When `force_resize` is `true`, attached contextual slots with `sync_grid == true` report
    /// a [`ResizeRequest`] even if their local grid dims already match (used on initial attach
    /// and explicit `Cmd+R` refresh); steady-state calls allocate zero `ResizeRequest`s when dims
    /// are unchanged.
    pub fn sync_slots(&mut self, specs: &[SlotViewSpec<'_>], force_resize: bool) -> SlotSyncOutcome {
        let mut outcome = SlotSyncOutcome::default();
        let metrics = self.cell_metrics;
        for spec in specs {
            match spec.slot {
                TerminalSlotId::Primary => {
                    self.primary_slot.outer_rect = spec.outer_rect;
                    let content = spec
                        .outer_rect
                        .map(|outer| self.active_session().grid_content_rect(outer));
                    self.primary_slot.content_rect = content;
                    if let Some(rect) = content {
                        if let Some(term) = self.sessions.get_mut(&self.active_session_id) {
                            term.surface_mut().set_grid_content_rect(rect);
                        }
                    }
                }
                TerminalSlotId::RightPanelContext | TerminalSlotId::BuddyModalContext => {
                    let content = spec.outer_rect.map(embedded_terminal_content_rect);
                    {
                        let rec = self.slot_record_mut(spec.slot);
                        rec.context_key = spec.context_key.map(str::to_owned);
                        rec.outer_rect = spec.outer_rect;
                        rec.content_rect = content;
                    }
                    let sid = spec
                        .context_key
                        .and_then(|key| self.contextual_pty_by_key.get(key))
                        .cloned();
                    if let (Some(sid), Some(outer), Some(content)) = (sid, spec.outer_rect, content)
                    {
                        if let Some(term) = self.sessions.get_mut(&sid) {
                            term.surface_mut().set_cell_metrics(metrics);
                            term.surface_mut().set_grid_content_rect(content);
                            if spec.sync_grid {
                                let (cols, rows) = embedded_grid_dims(outer, metrics);
                                let cur = (term.cols(), term.rows());
                                if cur != (cols, rows) {
                                    match term.resize(cols, rows) {
                                        Ok(req) => {
                                            outcome.any_local_resize = true;
                                            if term.is_attached() {
                                                outcome.resized.push(req);
                                            }
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "owo-mux contextual slot resize error ({sid}): {err}"
                                            );
                                        }
                                    }
                                } else if force_resize && term.is_attached() {
                                    let (xpixel, ypixel) =
                                        terminal_pixel_dims_with_metrics(cols, rows, metrics);
                                    outcome.resized.push(ResizeRequest {
                                        session_id: sid,
                                        cols,
                                        rows,
                                        xpixel,
                                        ypixel,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        self.reconcile_pool_activity();
        outcome
    }

    /// Resizes the active primary session (and all non-contextual primary sessions when
    /// `sync_all_primary` is `true`) without ever mutating embedded contextual slot dimensions.
    pub fn resize_primary(
        &mut self,
        cols: u16,
        rows: u16,
        sync_all_primary: bool,
    ) -> Result<ResizeRequest, TerminalError> {
        let req = self.active_session_mut().resize(cols, rows)?;
        if sync_all_primary {
            self.dims = (cols, rows);
            let ctx_ids: HashSet<String> = self.contextual_pty_by_key.values().cloned().collect();
            let active_id = self.active_session_id.clone();
            for (id, session) in &mut self.sessions {
                if id != &active_id && !ctx_ids.contains(id) {
                    if let Err(err) = session.resize(cols, rows) {
                        eprintln!("owo-mux background primary resize error ({id}): {err}");
                    }
                }
            }
        }
        Ok(req)
    }

    /// Applies workspace-wide broadcast configuration, pool installation, or transient UI reset.
    pub fn apply_config(&mut self, cfg: WorkspaceConfig<'_>) {
        match cfg {
            WorkspaceConfig::Theme(theme) => {
                self.theme_palette = Some(theme.clone());
                for session in self.sessions.values_mut() {
                    session.set_theme_colors(theme);
                }
            }
            WorkspaceConfig::CellMetrics(metrics) => {
                self.cell_metrics = metrics;
                for session in self.sessions.values_mut() {
                    session.set_cell_metrics(metrics);
                }
            }
            WorkspaceConfig::HostTelemetry(telemetry) => {
                self.host_telemetry = telemetry;
                for session in self.sessions.values_mut() {
                    let mut next = *session.telemetry();
                    next.cpu_pct = telemetry.cpu_pct;
                    next.ram_pct = telemetry.ram_pct;
                    next.ssd_pct = telemetry.ssd_pct;
                    session.set_telemetry(next);
                }
            }
            WorkspaceConfig::PtyPool(pool) => {
                self.pty_pool = Some(pool);
            }
            WorkspaceConfig::ContextAgent { agent, effort } => {
                self.context_agent_pref = agent.to_owned();
                self.context_agent_effort = effort.to_owned();
            }
            WorkspaceConfig::DetachAll => {
                for session in self.sessions.values_mut() {
                    session.detach_stream();
                }
            }
            WorkspaceConfig::ResetTransient(kind) => {
                for session in self.sessions.values_mut() {
                    match kind {
                        WorkspaceTransientReset::ClearHover => {
                            session.surface_mut().clear_hover();
                        }
                        WorkspaceTransientReset::PointerUp => {
                            session.surface_mut().handle_pointer_up();
                        }
                        WorkspaceTransientReset::CloseAllSearches => {
                            session.surface_mut().close_search();
                        }
                        WorkspaceTransientReset::ClearImePreedit => {
                            session.surface_mut().set_ime_preedit(None);
                        }
                        WorkspaceTransientReset::WindowBlur => {
                            session.surface_mut().clear_hover();
                            session.surface_mut().set_ime_preedit(None);
                            session.surface_mut().reset_transient_gestures();
                        }
                    }
                }
            }
            WorkspaceConfig::SyncVisibleFromSlots => {
                let ids: [Option<String>; 3] = [
                    self.slot_session_id(TerminalSlotId::Primary)
                        .map(str::to_owned),
                    self.slot_session_id(TerminalSlotId::RightPanelContext)
                        .map(str::to_owned),
                    self.slot_session_id(TerminalSlotId::BuddyModalContext)
                        .map(str::to_owned),
                ];
                for sid in ids.into_iter().flatten() {
                    if let Some(session) = self.sessions.get_mut(&sid) {
                        if session.is_pooled() {
                            session.sync_from_slot();
                        }
                    }
                }
            }
        }
    }

    /// Applies a contextual binding or ensure-gating mutation and reconciles pool activity.
    pub fn mutate_contextual(&mut self, op: ContextualOp<'_>) -> ContextualOpResult {
        match op {
            ContextualOp::TryBeginEnsure {
                context_key,
                now_ms,
                pane_rect,
            } => {
                if self.context_agent_pref.eq_ignore_ascii_case("off")
                    || self.contextual_pty_by_key.contains_key(context_key)
                    || self
                        .contextual_ensure_backoff_until
                        .get(context_key)
                        .is_some_and(|&until| now_ms < until)
                    || !self.contextual_ensure_keys.insert(context_key.to_owned())
                {
                    return ContextualOpResult::EnsureSkipped;
                }
                let outer = pane_rect.or_else(|| self.contextual_outer_rect_for_key(context_key));
                let (cols, rows) = outer.map_or(CONTEXTUAL_DEFAULT_DIMS, |rect| {
                    embedded_grid_dims(rect, self.cell_metrics)
                });
                ContextualOpResult::EnsureAllowed {
                    cols,
                    rows,
                    agent: self.context_agent_pref.clone(),
                    effort: self.context_agent_effort.clone(),
                }
            }
            ContextualOp::AllowReensure(context_key) => {
                self.contextual_ensure_keys.remove(context_key);
                ContextualOpResult::Done
            }
            ContextualOp::Bind {
                context_key,
                session_id,
                agent_pill,
            } => {
                self.contextual_ensure_keys.remove(context_key);
                self.contextual_ensure_backoff_until.remove(context_key);
                self.contextual_pty_by_key
                    .insert(context_key.to_owned(), session_id.to_owned());
                if let Some(explicit) = agent_pill.map(str::trim).filter(|s| !s.is_empty()) {
                    self.contextual_pill_by_key
                        .insert(context_key.to_owned(), explicit.to_owned());
                }
                self.reconcile_pool_activity();
                ContextualOpResult::Done
            }
            ContextualOp::ClearKey(context_key) => {
                let removed = self.contextual_pty_by_key.remove(context_key);
                if let Some(ref sid) = removed {
                    // Preserve a promoted session that has already been selected into Primary.
                    if self.active_session_id != *sid {
                        let _ = self.remove_session(sid);
                    }
                }
                self.contextual_ensure_keys.remove(context_key);
                self.contextual_ensure_backoff_until.remove(context_key);
                self.contextual_pill_by_key.remove(context_key);
                self.reconcile_pool_activity();
                ContextualOpResult::ClearedSession(removed)
            }
            ContextualOp::ClearSession(session_id) => {
                let key = self
                    .contextual_pty_by_key
                    .iter()
                    .find_map(|(k, v)| (v == session_id).then(|| k.clone()));
                if let Some(key) = key {
                    self.mutate_contextual(ContextualOp::ClearKey(&key))
                } else {
                    ContextualOpResult::ClearedSession(None)
                }
            }
            ContextualOp::FailEnsure {
                context_key,
                retry_after_ms,
            } => {
                let res = self.mutate_contextual(ContextualOp::ClearKey(context_key));
                self.contextual_ensure_backoff_until
                    .insert(context_key.to_owned(), retry_after_ms);
                res
            }
        }
    }

    /// Returns `(bound_session_id, effective_agent_pill)` for `context_key`.
    #[must_use]
    pub fn contextual_binding(&self, context_key: &str) -> (Option<&str>, String) {
        let sid = self
            .contextual_pty_by_key
            .get(context_key)
            .map(String::as_str);
        let pill = self
            .contextual_pill_by_key
            .get(context_key)
            .cloned()
            .unwrap_or_else(|| self.default_agent_pill());
        (sid, pill)
    }

    /// Iterates every live `(context_key, session_id)` contextual binding.
    pub fn contextual_bindings(&self) -> impl Iterator<Item = (&str, &str)> {
        self.contextual_pty_by_key
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    fn slot_content_rect(&self, id: TerminalSlotId) -> Option<Rect> {
        let rec = self.slot_record(id);
        rec.content_rect.or_else(|| match id {
            TerminalSlotId::Primary => rec
                .outer_rect
                .map(|outer| self.active_session().grid_content_rect(outer)),
            TerminalSlotId::RightPanelContext | TerminalSlotId::BuddyModalContext => {
                rec.outer_rect.map(embedded_terminal_content_rect)
            }
        })
    }

    /// Returns a read-only snapshot of placement `slot` (primary or embedded contextual)
    /// without acquiring any `GhosttyVt` mutex.
    #[must_use]
    pub fn slot(&self, id: TerminalSlotId) -> SlotSnapshot<'_> {
        let rec = self.slot_record(id);
        let session_id = self.slot_session_id(id);
        let session = match id {
            TerminalSlotId::Primary => Some(self.active_session()),
            TerminalSlotId::RightPanelContext | TerminalSlotId::BuddyModalContext => {
                session_id.and_then(|sid| self.sessions.get(sid))
            }
        };
        let visible = match id {
            TerminalSlotId::Primary => self.primary_slot_is_live(),
            TerminalSlotId::RightPanelContext | TerminalSlotId::BuddyModalContext => {
                rec.context_key.is_some()
            }
        };
        SlotSnapshot {
            slot: id,
            session_id,
            session,
            outer_rect: rec.outer_rect,
            content_rect: self.slot_content_rect(id),
            visible,
        }
    }

    /// Hit-tests `pt` against visible slots in z-order (`BuddyModalContext` -> `RightPanelContext` -> `Primary`).
    #[must_use]
    pub fn slot_at_point(&self, pt: (f64, f64), content_only: bool) -> Option<SlotSnapshot<'_>> {
        for id in [
            TerminalSlotId::BuddyModalContext,
            TerminalSlotId::RightPanelContext,
            TerminalSlotId::Primary,
        ] {
            let visible = match id {
                TerminalSlotId::Primary => self.primary_slot_is_live(),
                TerminalSlotId::RightPanelContext | TerminalSlotId::BuddyModalContext => {
                    self.slot_record(id).context_key.is_some()
                }
            };
            if !visible || self.slot_session_id(id).is_none() {
                continue;
            }
            let rect = if content_only {
                self.slot_content_rect(id)
            } else {
                self.slot_record(id).outer_rect
            };
            if rect.is_some_and(|r| point_in_rect(r, pt, content_only)) {
                return Some(self.slot(id));
            }
        }
        None
    }

    /// Computes a combined overlay fingerprint covering the primary terminal surface,
    /// optional empty placeholder, right-panel contextual focus state, and every visible
    /// contextual slot's overlay fingerprint, VT generation, and scrollback offset.
    #[must_use]
    pub fn overlay_fingerprint(
        &self,
        empty_placeholder: Option<&str>,
        right_panel_ctx_focused: bool,
    ) -> u64 {
        let mut h = self.active_session().surface().overlay_fingerprint();
        if let Some(placeholder) = empty_placeholder {
            for &b in placeholder.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        h ^= u64::from(right_panel_ctx_focused);
        h = h.wrapping_mul(0x0100_0000_01b3);
        for slot_id in [
            TerminalSlotId::BuddyModalContext,
            TerminalSlotId::RightPanelContext,
        ] {
            if let Some(term) = self.slot(slot_id).session {
                h ^= term.surface().overlay_fingerprint();
                h = h.wrapping_mul(0x0100_0000_01b3);
                h ^= term.with_vt(GhosttyVt::generation);
                h = h.wrapping_mul(0x0100_0000_01b3);
                h ^= term.with_vt(GhosttyVt::scroll_offset) as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        h
    }

    /// Drains output across visible and hidden sessions (`background_only == false`) or syncs
    /// only hidden pooled sessions (`background_only == true`), routing all visible primary and
    /// contextual slot bytes into `active_bytes`, forwarding OSC 52 clipboard stores strictly
    /// from `focused` (draining and discarding unfocused slots), and isolating hidden slots
    /// into `bg_bytes`.
    pub fn poll(
        &mut self,
        background_only: bool,
        focused: Option<TerminalSlotId>,
    ) -> Result<WorkspacePollOutcome, TerminalError> {
        let active_sid = self.active_session_id.clone();
        let right_sid = self
            .slot_session_id(TerminalSlotId::RightPanelContext)
            .map(str::to_owned);
        let buddy_sid = self
            .slot_session_id(TerminalSlotId::BuddyModalContext)
            .map(str::to_owned);
        let focused_sid = focused
            .and_then(|slot| self.slot_session_id(slot))
            .map(str::to_owned);

        if background_only {
            let mut bg_bytes = 0usize;
            let mut status_changed = false;
            for (sid, term) in &mut self.sessions {
                if sid == &active_sid
                    || right_sid.as_deref() == Some(sid.as_str())
                    || buddy_sid.as_deref() == Some(sid.as_str())
                {
                    continue;
                }
                if term.is_pooled() {
                    match term.sync_pooled_output() {
                        Ok((a, b, sc)) => {
                            bg_bytes = bg_bytes.saturating_add(a).saturating_add(b);
                            status_changed |= sc;
                        }
                        Err(err) => {
                            eprintln!("owo-mux background pooled sync error ({sid}): {err}");
                            status_changed = true;
                        }
                    }
                    let _ = term.take_pending_clipboard_store();
                }
            }
            return Ok(WorkspacePollOutcome {
                active_bytes: 0,
                bg_bytes,
                status_changed,
                clipboard_copy: None,
            });
        }

        let active_res = if self.active_session().is_pooled() {
            self.active_session_mut().sync_pooled_output()
        } else {
            self.active_session_mut()
                .poll_output()
                .map(|n| (n, 0usize, false))
        };
        let active_clip = self.active_session_mut().take_pending_clipboard_store();
        let mut clipboard_copy = if focused_sid.as_deref() == Some(active_sid.as_str()) {
            active_clip
        } else {
            None
        };
        let mut visible_ctx_bytes = 0usize;
        let mut bg_total = 0usize;
        let mut other_status_changed = false;

        for (sid, term) in &mut self.sessions {
            if sid == &active_sid {
                continue;
            }
            let is_visible_ctx = right_sid.as_deref() == Some(sid.as_str())
                || buddy_sid.as_deref() == Some(sid.as_str());
            let drained = if term.is_pooled() {
                match term.sync_pooled_output() {
                    Ok((a, b, sc)) => {
                        other_status_changed |= sc;
                        Some(a.saturating_add(b))
                    }
                    Err(err) => {
                        eprintln!("owo-mux pooled terminal sync error ({sid}): {err}");
                        other_status_changed = true;
                        None
                    }
                }
            } else if term.is_attached() {
                match term.poll_output() {
                    Ok(n) => Some(n),
                    Err(err) => {
                        eprintln!("owo-mux terminal poll error ({sid}): {err}");
                        other_status_changed = true;
                        None
                    }
                }
            } else {
                continue;
            };
            if let Some(n) = drained {
                if is_visible_ctx {
                    visible_ctx_bytes = visible_ctx_bytes.saturating_add(n);
                } else {
                    bg_total = bg_total.saturating_add(n);
                }
            }
            let clip = term.take_pending_clipboard_store();
            if focused_sid.as_deref() == Some(sid.as_str()) && clip.is_some() {
                clipboard_copy = clip;
            }
        }

        active_res.map(|(active_bytes, extra_bg, active_sc)| WorkspacePollOutcome {
            active_bytes: active_bytes.saturating_add(visible_ctx_bytes),
            bg_bytes: bg_total.saturating_add(extra_bg),
            status_changed: active_sc || other_status_changed,
            clipboard_copy,
        })
    }

    /// Routes keyboard, text/paste, pointer, scroll, search, selection, focus, or IME operations
    /// uniformly onto `slot` (primary or contextual).
    pub fn dispatch_slot_input(
        &mut self,
        slot: TerminalSlotId,
        input: TerminalSlotInput<'_>,
    ) -> TerminalSlotInputOutcome {
        let target_sid = match slot {
            TerminalSlotId::Primary => {
                self.restore_active_session();
                self.active_session_id.clone()
            }
            TerminalSlotId::RightPanelContext | TerminalSlotId::BuddyModalContext => {
                let Some(sid) = self.slot_session_id(slot).map(str::to_owned) else {
                    return TerminalSlotInputOutcome::NoOp;
                };
                sid
            }
        };

        if let TerminalSlotInput::SetImePreedit(preedit) = input {
            if preedit.is_some() {
                for (sid, session) in &mut self.sessions {
                    if sid != &target_sid {
                        session.surface_mut().set_ime_preedit(None);
                    }
                }
            }
            if let Some(term) = self.sessions.get_mut(&target_sid) {
                term.surface_mut().set_ime_preedit(preedit);
                return TerminalSlotInputOutcome::LocalChanged;
            }
            return TerminalSlotInputOutcome::NoOp;
        }

        let content_rect = self.slot_content_rect(slot);

        if matches!(input, TerminalSlotInput::PointerHover { .. }) {
            for (sid, session) in &mut self.sessions {
                if sid != &target_sid {
                    session.surface_mut().clear_hover();
                }
            }
        }

        let Some(term) = self.sessions.get_mut(&target_sid) else {
            return TerminalSlotInputOutcome::NoOp;
        };

        match input {
            TerminalSlotInput::Text {
                text,
                is_paste,
                shift_held,
                key_event_kind,
            } => {
                if !term.is_attached() {
                    return TerminalSlotInputOutcome::NoOp;
                }
                term.surface_mut().clear_selection();
                term.with_vt_mut(GhosttyVt::scroll_to_bottom);
                let res = if is_paste {
                    term.send_paste(text)
                } else {
                    let filtered: String = text
                        .chars()
                        .filter(|&c| !is_appkit_function_pua(c))
                        .collect();
                    if filtered.is_empty() {
                        return TerminalSlotInputOutcome::PtyWritten { bytes: 0 };
                    }
                    let mode = term.with_vt(GhosttyVt::modes);
                    let mut chars = filtered.chars();
                    let kitty_text_key = mode.contains(TermModes::REPORT_ALL_KEYS_AS_ESC)
                        || (key_event_kind == TerminalKeyEventKind::Repeat
                            && mode.contains(TermModes::REPORT_EVENT_TYPES));
                    if kitty_text_key {
                        if let (Some(ch), None) = (chars.next(), chars.next()) {
                            let base = if ch.is_ascii_uppercase() {
                                ch.to_ascii_lowercase()
                            } else {
                                ch
                            };
                            let shifted = (ch != base).then_some(ch);
                            let mods = TerminalModifiers {
                                shift: shift_held || ch.is_ascii_uppercase(),
                                ..Default::default()
                            };
                            if let Some(seq) = encode_key_event(
                                TerminalKey::Char {
                                    base,
                                    shifted,
                                    text: Some(ch),
                                },
                                mods,
                                key_event_kind,
                                mode,
                            ) {
                                return match term.send_input(&seq) {
                                    Ok(bytes) => TerminalSlotInputOutcome::PtyWritten { bytes },
                                    Err(err) => {
                                        TerminalSlotInputOutcome::WriteError(err.to_string())
                                    }
                                };
                            }
                        }
                    }
                    term.send_input(filtered.as_bytes())
                };
                match res {
                    Ok(bytes) => TerminalSlotInputOutcome::PtyWritten { bytes },
                    Err(err) => TerminalSlotInputOutcome::WriteError(err.to_string()),
                }
            }
            TerminalSlotInput::Key { key, mods, kind } => {
                if !term.is_attached() {
                    return TerminalSlotInputOutcome::NoOp;
                }
                let mode = term.with_vt(GhosttyVt::modes);
                let Some(seq) = encode_key_event(key, mods, kind, mode) else {
                    return TerminalSlotInputOutcome::NoOp;
                };
                if kind != TerminalKeyEventKind::Release && key != TerminalKey::Escape {
                    term.surface_mut().clear_selection();
                    term.with_vt_mut(GhosttyVt::scroll_to_bottom);
                }
                match term.send_input(&seq) {
                    Ok(bytes) => TerminalSlotInputOutcome::PtyWritten { bytes },
                    Err(err) => TerminalSlotInputOutcome::WriteError(err.to_string()),
                }
            }
            TerminalSlotInput::RawBytes(bytes) => {
                if !term.is_attached() {
                    return TerminalSlotInputOutcome::NoOp;
                }
                term.surface_mut().clear_selection();
                term.with_vt_mut(GhosttyVt::scroll_to_bottom);
                match term.send_input(bytes) {
                    Ok(n) => TerminalSlotInputOutcome::PtyWritten { bytes: n },
                    Err(err) => TerminalSlotInputOutcome::WriteError(err.to_string()),
                }
            }
            TerminalSlotInput::PageScroll {
                is_up,
                mods,
                kind,
                lines,
            } => {
                let in_alt = term.is_attached()
                    && term.with_vt(GhosttyVt::modes).contains(TermModes::ALT_SCREEN);
                if term.is_attached() && (in_alt || mods.any()) {
                    let tkey = if is_up {
                        TerminalKey::PageUp
                    } else {
                        TerminalKey::PageDown
                    };
                    let mode = term.with_vt(GhosttyVt::modes);
                    if let Some(seq) = encode_key_event(tkey, mods, kind, mode) {
                        return match term.send_input(&seq) {
                            Ok(bytes) => TerminalSlotInputOutcome::PtyWritten { bytes },
                            Err(err) => TerminalSlotInputOutcome::WriteError(err.to_string()),
                        };
                    }
                }
                term.with_vt_mut(|vt| vt.scroll_lines(lines));
                TerminalSlotInputOutcome::LocalChanged
            }
            TerminalSlotInput::Scroll { pt, dx, dy, mods } => {
                if let Some(rect) = content_rect {
                    term.surface_mut().set_grid_content_rect(rect);
                }
                let attached = term.is_attached();
                match term
                    .surface_mut()
                    .handle_scroll_precise(pt, dx, dy, mods, attached)
                {
                    SurfaceScrollAction::None => TerminalSlotInputOutcome::NoOp,
                    SurfaceScrollAction::Accumulated => TerminalSlotInputOutcome::Scrolled {
                        offset: None,
                        pty_bytes: false,
                    },
                    SurfaceScrollAction::Scrollback { offset } => {
                        TerminalSlotInputOutcome::Scrolled {
                            offset: Some(offset),
                            pty_bytes: false,
                        }
                    }
                    SurfaceScrollAction::PtyBytes(bytes) => match term.send_input(&bytes) {
                        Ok(_) => TerminalSlotInputOutcome::Scrolled {
                            offset: None,
                            pty_bytes: true,
                        },
                        Err(err) => TerminalSlotInputOutcome::WriteError(err.to_string()),
                    },
                }
            }
            TerminalSlotInput::PointerDown {
                pt,
                mods,
                shift_held,
            } => {
                if let Some(rect) = content_rect {
                    term.surface_mut().set_grid_content_rect(rect);
                }
                if !(shift_held && term.surface().selection().is_some()) {
                    term.surface_mut().clear_selection();
                }
                let _ = term.surface_mut().handle_click_count(pt, 1, mods);
                TerminalSlotInputOutcome::LocalChanged
            }
            TerminalSlotInput::PointerDrag { pt, mods } => {
                if let Some(rect) = content_rect {
                    term.surface_mut().set_grid_content_rect(rect);
                }
                if term.surface_mut().handle_drag(pt, mods) {
                    TerminalSlotInputOutcome::LocalChanged
                } else {
                    TerminalSlotInputOutcome::NoOp
                }
            }
            TerminalSlotInput::PointerClick {
                pt,
                count,
                mods,
                shift_held,
            } => {
                if let Some(rect) = content_rect {
                    term.surface_mut().set_grid_content_rect(rect);
                }
                let was_selecting = term.surface().is_selecting();
                if count >= 2 {
                    let _ = term
                        .surface_mut()
                        .handle_click_count(pt, u32::from(count), mods);
                    if !was_selecting {
                        term.surface_mut().handle_pointer_up();
                    }
                    return TerminalSlotInputOutcome::Clicked {
                        multi_count: Some(count),
                        shift_extended: false,
                    };
                }
                if shift_held && term.surface().selection().is_some() {
                    let _ = term.surface_mut().handle_click_count(pt, 1, mods);
                    if !was_selecting {
                        term.surface_mut().handle_pointer_up();
                    }
                    return TerminalSlotInputOutcome::Clicked {
                        multi_count: None,
                        shift_extended: true,
                    };
                }
                if !was_selecting {
                    term.surface_mut().clear_selection();
                }
                TerminalSlotInputOutcome::Clicked {
                    multi_count: None,
                    shift_extended: false,
                }
            }
            TerminalSlotInput::PointerHover { pt } => {
                if let Some(rect) = content_rect {
                    term.surface_mut().set_grid_content_rect(rect);
                }
                let _ = term.surface_mut().handle_hover(pt);
                TerminalSlotInputOutcome::LocalChanged
            }
            TerminalSlotInput::WindowFocus(focused) => {
                if !term.is_attached() {
                    return TerminalSlotInputOutcome::NoOp;
                }
                if let Some(seq) = encode_focus_event(focused, term.with_vt(GhosttyVt::modes)) {
                    match term.send_input(seq) {
                        Ok(bytes) => TerminalSlotInputOutcome::PtyWritten { bytes },
                        Err(err) => TerminalSlotInputOutcome::WriteError(err.to_string()),
                    }
                } else {
                    TerminalSlotInputOutcome::NoOp
                }
            }
            TerminalSlotInput::Search(op) => {
                match op {
                    TerminalSearchOp::Open => term.surface_mut().open_search(),
                    TerminalSearchOp::Close => term.surface_mut().close_search(),
                    TerminalSearchOp::Append(text) => {
                        let mut next = term.surface().search_state().query.clone();
                        next.push_str(text);
                        term.surface_mut().set_search_query(next);
                    }
                    TerminalSearchOp::PopChar => {
                        let mut next = term.surface().search_state().query.clone();
                        next.pop();
                        term.surface_mut().set_search_query(next);
                    }
                    TerminalSearchOp::Clear => {
                        term.surface_mut().set_search_query(String::new());
                    }
                    TerminalSearchOp::Next => {
                        let _ = term.surface_mut().search_next();
                    }
                    TerminalSearchOp::Prev => {
                        let _ = term.surface_mut().search_prev();
                    }
                }
                TerminalSlotInputOutcome::LocalChanged
            }
            TerminalSlotInput::SelectAll => {
                let _ = term.surface_mut().select_all();
                TerminalSlotInputOutcome::LocalChanged
            }
            TerminalSlotInput::ClearSelection => {
                if term.surface().selected_text().is_some() || term.surface().selection().is_some()
                {
                    term.surface_mut().clear_selection();
                    TerminalSlotInputOutcome::SelectionCleared
                } else {
                    TerminalSlotInputOutcome::NoOp
                }
            }
            TerminalSlotInput::ClearScrollback => {
                term.surface_mut().clear_scrollback();
                TerminalSlotInputOutcome::LocalChanged
            }
            TerminalSlotInput::SetImePreedit(_) => TerminalSlotInputOutcome::NoOp,
        }
    }

    /// Renders an embedded contextual slot (`RightPanelContext` or `BuddyModalContext`) into
    /// `scene` using its synced slot rect, returning `true` when the mounted session is attached
    /// or retains non-empty scrollback/visible screen content (so placeholders never overlap output).
    pub fn append_embedded_slot_scene(
        &self,
        render: EmbeddedSlotRender<'_>,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) -> bool {
        let snap = self.slot(render.slot);
        let (Some(term), Some(content)) = (snap.session, snap.content_rect) else {
            return false;
        };
        let has_content = term.is_attached() || term.has_non_empty_content();
        if !has_content || content.width <= 0.0 || content.height <= 0.0 {
            return has_content;
        }
        let glow_start = scene.glows.len();
        let quad_start = scene.quads.len();
        let sprite_start = scene.sprites.len();
        let text_start = scene.texts.len();
        scene.push_quad(
            SceneQuad::new(
                render.bg_id,
                "terminal_surface_bg",
                content.x,
                content.y,
                content.width,
                content.height,
                theme.tokens.term_bg,
            )
            .with_z_layer(Z_PANEL),
        );
        term.surface().append_surface_scene_in_rect_with_options(
            content,
            render.opts,
            theme,
            scene,
            hit_rects,
        );
        if render.base_z != Z_PANEL {
            let delta = render.base_z.saturating_sub(Z_PANEL);
            for g in &mut scene.glows[glow_start..] {
                g.z_layer = g.z_layer.saturating_add(delta);
            }
            for q in &mut scene.quads[quad_start..] {
                q.z_layer = q.z_layer.saturating_add(delta);
            }
            for s in &mut scene.sprites[sprite_start..] {
                s.z_layer = s.z_layer.saturating_add(delta);
            }
            for t in &mut scene.texts[text_start..] {
                t.z_layer = t.z_layer.saturating_add(delta);
            }
        }
        true
    }

    /// Drains pending OSC 7 `(session_id, path, host)` changes across primary and contextual sessions.
    pub fn drain_pending_cwds(&mut self) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        let active_sid = self.active_session_id.clone();
        if let Some((path, host)) = self.active_session_mut().take_pending_cwd_change() {
            out.push((active_sid.clone(), path, host));
        }
        for (sid, term) in &mut self.sessions {
            if sid == &active_sid {
                continue;
            }
            if let Some((path, host)) = term.take_pending_cwd_change() {
                out.push((sid.clone(), path, host));
            }
        }
        out
    }

    /// Drains dirty OSC title/status/command candidate triples `[program_title, surface_title, active_command]`
    /// across all sessions (zero allocations when no session signaled a title change).
    pub fn drain_dirty_title_candidates(&mut self) -> Vec<(String, [Option<String>; 3])> {
        let mut out = Vec::new();
        let active_sid = self.active_session_id.clone();
        if let Some(active) = self.sessions.get_mut(&active_sid) {
            if active.take_pending_title_signal_dirty() {
                out.push((
                    active_sid.clone(),
                    [
                        active.active_program_title().map(str::to_owned),
                        active.surface().title().map(str::to_owned),
                        active.active_command().map(str::to_owned),
                    ],
                ));
            }
        }
        for (sid, term) in &mut self.sessions {
            if sid == &active_sid {
                continue;
            }
            if term.take_pending_title_signal_dirty() {
                out.push((
                    sid.clone(),
                    [
                        term.active_program_title().map(str::to_owned),
                        term.surface().title().map(str::to_owned),
                        term.active_command().map(str::to_owned),
                    ],
                ));
            }
        }
        out
    }

    #[cfg(test)]
    fn set_clock(&mut self, clock: crate::clock::MuxClock) {
        self.clock = clock.clone();
        for session in self.sessions.values_mut() {
            session.with_vt_mut(|vt| vt.set_clock(clock.clone()));
        }
    }

    /// Renames a session key across the session map, primary pointer, and contextual bindings,
    /// preserving stream FD, VT scrollback, selection, and multi-slot pool activity.
    pub fn rekey_session(&mut self, old_id: &str, new_id: &str) -> bool {
        if old_id == new_id || self.sessions.contains_key(new_id) {
            return false;
        }
        let Some(mut session) = self.sessions.remove(old_id) else {
            return false;
        };
        session.set_session_id(new_id);
        self.sessions.insert(new_id.to_owned(), session);
        if self.active_session_id == old_id {
            self.active_session_id = new_id.to_owned();
        }
        for bound_sid in self.contextual_pty_by_key.values_mut() {
            if bound_sid == old_id {
                *bound_sid = new_id.to_owned();
            }
        }
        self.reconcile_pool_activity();
        true
    }

    /// Removes and detaches `session_id`, scrubbing any matching contextual bindings and
    /// reconciling multi-slot pool activity.
    pub fn remove_session(&mut self, session_id: &str) -> Option<TerminalSession> {
        let mut session = self.sessions.remove(session_id)?;
        session.detach_stream();
        if self.active_session_id == session_id {
            self.active_session_id.clear();
        }
        self.contextual_pty_by_key.retain(|_, v| v != session_id);
        self.contextual_pill_by_key
            .retain(|k, _| self.contextual_pty_by_key.contains_key(k));
        self.reconcile_pool_activity();
        Some(session)
    }

    /// Retains primary sessions accepted by `keep_primary` while always preserving live
    /// bound contextual PTY sessions and reconciling multi-slot pool activity.
    pub fn retain_sessions(&mut self, keep_primary: impl Fn(&str) -> bool) {
        let drop_ids: Vec<String> = self
            .sessions
            .keys()
            .filter(|id| !keep_primary(id) && !self.is_contextual_session_id(id))
            .cloned()
            .collect();
        for id in drop_ids {
            let _ = self.remove_session(&id);
        }
        self.reconcile_pool_activity();
    }

    /// Returns `(session_id, raw_fd)` for every currently attached PTY stream.
    #[must_use]
    pub fn attached_pty_fds(&self) -> Vec<(String, i32)> {
        self.sessions
            .iter()
            .filter_map(|(id, session)| session.attached_fd().map(|fd| (id.clone(), fd)))
            .collect()
    }

    /// Returns the installed [`PtyWorkerPool`], if any.
    #[must_use]
    pub fn pty_pool(&self) -> Option<&Arc<PtyWorkerPool>> {
        self.pty_pool.as_ref()
    }

    #[must_use]
    #[cfg(test)]
    fn pool_active_count(&self) -> usize {
        self.sessions
            .values()
            .filter(|session| session.slot().is_active())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{DEFAULT_BIOME, PaletteRegistry};
    use std::io::Write;

    #[test]
    fn terminal_grid_for_pane_matches_rendered_rows_without_clipping() -> Result<(), TerminalError>
    {
        let registry = PaletteRegistry::new();
        let theme = registry.resolve(DEFAULT_BIOME);
        let panes = [
            Rect::new(304.0, 68.0, 784.0, 820.0), // 1440x900 right panel open
            Rect::new(304.0, 68.0, 1112.0, 820.0), // 1440x900 right panel closed
            Rect::new(304.0, 68.0, 624.0, 720.0), // 1280x800 right panel open
            Rect::new(304.0, 68.0, 952.0, 720.0), // 1280x800 right panel closed
            Rect::new(304.0, 68.0, 624.0, 640.0), // 1280x720 right panel open
        ];
        for pane in panes {
            for show_offline in [false, true] {
                let mut term = TerminalSession::default_empty_80x24("grid-check");
                let mut tele = *term.telemetry();
                tele.link_offline = show_offline;
                term.set_telemetry(tele);

                let (cols, rows) = term.grid_for_pane(pane);
                assert_eq!((cols, rows), terminal_grid_for_pane(pane, show_offline));
                let _ = term.resize(cols, rows)?;

                let last_row = rows.saturating_sub(1);
                let marker = "ROW_END";
                let seq = format!("\x1b[2J\x1b[{rows};1H{marker}\x1b[{rows};{cols}H");
                term.feed_bytes(seq.as_bytes());

                let mut scene = RenderScene::new(
                    1_440,
                    900,
                    1.0,
                    theme.tokens.bg,
                    theme.skin.clone(),
                    theme.chrome_style,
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
                term.feed_bytes(extra_seq.as_bytes());
                let mut extra_scene = RenderScene::new(
                    1_440,
                    900,
                    1.0,
                    theme.tokens.bg,
                    theme.skin.clone(),
                    theme.chrome_style,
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
        let mut screen = TerminalSession::new_empty("vt", 80, 24)?;
        assert!(!screen.mouse_x10());
        assert!(!screen.mouse_sgr());
        assert!(!screen.mouse_reporting_enabled());
        assert!(
            screen
                .encode_mouse_event(TerminalMouseButton::Left, TerminalMouseAction::Press, 4, 2)
                .is_none()
        );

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
        assert!(
            screen
                .encode_mouse_event(TerminalMouseButton::Left, TerminalMouseAction::Press, 0, 0)
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn vt100_osc7_cwd_and_osc8_hyperlinks_fail_closed() -> Result<(), TerminalError> {
        let mut screen = TerminalSession::new_empty("vt", 40, 6)?;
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
                screen.cell_hyperlink(0, col).as_deref(),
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
        let mut screen = TerminalSession::new_empty("vt", 20, 6)?;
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
        let theme = registry.resolve(DEFAULT_BIOME);
        let mut term = TerminalSession::new_empty("attr-check", 40, 8)?;
        term.feed_bytes(
            "\x1b[3mital\x1b[23m \x1b[4mulin\x1b[24m 你a \u{250C}\u{2500}\u{E0B0} \x1b]8;;https://owo.sh\x07web\x1b]8;;\x07"
                .as_bytes(),
        );

        let row0 = term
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
            term.line_text(0).as_deref(),
            Some("ital ulin 你a ┌─\u{E0B0} web")
        );

        let mut scene = RenderScene::new(
            1_440,
            900,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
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
        // Box-drawing and Powerline glyphs route to pixel-snapped procedural sprites in SceneText
        // (zero 176B SDF `term_glyph_*` SceneQuads emitted).
        assert!(
            !scene.quads.iter().any(|q| q.id.starts_with("term_glyph_")),
            "procedural sprite path must emit zero legacy term_glyph_* quads"
        );
        assert!(
            scene
                .texts
                .iter()
                .any(|t| t.display_text().contains("┌─\u{E0B0}")),
            "box-drawing and Powerline glyphs must flow into CellGrid SceneText runs"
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

    #[test]
    fn ticket_450_vt100_retains_osc02_title_osc7501_status_and_osc133_semantic_prompt()
    -> Result<(), TerminalError> {
        let mut screen = TerminalSession::new_empty("vt", 80, 24)?;
        // Steady-state plain output does not flip title_signal_dirty.
        screen.feed_bytes(b"plain output\r\n");
        assert!(!screen.take_pending_title_signal_dirty());
        assert_eq!(screen.inferred_activity_title(), None);

        // 1. OSC 133;C active command populates active_command & inferred_activity_title.
        screen.feed_bytes(b"\x1b]133;C;cmdline_url=cargo%20test%20-p%20owo-mux\x07");
        assert!(screen.take_pending_title_signal_dirty());
        assert_eq!(screen.active_command(), Some("cargo test -p owo-mux"));
        assert_eq!(
            screen.inferred_activity_title().as_deref(),
            Some("cargo test -p owo-mux")
        );

        // 2. OSC 2 title overrides OSC 133 command and strips bidi (including U+061C) & control chars.
        screen.feed_bytes(b"\x1b]2;Fix \xe2\x80\xae\xd8\x9cOSC titles\x07");
        assert!(screen.take_pending_title_signal_dirty());
        assert_eq!(
            screen.inferred_activity_title().as_deref(),
            Some("Fix OSC titles")
        );

        // 3. OSC 7501 ProgramStatus title (base64 per Rex spec: "Auditing auth") takes highest
        //    precedence; state=clear reverts to OSC 2.
        screen.feed_bytes(b"\x1b]7501;state=working:app=claude:title=QXVkaXRpbmcgYXV0aA==\x07");
        assert!(screen.take_pending_title_signal_dirty());
        assert_eq!(screen.active_program_title(), Some("Auditing auth"));
        assert_eq!(
            screen.inferred_activity_title().as_deref(),
            Some("Auditing auth")
        );

        screen.feed_bytes(b"\x1b]7501;state=clear\x07");
        assert!(screen.take_pending_title_signal_dirty());
        assert_eq!(
            screen.inferred_activity_title().as_deref(),
            Some("Fix OSC titles")
        );

        // 4. Secret redaction: bidi-split tokens, Bearer, KEY=value, and Basic auth are scrubbed.
        screen.feed_bytes(
            b"\x1b]2;sk-\xe2\x80\x8eant-api03-secretvalue1234567890 API_KEY=topsecret Basic dXNlcjpwYXNz\x07",
        );
        let redacted = screen.inferred_activity_title().unwrap_or_default();
        assert!(
            redacted.contains("[REDACTED]")
                && !redacted.contains("secretvalue")
                && !redacted.contains("topsecret")
                && !redacted.contains("dXNlcjpwYXNz"),
            "mux OSC title sanitizer must redact bidi-split, KEY=value, and Basic secrets: {redacted:?}"
        );

        // 5. OSC 133;D clears active_command; RIS (\x1bc) clears title and active_command;
        //    Replay mode still retains OSC 0 title without emitting PtyWrite.
        screen.feed_bytes(b"\x1b]133;D;0\x07");
        assert!(screen.take_pending_title_signal_dirty());
        assert_eq!(screen.active_command(), None);

        screen.feed_bytes(b"\x1b]133;C;cmdline_url=sleep%205\x07");
        assert_eq!(screen.active_command(), Some("sleep 5"));
        screen.feed_bytes(b"\x1bc");
        assert_eq!(screen.active_command(), None);
        assert_eq!(screen.inferred_activity_title(), None);

        let mut replay_screen = TerminalSession::new_empty("vt", 80, 24)?;
        replay_screen.feed_replay_bytes(b"\x1b]0;Recovered Title\x07");
        assert!(replay_screen.take_pending_title_signal_dirty());
        assert_eq!(
            replay_screen.inferred_activity_title().as_deref(),
            Some("Recovered Title")
        );
        assert!(!replay_screen.has_pending_pty_writes());
        Ok(())
    }

    #[test]
    fn surface_mut_mutations_keep_vt100_screen_cached_metadata_coherent()
    -> Result<(), TerminalError> {
        let mut screen = TerminalSession::new_empty("vt", 80, 24)?;
        let mut events = Vec::new();
        screen.surface_mut().feed_bytes(
            b"\x1b]2;via-surface-mut\x07\x1b]7;file://localhost/tmp/s529\x07\
              \x1b]7501;state=working:app=claude:title=U29tZSBXb3Jr\x07\
              \x1b]7577;app=claude:session_id=s529\x07",
            FeedMode::Live,
            &mut events,
        );
        assert_eq!(screen.title(), Some("via-surface-mut"));
        assert_eq!(screen.cwd(), Some("/tmp/s529"));
        assert_eq!(screen.cwd_host(), "localhost");
        assert_eq!(screen.active_program_title(), Some("Some Work"));
        assert_eq!(
            screen
                .last_session_resume()
                .and_then(|r| r.session_id.as_deref()),
            Some("s529")
        );

        // Buffered DEC 2026 title update flushed through `surface_mut().force_flush_sync_update()`
        // and `surface_mut().clear_scrollback()` also refresh cached metadata coherently.
        screen.surface_mut().feed_bytes(
            b"\x1b[?2026h\x1b]2;buffered-title\x07",
            FeedMode::Live,
            &mut events,
        );
        assert_eq!(screen.title(), Some("via-surface-mut"));
        screen.surface_mut().force_flush_sync_update(&mut events);
        assert_eq!(screen.title(), Some("buffered-title"));

        screen.surface_mut().feed_bytes(
            b"\x1b[?2026h\x1b]2;cleared-flush-title\x07",
            FeedMode::Live,
            &mut events,
        );
        screen.surface_mut().clear_scrollback();
        assert_eq!(screen.title(), Some("cleared-flush-title"));
        Ok(())
    }

    fn attach_pair(
        workspace: &mut TerminalWorkspace,
        session_id: &str,
    ) -> Result<UnixStream, TerminalError> {
        let (client, peer) = UnixStream::pair().map_err(TerminalError::Io)?;
        workspace.ensure_session(session_id).attach_stream(client)?;
        Ok(peer)
    }

    fn assert_pool_active_exclusivity(workspace: &TerminalWorkspace) {
        assert!(
            workspace.pool_active_count() <= 1,
            "pool_active_count={} exceeds exclusive pool-active",
            workspace.pool_active_count(),
        );
        if let Some(active) = workspace.session(workspace.active_session_id()) {
            assert!(
                active.slot().is_active(),
                "active session must be pool-active"
            );
            assert_eq!(workspace.pool_active_count(), 1);
        }
    }

    #[test]
    fn terminal_workspace_counterexample_pool_broadcast_rekey_remove_and_sync_gate()
    -> Result<(), TerminalError> {
        let mut workspace = TerminalWorkspace::new("s1", true);
        workspace.ensure_session("s2");
        workspace.ensure_session("s3");
        let _s1_peer = attach_pair(&mut workspace, "s1")?;
        let mut s2_peer = attach_pair(&mut workspace, "s2")?;
        let _s3_peer = attach_pair(&mut workspace, "s3")?;
        let _ = workspace.select_active("s1");
        assert_pool_active_exclusivity(&workspace);

        let registry = PaletteRegistry::new();
        let theme = registry.resolve(DEFAULT_BIOME);
        let metrics = crate::raster::TerminalCellMetrics {
            font_size: 13.0,
            cell_width: 9.0,
            line_height: 18.0,
            scale: 1.0,
        };
        let host = TelemetryStripData {
            ctx_pct: None,
            five_h_pct: None,
            seven_d_pct: None,
            pace_delta_pct: None,
            cpu_pct: 41,
            ram_pct: 52,
            ssd_pct: 63,
            link_offline: false,
        };

        // (a) Switch active s1 -> s2.
        let _ = workspace.select_active("s2");
        assert_eq!(workspace.active_session_id(), "s2");
        assert_pool_active_exclusivity(&workspace);
        assert!(
            !workspace
                .session("s1")
                .is_some_and(|session| session.slot().is_active())
        );
        assert!(
            !workspace
                .session("s3")
                .is_some_and(|session| session.slot().is_active())
        );

        // (b) Broadcast theme, metrics, and host telemetry to every session.
        workspace.apply_config(WorkspaceConfig::Theme(&theme));
        workspace.apply_config(WorkspaceConfig::CellMetrics(metrics));
        workspace.apply_config(WorkspaceConfig::HostTelemetry(host));
        for id in ["s1", "s2", "s3"] {
            let session = workspace.session(id).ok_or(TerminalError::NotAttached)?;
            assert_eq!(session.cell_metrics(), metrics);
            assert_eq!(session.telemetry().cpu_pct, 41);
            assert_eq!(session.telemetry().ram_pct, 52);
            assert_eq!(session.telemetry().ssd_pct, 63);
        }
        let _ = workspace.select_active("s1");
        assert_eq!(
            workspace
                .session("s1")
                .ok_or(TerminalError::NotAttached)?
                .cell_metrics(),
            metrics
        );
        let _ = workspace.select_active("s2");
        assert_pool_active_exclusivity(&workspace);

        // (c) Rekey active s2 -> s2_renamed and write output to parked s1 and active s2_renamed.
        let s2_fd = workspace
            .session("s2")
            .and_then(TerminalSession::attached_fd)
            .ok_or(TerminalError::NotAttached)?;
        if let Some(session) = workspace.session_mut("s2") {
            session.feed_bytes(b"keep-scrollback");
            session.set_selection(TerminalSelection {
                anchor: (0, 0),
                focus: (0, 4),
            });
        }
        assert!(workspace.rekey_session("s2", "s2_renamed"));
        assert_eq!(workspace.active_session_id(), "s2_renamed");
        assert!(workspace.session("s2").is_none());
        let renamed = workspace
            .session("s2_renamed")
            .ok_or(TerminalError::NotAttached)?;
        assert_eq!(renamed.attached_fd(), Some(s2_fd));
        assert_eq!(renamed.line_text(0).as_deref(), Some("keep-scrollback"));
        assert!(renamed.selection().is_some());
        assert_pool_active_exclusivity(&workspace);

        if let Some(session) = workspace.session_mut("s1") {
            session.feed_bytes(b"\r\nparked-s1");
            assert!(
                session
                    .visible_lines()
                    .iter()
                    .any(|line| line.contains("parked-s1"))
            );
        }
        s2_peer
            .write_all(b"\r\nlive-s2")
            .map_err(TerminalError::Io)?;
        if let Some(session) = workspace.session_mut("s2_renamed") {
            let _ = session.poll_output()?;
            assert!(
                session
                    .visible_lines()
                    .iter()
                    .any(|line| line.contains("live-s2"))
            );
        }

        // (d) Switch s2_renamed -> s3 and remove s1; FD must detach.
        let s1_fd = workspace
            .session("s1")
            .and_then(TerminalSession::attached_fd)
            .ok_or(TerminalError::NotAttached)?;
        let _ = workspace.select_active("s3");
        assert_pool_active_exclusivity(&workspace);
        let removed = workspace.remove_session("s1");
        assert!(removed.is_some());
        assert!(workspace.session("s1").is_none());
        assert!(
            workspace
                .attached_pty_fds()
                .iter()
                .all(|(id, fd)| id != "s1" && *fd != s1_fd)
        );
        if let Some(removed) = removed.as_ref() {
            assert!(!removed.is_attached());
            assert_eq!(removed.attached_fd(), None);
        }

        // Subsequent sessions inherit broadcast defaults.
        let fresh = workspace.ensure_session("s4");
        assert_eq!(fresh.cell_metrics(), metrics);
        assert_eq!(fresh.telemetry().cpu_pct, 41);
        assert!(!fresh.slot().is_active());
        assert_pool_active_exclusivity(&workspace);

        // (e) ?2026h without ?2026l expires on the simulated clock with 0ms wall sleep.
        let clock = crate::clock::MuxClock::manual(1_000);
        workspace.set_clock(clock.clone());
        let started = std::time::Instant::now();
        if let Some(session) = workspace.session_mut("s3") {
            session.feed_bytes(b"\x1b[?2026hSYNCFRAME");
            assert!(session.is_synchronized_update_active());
            assert!(
                !session
                    .line_text(0)
                    .unwrap_or_default()
                    .contains("SYNCFRAME")
            );
            assert!(!session.flush_expired_sync_update());
        }
        clock.advance_ms(150);
        if let Some(session) = workspace.session_mut("s3") {
            assert!(session.flush_expired_sync_update());
            assert!(!session.is_synchronized_update_active());
            assert!(
                session
                    .visible_lines()
                    .iter()
                    .any(|line| line.contains("SYNCFRAME"))
            );
        }
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "?2026h expiry must not wait on wall-clock sleep"
        );
        Ok(())
    }

    #[test]
    fn terminal_workspace_drains_osc_events_and_resolves_links_without_shell()
    -> Result<(), TerminalError> {
        let mut workspace = TerminalWorkspace::new("osc", true);
        let session = workspace.active_session_mut();
        session.feed_bytes(b"\x1b]0;osc-title\x07");
        assert!(session.take_pending_title_signal_dirty());
        assert_eq!(session.title(), Some("osc-title"));
        session.feed_bytes(b"\x1b]7;file://localhost/tmp/owo600\x07");
        assert_eq!(
            session.take_pending_cwd_change(),
            Some(("/tmp/owo600".into(), "localhost".into()))
        );
        session.feed_bytes(b"\x1b]52;c;b3dvNjAw\x07");
        assert_eq!(
            session.take_pending_clipboard_store().as_deref(),
            Some("owo600")
        );
        session.feed_bytes(b"\x1b]133;C;cmdline_url=cargo%20test\x07");
        assert_eq!(session.active_command(), Some("cargo test"));
        session.feed_bytes(b"\x1b]7501;state=working:app=claude:title=QXVkaXRpbmcgYXV0aA==\x07");
        assert_eq!(session.active_program_title(), Some("Auditing auth"));
        session.feed_bytes(b"go \x1b]8;;https://example.com\x07link\x1b]8;;\x07");
        assert_eq!(
            session.link_at(0, 3).as_deref(),
            Some("https://example.com")
        );
        Ok(())
    }

    #[test]
    fn terminal_workspace_stress_cycle_rekey_remove_keeps_pool_active_exclusive()
    -> Result<(), TerminalError> {
        let mut workspace = TerminalWorkspace::new("c0", true);
        for idx in 1..8 {
            workspace.ensure_session(&format!("c{idx}"));
        }
        for round in 0..32 {
            let id = format!("c{}", round % 8);
            let _ = workspace.select_active(&id);
            assert_pool_active_exclusivity(&workspace);
            if round % 5 == 0 {
                let renamed = format!("c{}_r{round}", round % 8);
                let current = workspace.active_session_id().to_owned();
                assert!(workspace.rekey_session(&current, &renamed));
                assert_eq!(workspace.active_session_id(), renamed);
                assert_pool_active_exclusivity(&workspace);
                assert!(workspace.rekey_session(&renamed, &current));
            }
        }
        let _ = workspace.remove_session("c7");
        workspace.retain_sessions(|id| id != "c6");
        assert_pool_active_exclusivity(&workspace);
        Ok(())
    }

    #[test]
    fn terminal_module_dag_has_zero_cycles_and_no_legacy_wrappers() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let files = [
            "terminal_vt.rs",
            "pty_transport.rs",
            "pty_pool.rs",
            "terminal_link.rs",
            "terminal_surface.rs",
            "terminal_workspace.rs",
            "shell.rs",
        ];
        let allowed: &[(&str, &[&str])] = &[
            ("terminal_vt.rs", &[]),
            ("pty_transport.rs", &["terminal_vt"]),
            ("pty_pool.rs", &["pty_transport", "terminal_vt"]),
            ("terminal_link.rs", &["pty_pool", "terminal_vt"]),
            (
                "terminal_surface.rs",
                &["pty_pool", "terminal_link", "terminal_vt"],
            ),
            (
                "terminal_workspace.rs",
                &[
                    "pty_pool",
                    "pty_transport",
                    "terminal_link",
                    "terminal_surface",
                    "terminal_vt",
                ],
            ),
            (
                "shell.rs",
                &[
                    "pty_pool",
                    "pty_transport",
                    "terminal_link",
                    "terminal_surface",
                    "terminal_vt",
                    "terminal_workspace",
                ],
            ),
        ];
        for (file, deps) in allowed {
            let raw = std::fs::read_to_string(root.join(file)).unwrap_or_default();
            // Keep scanning past `#[cfg(test)]` helpers; stop only at the tests module.
            let text = raw.split("\n#[cfg(test)]\nmod ").next().unwrap_or("");
            assert!(
                !text.contains("Vt100Screen") && !text.contains("PtyStreamTerminal"),
                "{file} still names a deleted wrapper"
            );
            assert!(
                !text.contains("session_terminals"),
                "{file} still names session_terminals"
            );
            assert!(
                !text.contains("mem::replace(&mut self.terminal"),
                "{file} still swaps the active terminal"
            );
            for module in [
                "terminal_vt",
                "pty_transport",
                "pty_pool",
                "terminal_link",
                "terminal_surface",
                "terminal_workspace",
                "terminal_pane",
                "shell",
            ] {
                let imported = text.lines().any(|line| {
                    let trimmed = line.trim_start();
                    if !(trimmed.starts_with("use crate::") || trimmed.starts_with("pub use crate::"))
                    {
                        return false;
                    }
                    let needle = format!("crate::{module}");
                    trimmed.match_indices(&needle).any(|(idx, _)| {
                        trimmed[idx + needle.len()..]
                            .chars()
                            .next()
                            .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_')
                    })
                });
                if imported && module != file.trim_end_matches(".rs") {
                    assert!(
                        deps.contains(&module),
                        "{file} imports {module}, which is outside the DAG"
                    );
                }
            }
        }
        assert!(
            !root.join("terminal_pane.rs").exists(),
            "terminal_pane.rs must be deleted"
        );
        let workspace =
            std::fs::read_to_string(root.join("terminal_workspace.rs")).unwrap_or_default();
        let workspace_prod = workspace
            .split("\n#[cfg(test)]\nmod ")
            .next()
            .unwrap_or(workspace.as_str());
        let pub_methods = workspace_prod
            .lines()
            .filter(|line| {
                let trimmed = line.trim_start();
                trimmed.starts_with("pub fn ")
                    || trimmed.starts_with("pub(crate) fn ")
                    || trimmed.starts_with("pub const fn ")
                    || trimmed.starts_with("pub(crate) const fn ")
            })
            .count();
        assert!(
            pub_methods <= 67,
            "terminal_workspace.rs prod pub/pub(crate) methods={pub_methods} exceeds 67"
        );
        let _ = files;
    }

    fn is_ident_continue(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn strip_rust_comments(src: &str, strip_strings: bool) -> String {
        let bytes = src.as_bytes();
        let mut out = String::with_capacity(src.len());
        let mut i = 0usize;
        let mut block_depth = 0usize;
        let mut in_line_comment = false;
        let mut in_string = false;
        while i < bytes.len() {
            if in_line_comment {
                if bytes[i] == b'\n' {
                    in_line_comment = false;
                    out.push('\n');
                }
                i += 1;
                continue;
            }
            if block_depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    block_depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    block_depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                continue;
            }
            if in_string {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    let next_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                    if !strip_strings {
                        out.push_str(&src[i..i + 1 + next_len]);
                    } else if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    }
                    i += 1 + next_len;
                } else if bytes[i] == b'"' {
                    in_string = false;
                    out.push('"');
                    i += 1;
                } else {
                    let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
                    if !strip_strings {
                        out.push_str(&src[i..i + ch_len]);
                    } else if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += ch_len;
                }
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth = 1;
                i += 2;
                continue;
            }
            // Raw string literals: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
            if bytes[i] == b'r' {
                let valid_prefix = if i == 0 || !is_ident_continue(bytes[i - 1]) {
                    true
                } else {
                    matches!(bytes[i - 1], b'b' | b'c')
                        && (i < 2 || !is_ident_continue(bytes[i - 2]))
                };
                if valid_prefix {
                    let mut hashes = 0usize;
                    let mut j = i + 1;
                    while j < bytes.len() && bytes[j] == b'#' {
                        hashes += 1;
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' {
                        if !strip_strings {
                            out.push_str(&src[i..=j]);
                        } else {
                            out.push_str("\"\"");
                        }
                        j += 1;
                        while j < bytes.len() {
                            if bytes[j] == b'"' {
                                let mut closing = 0usize;
                                while closing < hashes
                                    && j + 1 + closing < bytes.len()
                                    && bytes[j + 1 + closing] == b'#'
                                {
                                    closing += 1;
                                }
                                if closing == hashes {
                                    if !strip_strings {
                                        out.push_str(&src[j..=j + hashes]);
                                    }
                                    j += 1 + hashes;
                                    break;
                                }
                            }
                            let ch_len = src[j..].chars().next().map_or(1, char::len_utf8);
                            if !strip_strings {
                                out.push_str(&src[j..j + ch_len]);
                            } else if bytes[j] == b'\n' {
                                out.push('\n');
                            }
                            j += ch_len;
                        }
                        i = j;
                        continue;
                    }
                }
            }
            // Char and byte-char literals (`'"'`, `b'"'`, `'\''`, `'\u{...}'`) vs Rust lifetimes (`'a`).
            if bytes[i] == b'\'' && i + 1 < bytes.len() {
                if bytes[i + 1] == b'\\' {
                    let mut j = i + 2;
                    if j < bytes.len() {
                        j += src[j..].chars().next().map_or(1, char::len_utf8);
                    }
                    while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' {
                        j += src[j..].chars().next().map_or(1, char::len_utf8);
                    }
                    if j < bytes.len() && bytes[j] == b'\'' {
                        if !strip_strings {
                            out.push_str(&src[i..=j]);
                        } else {
                            out.push_str("''");
                        }
                        i = j + 1;
                        continue;
                    }
                } else if bytes[i + 1] != b'\'' && bytes[i + 1] != b'\n' {
                    let ch_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                    if i + 1 + ch_len < bytes.len() && bytes[i + 1 + ch_len] == b'\'' {
                        if !strip_strings {
                            out.push_str(&src[i..=i + 1 + ch_len]);
                        } else {
                            out.push_str("''");
                        }
                        i += 2 + ch_len;
                        continue;
                    }
                }
            }
            if bytes[i] == b'"' {
                in_string = true;
                out.push('"');
                i += 1;
                continue;
            }
            let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&src[i..i + ch_len]);
            i += ch_len;
        }
        out
    }

    #[test]
    fn strip_rust_comments_handles_char_literals_raw_strings_utf8_and_nested_comments() {
        let sample = concat!(
            "fn f<'a>(c: char) -> &'a str {\n",
            "    let q = '\"';\n",
            "    let bq = b'\"';\n",
            "    let sq = '\\'';\n",
            "    let u = '\\u{2318}';\n",
            "    let real_after_char = sync_contextual_pool_activity();\n",
            "    /* outer /* nested \"comment\" */ still comment */\n",
            "    let s = \"CLAUDE · LOW\";\n",
            "    let raw = r#\"text:ctx_agent_terminal\"#;\n",
            "    let braw = br#\"->helper_terminal\"#;\n",
            "    let ident_r = bar\"not_raw\";\n",
            "    s\n",
            "}\n",
        );
        let stripped = strip_rust_comments(sample, true);
        assert!(
            stripped.contains("sync_contextual_pool_activity"),
            "char literal `'\"'` must never desync string state and hide following code:\n{stripped}"
        );
        assert!(
            stripped.contains("fn f<'a>(c: char) -> &'a str"),
            "lifetimes must remain intact:\n{stripped}"
        );
        assert!(!stripped.contains("still comment"));
        assert!(!stripped.contains("CLAUDE"));
        assert!(!stripped.contains("text:ctx_agent_terminal"));
        assert!(!stripped.contains("->helper_terminal"));
        assert!(!stripped.contains("not_raw"));

        let keep_strings = strip_rust_comments(sample, false);
        assert!(
            keep_strings.contains("\"CLAUDE · LOW\""),
            "multi-byte UTF-8 inside preserved strings must not corrupt:\n{keep_strings}"
        );
        assert!(keep_strings.contains("text:ctx_agent_terminal"));
        assert!(keep_strings.contains("->helper_terminal"));
        assert!(!keep_strings.contains("still comment"));
    }

    #[test]
    fn contextual_terminals_route_through_terminal_workspace_with_zero_parallel_duplication()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let load_prod = |file: &str| -> Result<String, Box<dyn std::error::Error>> {
            let raw = std::fs::read_to_string(root.join(file))?;
            Ok(raw
                .split("\n#[cfg(test)]\nmod ")
                .next()
                .ok_or("missing prod section")?
                .to_owned())
        };

        let shell_code = strip_rust_comments(&load_prod("shell.rs")?, true);
        let rp_code = strip_rust_comments(&load_prod("right_panel.rs")?, true);
        let rb_code = strip_rust_comments(&load_prod("runtime_bridge.rs")?, true);
        let mc_raw_prod = load_prod("mux_controller.rs")?;
        let mc_code = strip_rust_comments(&mc_raw_prod, true);
        let mc_no_comments = strip_rust_comments(&mc_raw_prod, false);
        let main_no_comments = strip_rust_comments(&load_prod("main.rs")?, false);
        let ws_code = strip_rust_comments(&load_prod("terminal_workspace.rs")?, true);

        for deleted in [
            "sync_contextual_pool_activity",
            "contextual_pty_by_key",
            "contextual_pill_by_key",
            "contextual_ensure_keys",
            "contextual_ensure_backoff_until",
            "context_agent_pref",
            "context_agent_effort",
            "print_ctx_agents",
            "buddy_ctx_agent",
            "ctx_agent_selecting",
            "ctx_agent_request_ids",
            "send_key_to_contextual_pty",
            "write_contextual_pty_or_mark_offline",
            "send_text_or_paste_to_contextual_pty",
            "scroll_contextual_terminal",
            "handle_contextual_terminal_click",
            "begin_contextual_pointer_select",
            "clear_contextual_pointer_captures",
            "sync_contextual_terminal_surface_rect",
            "sync_visible_contextual_terminal_grid",
            "resize_visible_contextual_local_grid",
            "focused_contextual_pty_target",
            "visible_contextual_terminal_pane_rect",
            "point_in_visible_contextual_terminal",
            "embedded_terminal_content_rect",
            "append_embedded_terminal_surface",
            "paste_pty_or_mark_offline",
        ] {
            assert!(
                !shell_code.contains(deleted),
                "shell.rs must delete parallel contextual symbol `{deleted}`"
            );
        }

        for deleted in [
            "AgentLogKind",
            "AgentLogLine",
            "for_buddy",
            "ctx_agent_point_to_visual",
        ] {
            assert!(
                !rp_code.contains(deleted),
                "right_panel.rs must delete dead contextual composer symbol `{deleted}`"
            );
        }

        assert!(
            !rb_code.contains(".sync_from_slot("),
            "runtime_bridge.rs must sync visible slots through shell/TerminalWorkspace, not .sync_from_slot()"
        );

        for required in [
            ".sync_slots(",
            ".mutate_contextual(",
            ".dispatch_slot_input(",
            ".attach_stream(",
            ".poll(",
        ] {
            assert!(
                shell_code.contains(required),
                "shell.rs must route primary and contextual terminals through TerminalWorkspace::{required}"
            );
        }

        assert!(
            !mc_code.contains("is_pure_pty_key_action"),
            "mux_controller.rs must delete string-based is_pure_pty_key_action classifier"
        );
        for (file, src) in [
            ("mux_controller.rs", mc_no_comments.as_str()),
            ("main.rs", main_no_comments.as_str()),
        ] {
            for needle in [
                "text:ctx_agent_terminal",
                "text:helper_terminal",
                "->ctx_agent_terminal",
                "->helper_terminal",
            ] {
                assert!(
                    !src.contains(needle),
                    "{file} must not match contextual terminal action string {needle}"
                );
            }
        }

        assert!(
            !ws_code.contains("enforce_pool_active_exclusivity"),
            "terminal_workspace.rs must replace single-active enforce_pool_active_exclusivity with multi-visible slot reconciliation"
        );
        assert!(
            !ws_code.contains("pub fn set_pool_active")
                && !ws_code.contains("pub(crate) fn set_pool_active"),
            "TerminalSession::set_pool_active must stay private to TerminalWorkspace"
        );
        Ok(())
    }

    #[test]
    fn multi_visible_slots_keep_primary_and_contextual_pool_active_and_isolate_hidden()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let pool = PtyWorkerPool::new(
            2,
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        )?;

        let mut ws = TerminalWorkspace::new("p1", true);
        ws.apply_config(WorkspaceConfig::PtyPool(Arc::clone(&pool)));
        let primary_rect = Rect::new(304.0, 68.0, 784.0, 820.0);
        let right_rect = Rect::new(1_100.0, 220.0, 316.0, 640.0);
        let buddy_rect = Rect::new(420.0, 160.0, 596.0, 360.0);

        // Mount primary + visible print:h2c contextual slot before attach.
        let _ = ws.sync_slots(
            &[
                SlotViewSpec {
                    slot: TerminalSlotId::Primary,
                    context_key: None,
                    outer_rect: Some(primary_rect),
                    sync_grid: false,
                },
                SlotViewSpec {
                    slot: TerminalSlotId::RightPanelContext,
                    context_key: Some("print:h2c"),
                    outer_rect: Some(right_rect),
                    sync_grid: true,
                },
            ],
            false,
        );

        let _ = ws.mutate_contextual(ContextualOp::Bind {
            context_key: "print:h2c",
            session_id: "ctx-h2c",
            agent_pill: Some("CLAUDE · LOW"),
        });
        let _ = ws.mutate_contextual(ContextualOp::Bind {
            context_key: "print:x1c",
            session_id: "ctx-x1c",
            agent_pill: None,
        });

        let (p1_client, mut p1_peer) = UnixStream::pair()?;
        let (p2_client, _p2_peer) = UnixStream::pair()?;
        let (vis_client, mut vis_peer) = UnixStream::pair()?;
        let (hid_client, mut hid_peer) = UnixStream::pair()?;

        ws.attach_stream(
            p1_client,
            AttachStreamSpec {
                session_id: "p1",
                session_name: "p1",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;
        ws.attach_stream(
            p2_client,
            AttachStreamSpec {
                session_id: "p2",
                session_name: "p2",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;
        ws.attach_stream(
            vis_client,
            AttachStreamSpec {
                session_id: "ctx-h2c",
                session_name: "ctx-h2c",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;
        ws.attach_stream(
            hid_client,
            AttachStreamSpec {
                session_id: "ctx-x1c",
                session_name: "ctx-x1c",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;

        assert_eq!(ws.pool_active_count(), 2);
        assert!(ws.session("p1").is_some_and(|s| s.slot().is_active()));
        assert!(ws.session("ctx-h2c").is_some_and(|s| s.slot().is_active()));
        assert!(!ws.session("p2").is_some_and(|s| s.slot().is_active()));
        assert!(!ws.session("ctx-x1c").is_some_and(|s| s.slot().is_active()));

        // Steady-state sync_slots with force_resize=false must not allocate ResizeRequests
        // when dims already match; force_resize=true must emit them.
        let steady = ws.sync_slots(
            &[SlotViewSpec {
                slot: TerminalSlotId::RightPanelContext,
                context_key: Some("print:h2c"),
                outer_rect: Some(right_rect),
                sync_grid: true,
            }],
            false,
        );
        assert!(steady.resized.is_empty());
        let forced = ws.sync_slots(
            &[SlotViewSpec {
                slot: TerminalSlotId::RightPanelContext,
                context_key: Some("print:h2c"),
                outer_rect: Some(right_rect),
                sync_grid: true,
            }],
            true,
        );
        assert_eq!(forced.resized.len(), 1);
        assert_eq!(forced.resized[0].session_id, "ctx-h2c");

        // Primary tab switch p1 -> p2 must preserve visible contextual slot activity automatically.
        let _ = ws.select_active("p2");
        assert_eq!(ws.pool_active_count(), 2);
        assert!(!ws.session("p1").is_some_and(|s| s.slot().is_active()));
        assert!(ws.session("p2").is_some_and(|s| s.slot().is_active()));
        assert!(ws.session("ctx-h2c").is_some_and(|s| s.slot().is_active()));
        let _ = ws.select_active("p1");

        // Primary session_list retention must retain bound contextual sessions & keep active state.
        ws.retain_sessions(|id| id == "p1");
        assert!(ws.session("p2").is_none());
        assert!(ws.session("ctx-h2c").is_some_and(|s| s.is_attached()));
        assert!(ws.session("ctx-x1c").is_some_and(|s| s.is_attached()));
        assert!(ws.session("ctx-h2c").is_some_and(|s| s.slot().is_active()));
        assert!(!ws.session("ctx-x1c").is_some_and(|s| s.slot().is_active()));

        // Primary resize must never clobber contextual slot dims.
        let ctx_dims_before = ws
            .session("ctx-h2c")
            .map(|s| (s.cols(), s.rows()))
            .ok_or("missing ctx-h2c")?;
        assert_ne!(ctx_dims_before, CONTEXTUAL_DEFAULT_DIMS);
        let _ = ws.resize_primary(132, 42, true)?;
        assert_eq!(
            ws.session("ctx-h2c").map(|s| (s.cols(), s.rows())),
            Some(ctx_dims_before)
        );
        assert_eq!(ws.active_session().cols(), 132);
        assert_eq!(ws.active_session().rows(), 42);

        // Live output on BOTH primary and visible contextual wakes pool and routes into active_bytes;
        // hidden contextual output routes ONLY into bg_bytes with ZERO host wakes, and
        // background-only poll skips all visible slots.
        let ctx_msg = b"VISIBLE_CTX_WAKE\r\n";
        let pri_msg = b"VISIBLE_PRIMARY_WAKE\r\n";
        let wakes_before = wakes.load(Ordering::SeqCst);
        vis_peer.write_all(ctx_msg)?;
        p1_peer.write_all(pri_msg)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut active_total = 0usize;
        while Instant::now() < deadline {
            let bg_only = ws.poll(true, None)?;
            assert_eq!(bg_only.bg_bytes, 0, "background-only poll must skip visible slots");
            let drained = ws.poll(false, Some(TerminalSlotId::Primary))?;
            active_total += drained.active_bytes;
            if active_total >= ctx_msg.len() + pri_msg.len()
                && ws
                    .session("ctx-h2c")
                    .is_some_and(|s| s.visible_lines().iter().any(|l| l.contains("VISIBLE_CTX_WAKE")))
                && ws
                    .session("p1")
                    .is_some_and(|s| s.visible_lines().iter().any(|l| l.contains("VISIBLE_PRIMARY_WAKE")))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(wakes.load(Ordering::SeqCst) > wakes_before);
        assert_eq!(active_total, ctx_msg.len() + pri_msg.len());

        let wakes_before_hidden = wakes.load(Ordering::SeqCst);
        hid_peer.write_all(b"HIDDEN_CTX_BG\r\n")?;
        let deadline_hid = Instant::now() + Duration::from_secs(2);
        let mut hid_active = 0usize;
        let mut hid_bg = 0usize;
        while Instant::now() < deadline_hid {
            let drained = ws.poll(false, Some(TerminalSlotId::Primary))?;
            hid_active += drained.active_bytes;
            hid_bg += drained.bg_bytes;
            if hid_bg > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(hid_active, 0);
        assert!(hid_bg > 0);
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            wakes_before_hidden,
            "hidden contextual output must emit zero host wakes"
        );

        // OSC 52 clipboard isolation: only the explicitly focused slot may emit clipboard_copy;
        // unfocused slots are drained and discarded.
        p1_peer.write_all(b"\x1b]52;c;cHJpbWFyeQ==\x07")?;
        vis_peer.write_all(b"\x1b]52;c;Y29udGV4dHVhbA==\x07")?;
        let deadline_osc = Instant::now() + Duration::from_secs(2);
        let mut got_clip = None;
        while Instant::now() < deadline_osc {
            let drained = ws.poll(false, Some(TerminalSlotId::RightPanelContext))?;
            if drained.clipboard_copy.is_some() {
                got_clip = drained.clipboard_copy;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            got_clip.as_deref(),
            Some("contextual"),
            "when RightPanelContext is focused, only its OSC 52 store may surface"
        );
        vis_peer.write_all(b"\x1b]52;c;c3RhbGU=\x07")?;
        let deadline_osc2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline_osc2 {
            let drained = ws.poll(false, None)?;
            assert_eq!(
                drained.clipboard_copy, None,
                "unfocused poll (focused=None) must never emit OSC 52 clipboard_copy"
            );
            if drained.active_bytes > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Buddy modal slot mounts and unmounts cleanly with automatic pool deactivation.
        let _ = ws.mutate_contextual(ContextualOp::Bind {
            context_key: "buddy:workspace",
            session_id: "ctx-buddy",
            agent_pill: Some("CODEX · LOW"),
        });
        let (buddy_client, _buddy_peer) = UnixStream::pair()?;
        let _ = ws.sync_slots(
            &[SlotViewSpec {
                slot: TerminalSlotId::BuddyModalContext,
                context_key: Some("buddy:workspace"),
                outer_rect: Some(buddy_rect),
                sync_grid: true,
            }],
            false,
        );
        ws.attach_stream(
            buddy_client,
            AttachStreamSpec {
                session_id: "ctx-buddy",
                session_name: "ctx-buddy",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;
        assert!(ws.session("ctx-buddy").is_some_and(|s| s.slot().is_active()));
        // Closing Buddy modal deactivates ctx-buddy immediately.
        let _ = ws.sync_slots(
            &[SlotViewSpec {
                slot: TerminalSlotId::BuddyModalContext,
                context_key: None,
                outer_rect: None,
                sync_grid: false,
            }],
            false,
        );
        assert!(!ws.session("ctx-buddy").is_some_and(|s| s.slot().is_active()));

        // Rekeying a contextual session updates contextual_pty_by_key and keeps live pool output flowing.
        assert!(ws.rekey_session("ctx-h2c", "ctx-h2c-v2"));
        assert_eq!(ws.contextual_binding("print:h2c").0, Some("ctx-h2c-v2"));
        assert_eq!(
            ws.slot(TerminalSlotId::RightPanelContext).session_id,
            Some("ctx-h2c-v2")
        );
        assert!(ws.session("ctx-h2c-v2").is_some_and(|s| s.slot().is_active()));
        vis_peer.write_all(b"POST_REKEY_CTX_LIVE\r\n")?;
        let deadline_rekey = Instant::now() + Duration::from_secs(2);
        let mut rekey_active = 0usize;
        while Instant::now() < deadline_rekey {
            let drained = ws.poll(false, Some(TerminalSlotId::RightPanelContext))?;
            rekey_active += drained.active_bytes;
            if rekey_active > 0
                && ws.session("ctx-h2c-v2").is_some_and(|s| {
                    s.visible_lines()
                        .iter()
                        .any(|l| l.contains("POST_REKEY_CTX_LIVE"))
                })
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(rekey_active > 0);

        // Retaining zero primary sessions prunes dead active primary while keeping bound contextual active.
        ws.retain_sessions(|_| false);
        assert!(ws.session("p1").is_none());
        assert!(ws.session("ctx-h2c-v2").is_some_and(|s| s.slot().is_active()));
        assert_eq!(ws.pool_active_count(), 1);
        Ok(())
    }

    #[test]
    fn uniform_slot_dispatch_covers_input_paste_search_selection_ime_hover_and_ensure_gating()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Read;
        use std::time::Duration;

        let mut ws = TerminalWorkspace::new("p1", true);
        let primary_rect = Rect::new(304.0, 68.0, 784.0, 820.0);
        let right_rect = Rect::new(1_100.0, 220.0, 316.0, 640.0);
        let buddy_rect = Rect::new(340.0, 120.0, 520.0, 360.0);

        // Ensure gating: idempotent, respects backoff and "off" preference.
        let first = ws.mutate_contextual(ContextualOp::TryBeginEnsure {
            context_key: "print:h2c",
            now_ms: 1_000,
            pane_rect: Some(right_rect),
        });
        assert!(matches!(first, ContextualOpResult::EnsureAllowed { cols, rows, .. } if (cols, rows) != CONTEXTUAL_DEFAULT_DIMS));
        assert_eq!(
            ws.mutate_contextual(ContextualOp::TryBeginEnsure {
                context_key: "print:h2c",
                now_ms: 1_050,
                pane_rect: Some(right_rect),
            }),
            ContextualOpResult::EnsureSkipped
        );
        let _ = ws.mutate_contextual(ContextualOp::FailEnsure {
            context_key: "print:h2c",
            retry_after_ms: 6_000,
        });
        assert_eq!(
            ws.mutate_contextual(ContextualOp::TryBeginEnsure {
                context_key: "print:h2c",
                now_ms: 5_999,
                pane_rect: Some(right_rect),
            }),
            ContextualOpResult::EnsureSkipped
        );
        assert!(matches!(
            ws.mutate_contextual(ContextualOp::TryBeginEnsure {
                context_key: "print:h2c",
                now_ms: 6_000,
                pane_rect: Some(right_rect),
            }),
            ContextualOpResult::EnsureAllowed { .. }
        ));

        ws.apply_config(WorkspaceConfig::ContextAgent {
            agent: "off",
            effort: "low",
        });
        assert_eq!(
            ws.mutate_contextual(ContextualOp::TryBeginEnsure {
                context_key: "buddy:workspace",
                now_ms: 6_000,
                pane_rect: None,
            }),
            ContextualOpResult::EnsureSkipped
        );
        ws.apply_config(WorkspaceConfig::ContextAgent {
            agent: "auto",
            effort: "low",
        });

        let _ = ws.mutate_contextual(ContextualOp::Bind {
            context_key: "print:h2c",
            session_id: "ctx-h2c",
            agent_pill: Some("CLAUDE · LOW"),
        });
        let _ = ws.mutate_contextual(ContextualOp::Bind {
            context_key: "buddy:workspace",
            session_id: "ctx-buddy",
            agent_pill: Some("CODEX · LOW"),
        });
        let _ = ws.sync_slots(
            &[
                SlotViewSpec {
                    slot: TerminalSlotId::Primary,
                    context_key: None,
                    outer_rect: Some(primary_rect),
                    sync_grid: false,
                },
                SlotViewSpec {
                    slot: TerminalSlotId::RightPanelContext,
                    context_key: Some("print:h2c"),
                    outer_rect: Some(right_rect),
                    sync_grid: true,
                },
                SlotViewSpec {
                    slot: TerminalSlotId::BuddyModalContext,
                    context_key: Some("buddy:workspace"),
                    outer_rect: Some(buddy_rect),
                    sync_grid: true,
                },
            ],
            false,
        );

        let (p_client, mut p_peer) = UnixStream::pair()?;
        let (c_client, mut c_peer) = UnixStream::pair()?;
        let (b_client, _b_peer) = UnixStream::pair()?;
        p_peer.set_read_timeout(Some(Duration::from_millis(250)))?;
        c_peer.set_read_timeout(Some(Duration::from_millis(250)))?;
        ws.attach_stream(
            p_client,
            AttachStreamSpec {
                session_id: "p1",
                session_name: "p1",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;
        ws.attach_stream(
            c_client,
            AttachStreamSpec {
                session_id: "ctx-h2c",
                session_name: "ctx-h2c",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;
        ws.attach_stream(
            b_client,
            AttachStreamSpec {
                session_id: "ctx-buddy",
                session_name: "ctx-buddy",
                decoder: ReplayFrameDecoder::Live,
                initial_bytes: &[],
                initial_is_raw_replay: false,
            },
        )?;

        // Seed both slots with bracketed paste + focus reporting + scrollable output + links.
        // Keep lines <= 32 chars so neither wide Primary nor narrow RightPanelContext wraps them.
        let mut seed = String::new();
        for i in 0..50 {
            seed.push_str(&format!("id-{i:02} needle https://owo.sh/{i}\r\n"));
        }
        seed.push_str("\x1b[?2004h\x1b[?1004h");
        p_peer.write_all(seed.as_bytes())?;
        c_peer.write_all(seed.as_bytes())?;
        let _ = ws.poll(false, Some(TerminalSlotId::Primary))?;

        // Hit-testing honors z-order: BuddyModalContext wins over overlapping Primary.
        assert_eq!(
            ws.slot_at_point((buddy_rect.x + 20.0, buddy_rect.y + 20.0), false)
                .map(|s| s.slot),
            Some(TerminalSlotId::BuddyModalContext)
        );
        assert_eq!(
            ws.slot_at_point((right_rect.x + 20.0, right_rect.y + 20.0), false)
                .map(|s| s.slot),
            Some(TerminalSlotId::RightPanelContext)
        );
        assert_eq!(
            ws.slot_at_point((primary_rect.x + 10.0, primary_rect.y + 600.0), false)
                .map(|s| s.slot),
            Some(TerminalSlotId::Primary)
        );

        // Shared key, text, paste, ?1004 focus, search, selection, pointer drag/click, scroll,
        // PageScroll, and hover routing across BOTH Primary and RightPanelContext.
        for (slot, peer) in [
            (TerminalSlotId::Primary, &mut p_peer),
            (TerminalSlotId::RightPanelContext, &mut c_peer),
        ] {
            let out_text = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::Text {
                    text: "ok",
                    is_paste: false,
                    shift_held: false,
                    key_event_kind: TerminalKeyEventKind::Press,
                },
            );
            assert!(matches!(out_text, TerminalSlotInputOutcome::PtyWritten { bytes: 2 }));
            let out_key = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::Key {
                    key: TerminalKey::Char {
                        base: 'c',
                        shifted: None,
                        text: None,
                    },
                    mods: TerminalModifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                    kind: TerminalKeyEventKind::Press,
                },
            );
            assert!(matches!(out_key, TerminalSlotInputOutcome::PtyWritten { bytes: 1 }));
            let out_paste = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::Text {
                    text: "hi\x1b[201~there",
                    is_paste: true,
                    shift_held: false,
                    key_event_kind: TerminalKeyEventKind::Press,
                },
            );
            assert!(matches!(out_paste, TerminalSlotInputOutcome::PtyWritten { .. }));
            let out_focus = ws.dispatch_slot_input(slot, TerminalSlotInput::WindowFocus(true));
            assert!(matches!(out_focus, TerminalSlotInputOutcome::PtyWritten { .. }));
            let mut buf = [0u8; 64];
            let n = peer.read(&mut buf)?;
            assert_eq!(&buf[..n], b"ok\x03\x1b[200~hithere\x1b[201~\x1b[I");

            // Shared search & selection.
            let _ = ws.dispatch_slot_input(slot, TerminalSlotInput::Search(TerminalSearchOp::Open));
            let _ = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::Search(TerminalSearchOp::Append("needlex")),
            );
            let _ = ws.dispatch_slot_input(slot, TerminalSlotInput::Search(TerminalSearchOp::PopChar));
            let snap = ws.slot(slot);
            let term = snap.session.ok_or("missing slot session")?;
            assert!(term.surface().search_state().open);
            assert_eq!(term.surface().search_state().query, "needle");
            assert!(term.surface().search_state().match_summary().1 > 0);
            let _ = ws.dispatch_slot_input(slot, TerminalSlotInput::Search(TerminalSearchOp::Close));
            let _ = ws.dispatch_slot_input(slot, TerminalSlotInput::SelectAll);
            assert_eq!(
                ws.dispatch_slot_input(slot, TerminalSlotInput::ClearSelection),
                TerminalSlotInputOutcome::SelectionCleared
            );

            // PointerDown/Drag/Click + Scroll + PageScroll.
            let content = ws.slot(slot).content_rect.ok_or("missing content_rect")?;
            let pt_a = (content.x + 8.0, content.y + 8.0);
            let pt_b = (content.x + 72.0, content.y + 8.0);
            let _ = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::PointerDown {
                    pt: pt_a,
                    mods: TerminalModifiers::default(),
                    shift_held: false,
                },
            );
            let _ = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::PointerDrag {
                    pt: pt_b,
                    mods: TerminalModifiers::default(),
                },
            );
            ws.apply_config(WorkspaceConfig::ResetTransient(
                WorkspaceTransientReset::PointerUp,
            ));
            assert!(
                ws.slot(slot)
                    .session
                    .and_then(|t| t.surface().selected_text())
                    .is_some()
            );
            assert_eq!(
                ws.dispatch_slot_input(
                    slot,
                    TerminalSlotInput::PointerClick {
                        pt: pt_a,
                        count: 2,
                        mods: TerminalModifiers::default(),
                        shift_held: false,
                    },
                ),
                TerminalSlotInputOutcome::Clicked {
                    multi_count: Some(2),
                    shift_extended: false,
                }
            );
            assert_eq!(
                ws.dispatch_slot_input(
                    slot,
                    TerminalSlotInput::PointerClick {
                        pt: pt_b,
                        count: 1,
                        mods: TerminalModifiers::default(),
                        shift_held: true,
                    },
                ),
                TerminalSlotInputOutcome::Clicked {
                    multi_count: None,
                    shift_extended: true,
                }
            );
            let _ = ws.dispatch_slot_input(slot, TerminalSlotInput::ClearSelection);

            let scroll_out = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::Scroll {
                    pt: pt_a,
                    dx: 0.0,
                    dy: 4.0,
                    mods: TerminalModifiers::default(),
                },
            );
            assert!(matches!(
                scroll_out,
                TerminalSlotInputOutcome::Scrolled {
                    offset: Some(o),
                    pty_bytes: false,
                } if o > 0
            ));
            let page_down = ws.dispatch_slot_input(
                slot,
                TerminalSlotInput::PageScroll {
                    is_up: false,
                    mods: TerminalModifiers::default(),
                    kind: TerminalKeyEventKind::Press,
                    lines: -100,
                },
            );
            assert_eq!(page_down, TerminalSlotInputOutcome::LocalChanged);
            assert_eq!(
                ws.slot(slot)
                    .session
                    .map(|t| t.with_vt(GhosttyVt::scroll_offset)),
                Some(0)
            );
        }

        // PointerHover detects links on a slot and clears stale hover on other slots.
        let p_content = ws
            .slot(TerminalSlotId::Primary)
            .content_rect
            .ok_or("missing primary content_rect")?;
        let r_content = ws
            .slot(TerminalSlotId::RightPanelContext)
            .content_rect
            .ok_or("missing right content_rect")?;
        let metrics = ws.active_session().surface().cell_metrics();
        let link_col = "id-00 needle ".len() as f64 + 2.0;
        let p_link_pt = (
            p_content.x + link_col * metrics.cell_width,
            p_content.y + metrics.line_height * 0.5,
        );
        let r_link_pt = (
            r_content.x + link_col * metrics.cell_width,
            r_content.y + metrics.line_height * 0.5,
        );
        let _ = ws.dispatch_slot_input(
            TerminalSlotId::Primary,
            TerminalSlotInput::PointerHover { pt: p_link_pt },
        );
        assert!(
            ws.active_session()
                .surface()
                .hovered_link()
                .is_some_and(|l| l.target.starts_with("https://owo.sh/"))
        );
        let _ = ws.dispatch_slot_input(
            TerminalSlotId::RightPanelContext,
            TerminalSlotInput::PointerHover { pt: r_link_pt },
        );
        assert!(
            ws.active_session().surface().hovered_link().is_none(),
            "hovering contextual slot must clear stale hover on primary slot"
        );
        assert!(
            ws.slot(TerminalSlotId::RightPanelContext)
                .session
                .and_then(|s| s.surface().hovered_link())
                .is_some_and(|l| l.target.starts_with("https://owo.sh/"))
        );

        // IME preedit scoping: clearing RightPanelContext must NOT wipe Primary IME preedit,
        // and ClearImePreedit clears globally.
        let _ = ws.dispatch_slot_input(
            TerminalSlotId::Primary,
            TerminalSlotInput::SetImePreedit(Some("東京".into())),
        );
        assert_eq!(ws.active_session().surface().ime_preedit(), Some("東京"));
        let _ = ws.dispatch_slot_input(
            TerminalSlotId::RightPanelContext,
            TerminalSlotInput::SetImePreedit(None),
        );
        assert_eq!(
            ws.active_session().surface().ime_preedit(),
            Some("東京"),
            "scoped SetImePreedit(None) on RightPanelContext must not wipe Primary IME preedit"
        );
        let _ = ws.dispatch_slot_input(
            TerminalSlotId::RightPanelContext,
            TerminalSlotInput::SetImePreedit(Some("かな".into())),
        );
        assert_eq!(
            ws.slot(TerminalSlotId::RightPanelContext)
                .session
                .and_then(|s| s.surface().ime_preedit()),
            Some("かな")
        );
        assert_eq!(ws.active_session().surface().ime_preedit(), None);
        let ctx_cur = ws
            .slot(TerminalSlotId::RightPanelContext)
            .cursor_viewport_rect()
            .ok_or("missing ctx cursor_viewport_rect")?;
        assert!(ctx_cur.x >= right_rect.x && ctx_cur.x <= right_rect.x + right_rect.width);
        ws.apply_config(WorkspaceConfig::ResetTransient(
            WorkspaceTransientReset::ClearImePreedit,
        ));
        assert_eq!(
            ws.slot(TerminalSlotId::RightPanelContext)
                .session
                .and_then(|s| s.surface().ime_preedit()),
            None
        );

        // Promotion safety: ClearKey must NOT detach or remove a session already active in Primary.
        let _ = ws.select_active("ctx-h2c");
        assert_eq!(
            ws.mutate_contextual(ContextualOp::ClearKey("print:h2c")),
            ContextualOpResult::ClearedSession(Some("ctx-h2c".to_owned()))
        );
        assert!(
            ws.session("ctx-h2c").is_some_and(TerminalSession::is_attached),
            "ClearKey must keep promoted active Primary session attached"
        );
        assert_eq!(ws.slot(TerminalSlotId::RightPanelContext).session_id, None);

        // Direct remove_session must scrub dangling contextual_pty_by_key entry.
        assert!(ws.remove_session("ctx-buddy").is_some());
        assert_eq!(ws.contextual_binding("buddy:workspace").0, None);
        assert_eq!(ws.slot(TerminalSlotId::BuddyModalContext).session_id, None);
        Ok(())
    }
}
