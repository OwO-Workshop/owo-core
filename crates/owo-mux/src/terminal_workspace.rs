//! Terminal session workspace: one [`TerminalSession`] per PTY, owned by [`TerminalWorkspace`].
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§3, 9).
//!
//! Connects directly to a local `AF_UNIX` `socketpair` FD handed off by `owod` `stream.open`
//! (`0%` hub CPU on the data path, strictly zero IP networking for Zone B1 compliance).

use std::collections::VecDeque;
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
pub use crate::terminal_input::{TerminalModifiers, TerminalMouseAction, TerminalMouseButton};
use crate::terminal_link::{link_at_slot, same_link_target_slot};
use crate::terminal_surface::{
    OwOMetalSurface, TERM_PAD_X, TERM_PAD_Y, main_frame_rect, sanitize_pane, telemetry_frame_rect,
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
    pub fn attach_stream_pooled_with_initial(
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
    pub fn sync_from_slot(&mut self) {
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
    pub fn take_pending_cwd_change(&mut self) -> Option<(String, String)> {
        self.pending_cwd_change.take()
    }
    /// Returns `true` (and clears the flag) when an OSC 0/2 title, OSC 7501 status, or OSC 133
    /// command event updated this screen since the previous sync (zero-alloc steady state).
    pub fn take_pending_title_signal_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.title_signal_dirty, false)
    }
    /// Latest active command string reported via `OSC 133;B/C`, cleared on `OSC 133;A/D` or reset.
    #[must_use]
    pub fn active_command(&self) -> Option<&str> {
        self.active_command.as_deref()
    }
    /// Active `OSC 7501` / `OSC 21337` program status title when non-Clear and non-empty.
    #[must_use]
    pub fn active_program_title(&self) -> Option<&str> {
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
    /// Updates whether this terminal's [`SessionSlot`] is currently the visible active tab.
    pub fn set_pool_active(&mut self, active: bool) {
        self.slot().set_active(active);
    }
    /// Returns `true` when this terminal's PTY stream is owned by a [`PtyWorkerPool`] shard.
    #[must_use]
    pub const fn is_pooled(&self) -> bool {
        self.pool_handle.is_some()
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
    pub fn sync_pooled_output(&mut self) -> Result<(usize, usize, bool), TerminalError> {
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

fn grid_dims_for_content_rect(content: Rect, metrics: TerminalCellMetrics) -> (u16, u16) {
    let grid_x = content.x + TERM_PAD_X;
    let grid_y = content.y + TERM_PAD_Y;
    let grid_w = (content.width - TERM_PAD_X * 2.0).max(0.0);
    let grid_right = grid_x + grid_w;
    let grid_bottom = content.y + content.height - TERM_PAD_Y;
    let grid_h = (grid_bottom - grid_y).max(0.0);

    let cell_w = metrics.cell_width.max(1.0);
    let line_h = metrics.line_height.max(1.0);

    let mut cols = ((grid_w / cell_w).floor().max(0.0) as u32).min(MAX_TERMINAL_COLS);
    while cols > 1 && grid_x + f64::from(cols - 1) * cell_w + cell_w > grid_right {
        cols -= 1;
    }

    let mut rows = ((grid_h / line_h).floor().max(0.0) as u32).min(MAX_TERMINAL_ROWS);
    while rows > 1 && grid_y + f64::from(rows - 1) * line_h + line_h > grid_bottom {
        rows -= 1;
    }

    (cols.max(1) as u16, rows.max(1) as u16)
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
    grid_dims_for_content_rect(vp.grid_content_rect, metrics)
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

/// Owns every live and parked terminal session for one mux shell.
pub struct TerminalWorkspace {
    sessions: std::collections::HashMap<String, TerminalSession>,
    active_session_id: String,
    missing_active_fallback: TerminalSession,
    cell_metrics: crate::raster::TerminalCellMetrics,
    theme_palette: Option<crate::palette::ResolvedTheme>,
    host_telemetry: TelemetryStripData,
    dims: (u16, u16),
    live_workspace: bool,
    clock: crate::clock::MuxClock,
    pty_pool: Option<std::sync::Arc<crate::pty_pool::PtyWorkerPool>>,
}

impl TerminalWorkspace {
    /// Creates a workspace with one blank or demo session as the active tab.
    #[must_use]
    pub fn new(active_session_id: impl Into<String>, live_workspace: bool) -> Self {
        let active_session_id = active_session_id.into();
        let mut session = if live_workspace {
            TerminalSession::default_empty_80x24(active_session_id.clone())
        } else {
            TerminalSession::default_80x24(active_session_id.clone())
        };
        let mut sessions = std::collections::HashMap::new();
        session.set_pool_active(true);
        sessions.insert(active_session_id.clone(), session);
        Self {
            sessions,
            active_session_id,
            missing_active_fallback: TerminalSession::default_empty_80x24(""),
            cell_metrics: crate::raster::TerminalCellMetrics::default(),
            theme_palette: None,
            host_telemetry: TelemetryStripData::default(),
            dims: (80, 24),
            live_workspace,
            clock: crate::clock::MuxClock::uptime(),
            pty_pool: None,
        }
    }

    #[must_use]
    pub fn active_session_id(&self) -> &str {
        &self.active_session_id
    }

    fn restore_active_session(&mut self) {
        if self.sessions.contains_key(&self.active_session_id) {
            return;
        }
        let id = self.active_session_id.clone();
        let mut fresh = self.fresh_session(&id);
        self.apply_shared_defaults(&mut fresh);
        self.sessions.insert(id, fresh);
    }

    #[must_use]
    pub fn active_session(&self) -> &TerminalSession {
        match self.sessions.get(&self.active_session_id) {
            Some(session) => session,
            None => &self.missing_active_fallback,
        }
    }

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

    #[must_use]
    pub fn session(&self, session_id: &str) -> Option<&TerminalSession> {
        self.sessions.get(session_id)
    }

    pub fn session_mut(&mut self, session_id: &str) -> Option<&mut TerminalSession> {
        self.sessions.get_mut(session_id)
    }

    pub fn insert_session(&mut self, session: TerminalSession) {
        self.insert_session_owned(session);
    }

    fn apply_shared_defaults(&mut self, session: &mut TerminalSession) {
        session.set_cell_metrics(self.cell_metrics);
        if let Some(theme) = self.theme_palette.as_ref() {
            session.set_theme_colors(theme);
        }
        session.set_telemetry(self.host_telemetry);
        session.with_vt_mut(|vt| vt.set_clock(self.clock.clone()));
    }

    fn insert_session_owned(&mut self, mut session: TerminalSession) {
        self.apply_shared_defaults(&mut session);
        let id = session.session_id().to_owned();
        session.set_pool_active(id == self.active_session_id);
        if let Some(prev) = self.sessions.insert(id, session) {
            let mut prev = prev;
            prev.detach_stream();
        }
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

    /// Selects `session_id` as the sole pool-active session, creating it when missing.
    pub fn select_active(&mut self, session_id: &str) -> &mut TerminalSession {
        if let Some(prev) = self.sessions.get_mut(&self.active_session_id) {
            prev.set_pool_active(false);
        }
        if !self.sessions.contains_key(session_id) {
            let mut fresh = self.fresh_session(session_id);
            self.apply_shared_defaults(&mut fresh);
            self.sessions.insert(session_id.to_owned(), fresh);
        }
        self.active_session_id = session_id.to_owned();
        if let Some(active) = self.sessions.get_mut(session_id) {
            active.set_pool_active(true);
            let _ = active.sync_pooled_output();
        }
        self.enforce_pool_active_exclusivity();
        self.active_session_mut()
    }

    pub fn ensure_session(&mut self, session_id: &str) -> &mut TerminalSession {
        if !self.sessions.contains_key(session_id) {
            let mut fresh = self.fresh_session(session_id);
            self.apply_shared_defaults(&mut fresh);
            fresh.set_pool_active(session_id == self.active_session_id);
            self.sessions.insert(session_id.to_owned(), fresh);
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            return session;
        }
        &mut self.missing_active_fallback
    }

    fn enforce_pool_active_exclusivity(&mut self) {
        let active = self.active_session_id.clone();
        for (id, session) in self.sessions.iter_mut() {
            session.set_pool_active(id == &active);
        }
    }

    pub fn set_theme_colors(&mut self, theme: &crate::palette::ResolvedTheme) {
        self.theme_palette = Some(theme.clone());
        for session in self.sessions.values_mut() {
            session.set_theme_colors(theme);
        }
    }

    pub fn set_cell_metrics(&mut self, metrics: crate::raster::TerminalCellMetrics) {
        self.cell_metrics = metrics;
        for session in self.sessions.values_mut() {
            session.set_cell_metrics(metrics);
        }
    }

    pub fn set_host_telemetry(&mut self, telemetry: TelemetryStripData) {
        self.host_telemetry = telemetry;
        for session in self.sessions.values_mut() {
            let mut next = *session.telemetry();
            next.cpu_pct = telemetry.cpu_pct;
            next.ram_pct = telemetry.ram_pct;
            next.ssd_pct = telemetry.ssd_pct;
            session.set_telemetry(next);
        }
    }

    /// Resizes only sessions accepted by `pred` (so center viewport resizes never clobber
    /// embedded contextual terminals with center grid dimensions).
    pub fn resize_sessions_where(
        &mut self,
        cols: u16,
        rows: u16,
        mut pred: impl FnMut(&str) -> bool,
    ) {
        self.dims = (cols, rows);
        for (id, session) in &mut self.sessions {
            if pred(id) {
                let _ = session.resize(cols, rows);
            }
        }
    }

    #[cfg(test)]
    fn set_clock(&mut self, clock: crate::clock::MuxClock) {
        self.clock = clock.clone();
        for session in self.sessions.values_mut() {
            session.with_vt_mut(|vt| vt.set_clock(clock.clone()));
        }
    }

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
        true
    }

    pub fn remove_session(&mut self, session_id: &str) -> Option<TerminalSession> {
        let mut session = self.sessions.remove(session_id)?;
        session.detach_stream();
        if self.active_session_id == session_id {
            self.active_session_id.clear();
        }
        Some(session)
    }

    pub fn retain_sessions(&mut self, keep: impl Fn(&str) -> bool) {
        let drop_ids: Vec<String> = self
            .sessions
            .keys()
            .filter(|id| !keep(id))
            .cloned()
            .collect();
        for id in drop_ids {
            let _ = self.remove_session(&id);
        }
        self.enforce_pool_active_exclusivity();
    }

    pub fn detach_all(&mut self) {
        for session in self.sessions.values_mut() {
            session.detach_stream();
        }
    }

    #[must_use]
    pub fn attached_pty_fds(&self) -> Vec<(String, i32)> {
        self.sessions
            .iter()
            .filter_map(|(id, session)| session.attached_fd().map(|fd| (id.clone(), fd)))
            .collect()
    }

    pub fn set_pty_pool(&mut self, pool: std::sync::Arc<crate::pty_pool::PtyWorkerPool>) {
        self.pty_pool = Some(pool);
    }

    #[must_use]
    pub fn pty_pool(&self) -> Option<&std::sync::Arc<crate::pty_pool::PtyWorkerPool>> {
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

    pub fn sessions_mut(&mut self) -> impl Iterator<Item = (&String, &mut TerminalSession)> {
        self.sessions.iter_mut()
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
        workspace.set_theme_colors(&theme);
        workspace.set_cell_metrics(metrics);
        workspace.set_host_telemetry(host);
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
        let pub_methods = workspace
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
            pub_methods <= 68,
            "terminal_workspace.rs pub/pub(crate) methods={pub_methods} exceeds 68"
        );
        let _ = files;
    }
}
