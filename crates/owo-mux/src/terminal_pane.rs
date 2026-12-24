//! VT100 terminal screen buffer & `stream.open` `socketpair` PTY I/O pane
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§3, 9).
//!
//! Connects directly to a local `AF_UNIX` `socketpair` FD handed off by `owod` `stream.open`
//! (`0%` hub CPU on the data path, strictly zero IP networking for Zone B1 compliance).

use std::collections::VecDeque;
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use owo_ctl::agent_profile::AgentActivitySignal;
use owo_ctl::LayoutRect;

use crate::left_rail::SessionLinkState;
use crate::palette::ResolvedTheme;
use crate::pty_pool::{PtyPoolHandle, PtyWorkerPool, SessionSlot};
use crate::pty_transport::{PtyTransport, PTY_MAX_POLL_READ_BYTES};
use crate::raster::TerminalCellMetrics;
use crate::render_target::{
    push_pixel_scrollbar, ColorRgba, PixelScrollbarParams, Rect, RenderScene, SceneQuad,
    SceneText, TextAlign, Z_PANEL, PIXEL_SCROLLBAR_WIDTH,
};
pub use crate::terminal_input::{TerminalModifiers, TerminalMouseAction, TerminalMouseButton};
use crate::terminal_surface::{OwOMetalSurface, TERM_PAD_X, TERM_PAD_Y};
pub use crate::terminal_vt::{
    parse_osc7_cwd, validate_hyperlink_uri, ProgramStatus, ProgramStatusKind, ProgramStatusState,
    ProgressReport, ProgressState, Rgb, SemanticPromptEvent, SemanticPromptKind, SessionResume,
    TerminalColor, TerminalError, MAX_VIEWER_SCROLLBACK_BYTES,
};
use crate::terminal_vt::{
    vt_palette_from_theme, CellView, CursorShape, CursorState, FeedMode, GhosttyVt, TermModes,
    UnderlineStyle, VtDamage, VtEvent,
};
use crate::DisplayMode;

/// Exact height of the standalone `.v16-telemetry.v16-frame` strip in logical points.
pub const TELEMETRY_STRIP_HEIGHT: f64 = 30.0;

/// Exact backdrop-visible vertical gap between `.v16-main.v16-frame` and `.v16-telemetry.v16-frame`.
pub const TELEMETRY_STRIP_GAP: f64 = 8.0;

/// Cap on queued automated terminal query replies (`PtyWrite` / color / size) to prevent
/// unbounded memory growth if a noisy/detached PTY spams DSR/OSC queries.
const MAX_PENDING_PTY_WRITES: usize = 64 * 1024;

/// Maximum Unicode scalar characters retained for OSC 0/2/133/7501 dynamic activity titles.
const MAX_TERMINAL_TITLE_CHARS: usize = 96;

/// Maximum input bytes scanned when sanitizing untrusted OSC title/command payloads.
const MAX_OSC_TITLE_SCAN_BYTES: usize = 2_048;

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn clamp_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn is_sensitive_command_key(raw_key: &str) -> bool {
    let key = raw_key.trim_start_matches('-').to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    const SENSITIVE_SUBSTRS: &[&str] = &[
        "secret",
        "token",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "private-key",
        "credential",
        "auth_key",
        "access_key",
    ];
    SENSITIVE_SUBSTRS.iter().any(|needle| key.contains(needle))
}

fn redact_command_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_was_basic = false;
    for (idx, tok) in text.split(' ').enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if prev_was_basic && !tok.is_empty() {
            out.push_str("[REDACTED]");
            prev_was_basic = false;
            continue;
        }
        if tok.eq_ignore_ascii_case("basic") {
            out.push_str(tok);
            prev_was_basic = true;
            continue;
        }
        prev_was_basic = false;
        if let Some((k, v)) = tok.split_once('=') {
            if !v.is_empty() && is_sensitive_command_key(k) {
                out.push_str(k);
                out.push_str("=[REDACTED]");
                continue;
            }
        }
        out.push_str(tok);
    }
    out
}

/// Strips control and Unicode bidi characters **before** redacting secrets (defeating bidi-split
/// credential reconstitution), scrubs known secrets and sensitive `KEY=value`/`Basic` tokens,
/// collapses whitespace, and caps output length for OSC 0/2/133/7501 titles and commands.
#[must_use]
pub(crate) fn sanitize_terminal_title(raw: &str, max_chars: usize) -> Option<String> {
    if raw.trim().is_empty() || max_chars == 0 {
        return None;
    }
    let bounded = clamp_utf8_prefix(raw, MAX_OSC_TITLE_SCAN_BYTES);
    let mut normalized = String::with_capacity(bounded.len().min(MAX_OSC_TITLE_SCAN_BYTES));
    let mut prev_space = true;
    for ch in bounded.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
            continue;
        }
        normalized.push(ch);
        prev_space = false;
    }
    let normalized_trimmed = normalized.trim();
    if normalized_trimmed.is_empty() {
        return None;
    }
    let redacted = owo_ctl::redact_text(normalized_trimmed);
    let scrubbed = redact_command_secrets(&redacted);
    let capped: String = scrubbed.chars().take(max_chars).collect();
    let trimmed = capped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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

/// 4-byte magic prefix for `#345` replay-framed PTY `stream.open` streams (`pty-framed.<id>`).
pub const PTY_REPLAY_HEADER_MAGIC: &[u8; 4] = b"OWOR";
/// Protocol version encoded in the 16-byte `OWOR` replay-boundary header.
pub const PTY_REPLAY_HEADER_VERSION: u32 = 1;
/// Fixed byte length of the `OWOR` replay header (`magic[4] || version_be[4] || replay_bytes_be[8]`).
pub const PTY_REPLAY_HEADER_LEN: usize = 16;
/// Fail-closed upper bound on declared `OWOR` replay byte count (`16 MiB`).
pub const MAX_FRAMED_REPLAY_BYTES: u64 = 16 * 1024 * 1024;

/// Incremental decoder splitting `owo-ptyd`'s `pty-framed.<session_id>` `OWOR` v1 stream into exact
/// historical replay bytes (`FeedMode::Replay`) followed by raw live bytes (`FeedMode::Live`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReplayFrameDecoder {
    /// Unframed raw stream (legacy `pty.<session_id>`): every byte is live.
    #[default]
    Live,
    /// Accumulating the initial 16-byte `OWOR` v1 header across arbitrary socket reads.
    ReadingHeader {
        buf: [u8; PTY_REPLAY_HEADER_LEN],
        filled: usize,
    },
    /// Consuming exact historical `ScrollbackRing` snapshot bytes before transitioning to `Live`.
    ReadingReplay { remaining: u64 },
}

impl ReplayFrameDecoder {
    /// Creates a decoder expecting a 16-byte `OWOR` v1 header at stream byte `0`.
    #[must_use]
    pub const fn new_framed() -> Self {
        Self::ReadingHeader {
            buf: [0u8; PTY_REPLAY_HEADER_LEN],
            filled: 0,
        }
    }

    /// Feeds incoming socket bytes, dispatching replay chunks (`FeedMode::Replay`) and live chunks
    /// (`FeedMode::Live`) to `on_chunk`. Fails closed on invalid `OWOR` magic, version, or length.
    pub fn feed(
        &mut self,
        mut bytes: &[u8],
        on_chunk: &mut dyn FnMut(FeedMode, &[u8]),
    ) -> Result<(), TerminalError> {
        while !bytes.is_empty() {
            match self {
                Self::Live => {
                    on_chunk(FeedMode::Live, bytes);
                    break;
                }
                Self::ReadingHeader { buf, filled } => {
                    let need = PTY_REPLAY_HEADER_LEN.saturating_sub(*filled);
                    let take = need.min(bytes.len());
                    buf[*filled..(*filled + take)].copy_from_slice(&bytes[..take]);
                    *filled += take;
                    bytes = &bytes[take..];
                    if *filled == PTY_REPLAY_HEADER_LEN {
                        if &buf[0..4] != PTY_REPLAY_HEADER_MAGIC {
                            return Err(TerminalError::Io(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid OWOR PTY replay header magic",
                            )));
                        }
                        let version = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                        if version != PTY_REPLAY_HEADER_VERSION {
                            return Err(TerminalError::Io(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("unsupported OWOR PTY replay header version {version}"),
                            )));
                        }
                        let replay_bytes = u64::from_be_bytes([
                            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
                        ]);
                        if replay_bytes > MAX_FRAMED_REPLAY_BYTES {
                            return Err(TerminalError::Io(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("OWOR replay_bytes {replay_bytes} exceeds cap"),
                            )));
                        }
                        *self = if replay_bytes == 0 {
                            Self::Live
                        } else {
                            Self::ReadingReplay {
                                remaining: replay_bytes,
                            }
                        };
                    }
                }
                Self::ReadingReplay { remaining } => {
                    let take = (*remaining).min(bytes.len() as u64) as usize;
                    if take > 0 {
                        on_chunk(FeedMode::Replay, &bytes[..take]);
                        *remaining -= take as u64;
                        bytes = &bytes[take..];
                    }
                    if *remaining == 0 {
                        *self = Self::Live;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Computes pixel dimensions `(xpixel, ypixel)` for `TIOCSWINSZ` from `(cols, rows)` using `metrics`.
#[must_use]
pub fn terminal_pixel_dims_with_metrics(
    cols: u16,
    rows: u16,
    metrics: TerminalCellMetrics,
) -> (u16, u16) {
    let xpixel = ((f64::from(cols) * metrics.cell_width).round() as u32).min(u32::from(u16::MAX))
        as u16;
    let ypixel = ((f64::from(rows) * metrics.line_height).round() as u32).min(u32::from(u16::MAX))
        as u16;
    (xpixel, ypixel)
}

/// Computes pixel dimensions `(xpixel, ypixel)` for `TIOCSWINSZ` from `(cols, rows)` at default metrics.
#[must_use]
pub fn terminal_pixel_dims(cols: u16, rows: u16) -> (u16, u16) {
    terminal_pixel_dims_with_metrics(cols, rows, TerminalCellMetrics::default())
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

/// Summary of borrowed metadata fields that changed during [`VtMetaCache::sync_from_vt`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct VtMetaChanges {
    title_or_status_changed: bool,
    cwd_changed: bool,
}

#[derive(Debug, Clone, Default)]
struct VtMetaCache {
    title: Option<String>,
    cwd: Option<String>,
    cwd_host: String,
    last_program_status: Option<ProgramStatus>,
    last_session_resume: Option<SessionResume>,
}

impl VtMetaCache {
    fn sync_from_vt(&mut self, vt: &GhosttyVt) -> VtMetaChanges {
        let mut changes = VtMetaChanges::default();
        let next_title = vt.title();
        if self.title.as_deref() != next_title {
            self.title = next_title.map(str::to_owned);
            changes.title_or_status_changed = true;
        }
        let next_cwd = vt.cwd();
        let next_host = vt.cwd_host();
        if self.cwd.as_deref() != next_cwd || self.cwd_host != next_host {
            self.cwd = next_cwd.map(str::to_owned);
            self.cwd_host.clear();
            self.cwd_host.push_str(next_host);
            changes.cwd_changed = self.cwd.is_some();
        }
        let next_ps = vt.last_program_status();
        if self.last_program_status.as_ref() != next_ps {
            self.last_program_status = next_ps.cloned();
            changes.title_or_status_changed = true;
        }
        let next_resume = vt.last_session_resume();
        if self.last_session_resume.as_ref() != next_resume {
            self.last_session_resume = next_resume.cloned();
        }
        changes
    }
}

/// Terminal screen buffer facade backed by a Seam 2 [`OwOMetalSurface`],
/// reading visible cells and scrollback on demand directly from the shared VT grid.
#[derive(Debug)]
pub struct Vt100Screen {
    surface: OwOMetalSurface,
    meta: VtMetaCache,
    pending_pty_writes: VecDeque<u8>,
    pending_clipboard_store: Option<String>,
    pending_cwd_change: Option<(String, String)>,
    active_command: Option<String>,
    title_signal_dirty: bool,
}

impl Vt100Screen {
    fn from_vt(vt: GhosttyVt) -> Self {
        let surface = OwOMetalSurface::new(vt);
        let mut meta = VtMetaCache::default();
        surface.with_vt(|vt| {
            let _ = meta.sync_from_vt(vt);
        });
        Self {
            surface,
            meta,
            pending_pty_writes: VecDeque::new(),
            pending_clipboard_store: None,
            pending_cwd_change: None,
            active_command: None,
            title_signal_dirty: false,
        }
    }

    /// Creates an infallible default `80x24` VT100 screen grid.
    #[must_use]
    pub fn default_80x24() -> Self {
        Self::from_vt(GhosttyVt::default_80x24())
    }

    /// Creates a blank VT100 screen grid (`cols >= 1`, `rows >= 1`).
    pub fn new(cols: u16, rows: u16) -> Result<Self, TerminalError> {
        Ok(Self::from_vt(GhosttyVt::new(cols, rows)?))
    }

    fn sync_meta(&mut self) -> VtMetaChanges {
        let meta = &mut self.meta;
        self.surface.with_vt(|vt| meta.sync_from_vt(vt))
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

    /// Returns the shared [`SessionSlot`] backing this terminal screen.
    #[must_use]
    pub fn slot(&self) -> &Arc<SessionSlot> {
        self.surface.slot()
    }

    /// Executes `f` while holding the underlying [`GhosttyVt`] mutex once.
    pub fn with_vt<R>(&self, f: impl FnOnce(&GhosttyVt) -> R) -> R {
        self.surface.with_vt(f)
    }

    /// Drains queued [`VtEvent`]s emitted by a [`PtyWorkerPool`] shard, refreshes cached metadata,
    /// and reconciles viewport selection/search state.
    pub fn sync_from_slot(&mut self) {
        let mut events = Vec::new();
        self.surface.slot().drain_events(&mut events);
        if !events.is_empty() {
            self.apply_vt_events(events);
        }
        let changes = self.sync_meta();
        if changes.title_or_status_changed {
            self.title_signal_dirty = true;
        }
        if changes.cwd_changed && self.pending_cwd_change.is_none() {
            if let Some(cwd) = self.meta.cwd.clone() {
                let host = self.meta.cwd_host.clone();
                self.pending_cwd_change = Some((cwd, host));
            }
        }
        self.surface.reconcile_external_vt_mutation();
    }

    #[must_use]
    pub fn cols(&self) -> u16 {
        self.surface.with_vt(GhosttyVt::cols)
    }

    /// Returns the latest native OSC `21337`/`7501` agent status notification observed on this PTY.
    #[must_use]
    pub fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
        self.surface.with_vt(GhosttyVt::osc_agent_signal)
    }

    /// Returns the latest structured Rex `OSC 7501` / `OSC 21337` program status report, if active.
    #[must_use]
    pub fn last_program_status(&self) -> Option<&ProgramStatus> {
        self.meta.last_program_status.as_ref()
    }

    /// Returns the latest `OSC 9;4` terminal progress report, if active.
    #[must_use]
    pub fn last_progress(&self) -> Option<ProgressReport> {
        self.surface.with_vt(GhosttyVt::last_progress)
    }

    /// Returns the latest validated `OSC 7577` session resume metadata, if active.
    #[must_use]
    pub fn last_session_resume(&self) -> Option<&SessionResume> {
        self.meta.last_session_resume.as_ref()
    }

    #[must_use]
    pub fn rows(&self) -> u16 {
        self.surface.with_vt(GhosttyVt::rows)
    }

    /// Monotonic generation bumped once per committed grid/viewport mutation.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.surface.with_vt(GhosttyVt::generation)
    }

    /// Drains and resets accumulated viewport damage from the VT engine.
    pub fn take_damage(&mut self) -> VtDamage {
        self.surface.with_vt_mut(GhosttyVt::take_damage)
    }

    #[must_use]
    pub fn cursor(&self) -> (u16, u16) {
        let cur = self.surface.with_vt(GhosttyVt::cursor);
        (cur.row, cur.col)
    }

    /// Full cursor snapshot (position, shape, visibility, wide-cell span).
    #[must_use]
    pub fn cursor_state(&self) -> CursorState {
        self.surface.with_vt(GhosttyVt::cursor)
    }

    /// Active terminal mode bitflags (`APP_CURSOR`, `ALT_SCREEN`, `KITTY_KEYBOARD_PROTOCOL`,
    /// `FOCUS_IN_OUT`, `MOUSE_MODE`, `SGR_MOUSE`, `BRACKETED_PASTE`, etc.).
    #[must_use]
    pub fn term_mode(&self) -> TermModes {
        self.surface.with_vt(GhosttyVt::modes)
    }

    /// Active DECSCUSR cursor shape (`Block`, `Beam`, `Underline`, `HollowBlock`, `Hidden`).
    #[must_use]
    pub fn cursor_shape(&self) -> CursorShape {
        self.surface.with_vt(GhosttyVt::cursor).shape
    }

    /// Updates the RGB color palette used to answer OSC 10/11/12/4 color queries.
    pub fn set_theme_colors(&mut self, theme: &ResolvedTheme) {
        let palette = vt_palette_from_theme(theme);
        self.surface.with_vt_mut(|vt| vt.set_palette(palette));
    }

    /// Returns `true` while a `?2026h` synchronized update frame is actively buffered.
    #[must_use]
    pub fn is_synchronized_update_active(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::is_synchronized_update_active)
    }

    /// Flushes a `?2026h` synchronized update if its safety deadline (`150ms`) has elapsed.
    pub fn flush_expired_sync_update(&mut self) -> bool {
        let mut events = Vec::new();
        let flushed = self.surface.flush_expired_sync_update(&mut events);
        if flushed {
            let _ = self.sync_meta();
            self.apply_vt_events(events);
        }
        flushed
    }

    /// Immediately flushes any buffered `?2026h` synchronized update bytes to the screen grid.
    pub fn force_flush_sync_update(&mut self) {
        let mut events = Vec::new();
        self.surface.force_flush_sync_update(&mut events);
        let _ = self.sync_meta();
        self.apply_vt_events(events);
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
    pub fn inferred_activity_title(&self) -> Option<String> {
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
    pub fn title(&self) -> Option<&str> {
        self.meta.title.as_deref()
    }

    pub(crate) fn cwd_host(&self) -> &str {
        &self.meta.cwd_host
    }

    /// Current working directory reported via `OSC 7;file://host/path`.
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.meta.cwd.as_deref()
    }

    /// Returns the validated OSC-8 hyperlink URI attached to active grid cell `(row, col)`.
    #[must_use]
    pub fn cell_hyperlink(&self, row: u16, col: u16) -> Option<String> {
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

    #[must_use]
    pub fn bell_count(&self) -> u64 {
        self.surface.with_vt(GhosttyVt::bell_count)
    }

    /// Returns `true` while the VT100 alternate screen buffer (`?1049h`/`?1047h`/`?47h`) is active.
    #[must_use]
    pub fn in_alternate_screen(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::ALT_SCREEN)
    }

    /// Returns `true` when DEC private cursor visibility (`?25h`) is enabled.
    #[must_use]
    pub fn cursor_visible(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::SHOW_CURSOR)
    }

    /// Returns `true` when DEC bracketed paste mode (`?2004h`) is enabled.
    #[must_use]
    pub fn bracketed_paste(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::BRACKETED_PASTE)
    }

    /// Returns `true` when X10/VT200 mouse click reporting (`?1000h`) is enabled.
    #[must_use]
    pub fn mouse_x10(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::MOUSE_REPORT_CLICK)
    }

    /// Returns `true` when SGR extended mouse coordinate encoding (`?1006h`) is enabled.
    #[must_use]
    pub fn mouse_sgr(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .contains(TermModes::SGR_MOUSE)
    }

    /// Returns `true` when any TUI mouse reporting mode (`?1000`/`?1002`/`?1003`) is enabled.
    #[must_use]
    pub fn mouse_reporting_enabled(&self) -> bool {
        self.surface
            .with_vt(GhosttyVt::modes)
            .intersects(TermModes::MOUSE_MODE)
    }

    /// Returns `true` when alternate-screen mouse-wheel translation (`?1007h`) should emit
    /// cursor keys (`ArrowUp`/`ArrowDown`) instead of scrolling local scrollback.
    #[must_use]
    pub fn alternate_scroll_enabled(&self) -> bool {
        let modes = self.surface.with_vt(GhosttyVt::modes);
        modes.contains(TermModes::ALT_SCREEN)
            && !modes.intersects(TermModes::MOUSE_MODE)
            && modes.contains(TermModes::ALTERNATE_SCROLL)
    }

    /// Active 0-based inclusive DECSTBM scroll region `(top, bottom)`.
    #[must_use]
    pub fn scroll_region(&self) -> (u16, u16) {
        self.surface.with_vt(GhosttyVt::scroll_region)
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
    pub fn selection(&self) -> Option<TerminalSelection> {
        self.surface.selection()
    }

    /// Sets the active viewport cell selection, clamping endpoints to valid coordinates.
    pub fn set_selection(&mut self, selection: TerminalSelection) {
        self.surface.set_selection(selection);
    }

    /// Clears the active viewport cell selection.
    pub fn clear_selection(&mut self) {
        self.surface.clear_selection();
    }

    /// Maps a visible viewport row (`0..self.rows()`) to its absolute buffer row index.
    #[must_use]
    pub fn visible_row_to_abs(&self, row_idx: usize) -> Option<usize> {
        self.surface.with_vt(|vt| vt.visible_row_to_abs(row_idx))
    }

    /// Zero-copy visitation of every cell in 0-based visible row `vis_row` (snapshots and unlocks
    /// before invoking `f` so re-entrant callbacks cannot deadlock).
    pub fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
        self.surface.slot().visit_visible_row(vis_row, f);
    }

    /// Extracts trimmed lines for the active viewport selection, joined by `\n`.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        self.surface.selected_text()
    }

    /// Returns up to `max_lines` most recent primary scrollback lines (oldest to newest),
    /// computed on demand directly from the VT grid.
    #[must_use]
    pub fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String> {
        self.surface
            .with_vt(|vt| vt.recent_scrollback_tail(max_lines))
    }

    /// Materializes primary scrollback lines on demand from the VT grid.
    #[must_use]
    pub fn scrollback(&self) -> VecDeque<String> {
        self.surface.with_vt(|vt| {
            let len = vt.scrollback_len();
            if len == 0 {
                VecDeque::new()
            } else {
                vt.recent_scrollback_tail(len).into()
            }
        })
    }

    /// Number of retained scrollback lines in the primary history buffer.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        self.surface.with_vt(GhosttyVt::scrollback_len)
    }

    /// Approximate retained scrollback memory footprint in bytes (capped at `MAX_VIEWER_SCROLLBACK_BYTES`).
    #[must_use]
    pub fn scrollback_bytes(&self) -> usize {
        self.surface.with_vt(GhosttyVt::scrollback_bytes)
    }

    /// Current scrollback viewport offset (`0` = pinned to live bottom, `> 0` = scrolled up).
    #[must_use]
    pub fn scroll_offset(&self) -> usize {
        self.surface.with_vt(GhosttyVt::scroll_offset)
    }

    /// Scrolls the viewport up (`delta > 0`) into scrollback or down (`delta < 0`) toward live bottom.
    pub fn scroll_lines(&mut self, delta: isize) {
        self.surface.with_vt_mut(|vt| vt.scroll_lines(delta));
        let _ = self.sync_meta();
    }

    /// Pins the terminal viewport back to the live bottom (`scroll_offset = 0`).
    pub fn scroll_to_bottom(&mut self) {
        self.surface.with_vt_mut(GhosttyVt::scroll_to_bottom);
        let _ = self.sync_meta();
    }

    /// Clears visible grid contents, saved scrollback history, and selection on the primary
    /// screen, resetting DECSTBM and cursor to `(0, 0)`. No-op while alternate screen is active.
    pub fn clear_scrollback(&mut self) {
        self.surface.clear_scrollback();
        let _ = self.sync_meta();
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
    pub fn line_text(&self, row: u16) -> Option<String> {
        self.surface.with_vt(|vt| vt.line_text(row))
    }

    /// Returns visible screen lines with trailing spaces preserved up to the cursor on the active line.
    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        self.surface.with_vt(GhosttyVt::visible_lines)
    }

    /// Resizes the VT100 grid with full reflow and scrollback preservation.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
        self.surface.resize(cols, rows)?;
        let _ = self.sync_meta();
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

    fn feed_bytes_with_mode(&mut self, data: &[u8], mode: FeedMode) {
        let mut events = Vec::new();
        self.surface.feed_bytes(data, mode, &mut events);
        let _ = self.sync_meta();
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
}

pub use crate::terminal_surface::TerminalRenderOptions;

/// Interactive VT100 terminal pane backed by an `owod` `stream.open` `AF_UNIX` `socketpair`.
#[derive(Debug)]
pub struct PtyStreamTerminal {
    session_id: String,
    session_name: String,
    screen: Vt100Screen,
    transport: PtyTransport,
    replay_decoder: ReplayFrameDecoder,
    pool_handle: Option<PtyPoolHandle>,
    last_seen_bg_gen: u64,
    last_resize: Option<ResizeRequest>,
    telemetry: TelemetryStripData,
    cpu_cluster_pcts: Option<(u8, u8)>,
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
            replay_decoder: ReplayFrameDecoder::Live,
            pool_handle: None,
            last_seen_bg_gen: 0,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            cpu_cluster_pcts: None,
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
            replay_decoder: ReplayFrameDecoder::Live,
            pool_handle: None,
            last_seen_bg_gen: 0,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            cpu_cluster_pcts: None,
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
            replay_decoder: ReplayFrameDecoder::Live,
            pool_handle: None,
            last_seen_bg_gen: 0,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            cpu_cluster_pcts: None,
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
            replay_decoder: ReplayFrameDecoder::Live,
            pool_handle: None,
            last_seen_bg_gen: 0,
            last_resize: None,
            telemetry: TelemetryStripData::default(),
            cpu_cluster_pcts: None,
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
        let palette = self.screen.surface().with_vt(GhosttyVt::palette);
        let grid_rect = self.screen.surface().grid_content_rect();
        let metrics = self.screen.surface().cell_metrics();
        let mut fresh = Vt100Screen::new(self.screen.cols(), self.screen.rows())?;
        fresh.surface_mut().with_vt_mut(|vt| vt.set_palette(palette));
        fresh.surface_mut().set_grid_content_rect(grid_rect);
        fresh.surface_mut().set_cell_metrics(metrics);
        self.screen = fresh;
        self.replay_decoder = decoder;
        self.last_seen_bg_gen = 0;
        Ok(())
    }

    /// Attaches `stream` + `decoder` directly to a [`PtyWorkerPool`] P-core shard (`#463`).
    ///
    /// Any `initial_bytes` are decoded synchronously into the fresh VT slot before the shard
    /// registers `stream`, guaranteeing strict byte ordering and fail-closed `OWOR` validation.
    pub fn attach_stream_pooled(
        &mut self,
        pool: &Arc<PtyWorkerPool>,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
        is_active: bool,
    ) -> Result<(), TerminalError> {
        self.attach_stream_pooled_with_initial(
            pool,
            stream,
            decoder,
            initial_bytes,
            false,
            is_active,
        )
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
        let palette = self.screen.surface().with_vt(GhosttyVt::palette);
        let grid_rect = self.screen.surface().grid_content_rect();
        let metrics = self.screen.surface().cell_metrics();
        let mut fresh = Vt100Screen::new(self.screen.cols(), self.screen.rows())?;
        fresh.surface_mut().with_vt_mut(|vt| vt.set_palette(palette));
        fresh.surface_mut().set_grid_content_rect(grid_rect);
        fresh.surface_mut().set_cell_metrics(metrics);
        let slot = Arc::clone(fresh.slot());
        let handle = pool.attach_session_with_initial(
            &self.session_id,
            slot,
            stream,
            decoder,
            initial_bytes,
            initial_is_raw_replay,
            is_active,
        )?;
        fresh.sync_from_slot();
        self.transport.set_link_state(SessionLinkState::Connected);
        self.screen = fresh;
        self.pool_handle = Some(handle);
        self.replay_decoder = ReplayFrameDecoder::Live;
        self.last_seen_bg_gen = 0;
        Ok(())
    }

    /// Updates whether this terminal's [`SessionSlot`] is currently the visible active tab.
    pub fn set_pool_active(&mut self, active: bool) {
        self.screen.slot().set_active(active);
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
        self.screen.clear_selection();
    }

    /// Borrows the Seam 2 [`OwOMetalSurface`] owning viewport interaction state.
    #[must_use]
    pub const fn surface(&self) -> &OwOMetalSurface {
        self.screen.surface()
    }

    /// Mutably borrows the Seam 2 [`OwOMetalSurface`].
    pub fn surface_mut(&mut self) -> &mut OwOMetalSurface {
        self.screen.surface_mut()
    }

    /// Returns the exact `grid_content_rect` for `pane` given current offline-banner visibility.
    #[must_use]
    pub fn grid_content_rect(&self, pane: Rect) -> Rect {
        let pane = sanitize_pane(pane);
        terminal_viewport_layout(pane, self.is_offline_banner_visible()).grid_content_rect
    }

    /// Returns the exact logical cursor rectangle inside `pane` for IME candidate positioning.
    #[must_use]
    pub fn cursor_viewport_rect(&self, pane: Rect) -> Option<Rect> {
        self.screen
            .surface()
            .cursor_viewport_rect_in_rect(self.grid_content_rect(pane))
    }

    /// Feeds raw bytes from a `pty-framed.<session_id>` stream through the active `OWOR` decoder,
    /// routing the exact replay prefix into `FeedMode::Replay` and trailing live bytes into `FeedMode::Live`.
    pub fn feed_framed_bytes(&mut self, data: &[u8]) -> Result<(), TerminalError> {
        let screen = &mut self.screen;
        self.replay_decoder.feed(data, &mut |mode, chunk| match mode {
            FeedMode::Replay => screen.feed_replay_bytes(chunk),
            FeedMode::Live => screen.feed_bytes(chunk),
        })
    }

    /// Updates the RGB palette used by OSC 10/11/12/4 terminal color queries.
    pub fn set_theme_colors(&mut self, theme: &ResolvedTheme) {
        self.screen.set_theme_colors(theme);
    }

    /// Drains the latest OSC 52 clipboard payload emitted by the terminal application, if any.
    pub fn take_pending_clipboard_store(&mut self) -> Option<String> {
        self.screen.take_pending_clipboard_store()
    }

    /// Drains the latest OSC 7 `(path, host)` working-directory change emitted by the terminal, if any.
    pub fn take_pending_cwd_change(&mut self) -> Option<(String, String)> {
        self.screen.take_pending_cwd_change()
    }

    /// Returns `true` (and clears the flag) when an OSC 0/2, 7501, or 133 signal updated
    /// dynamic title/command metadata on this terminal pane.
    pub fn take_pending_title_signal_dirty(&mut self) -> bool {
        self.screen.take_pending_title_signal_dirty()
    }

    /// Active `OSC 7501` / `OSC 21337` program status title when non-Clear and non-empty.
    #[must_use]
    pub fn active_program_title(&self) -> Option<&str> {
        self.screen.active_program_title()
    }

    /// Current terminal window title set via `OSC 0` / `OSC 2`, if any.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.screen.title()
    }

    /// Latest active command string reported via `OSC 133;B/C`, if any.
    #[must_use]
    pub fn active_command(&self) -> Option<&str> {
        self.screen.active_command()
    }

    /// Derives a sanitized dynamic activity title from OSC 7501 / OSC 0-2 / OSC 133 signals.
    #[must_use]
    pub fn inferred_activity_title(&self) -> Option<String> {
        self.screen.inferred_activity_title()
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
        if self.pool_handle.is_some() {
            self.screen.slot().pending_outbound_len()
        } else {
            self.transport.pending_outbound_len()
        }
    }

    #[must_use]
    pub fn is_attached(&self) -> bool {
        if self.pool_handle.is_some() {
            self.screen.slot().is_attached()
        } else {
            self.transport.is_attached()
        }
    }

    /// Returns the raw Unix file descriptor of the attached PTY `socketpair`, if any.
    #[must_use]
    pub fn attached_fd(&self) -> Option<i32> {
        if self.pool_handle.is_some() {
            self.screen.slot().attached_fd()
        } else {
            self.transport.attached_fd()
        }
    }

    #[must_use]
    pub fn link_state(&self) -> SessionLinkState {
        if self.pool_handle.is_some() {
            self.screen.slot().link_state()
        } else {
            self.transport.link_state()
        }
    }

    pub fn set_link_state(&mut self, state: SessionLinkState) {
        self.transport.set_link_state(state);
        self.screen.slot().set_link_state(state);
    }

    #[must_use]
    pub const fn screen(&self) -> &Vt100Screen {
        &self.screen
    }

    pub fn screen_mut(&mut self) -> &mut Vt100Screen {
        &mut self.screen
    }

    /// Returns the latest structured Rex `OSC 7501` / `OSC 21337` program status report, if active.
    #[must_use]
    pub fn last_program_status(&self) -> Option<&ProgramStatus> {
        self.screen.last_program_status()
    }

    /// Returns the latest `OSC 9;4` terminal progress report, if active.
    #[must_use]
    pub fn last_progress(&self) -> Option<ProgressReport> {
        self.screen.last_progress()
    }

    /// Returns the latest validated `OSC 7577` session resume metadata, if active.
    #[must_use]
    pub fn last_session_resume(&self) -> Option<&SessionResume> {
        self.screen.last_session_resume()
    }

    #[must_use]
    pub fn last_resize(&self) -> Option<&ResizeRequest> {
        self.last_resize.as_ref()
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
    pub fn selection(&self) -> Option<TerminalSelection> {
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
    /// using the exact cell geometry of [`OwOMetalSurface`].
    #[must_use]
    pub fn viewport_point_to_grid_cell(&self, pane: Rect, pt: (f64, f64)) -> Option<(u16, u16)> {
        self.screen
            .surface()
            .point_to_grid_cell_in_rect(self.grid_content_rect(pane), pt)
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
        if let Some(ref handle) = self.pool_handle {
            if self.screen.has_pending_pty_writes() {
                let replies = self.screen.take_pending_pty_writes();
                let _ = handle.send_outbound(&replies)?;
            }
            return handle.send_outbound(bytes);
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
        let Some(ref handle) = self.pool_handle else {
            return Ok((0, 0, false));
        };
        let slot = Arc::clone(self.screen.slot());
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
            self.screen.sync_from_slot();
        }

        if still_attached && self.screen.has_pending_pty_writes() {
            let replies = self.screen.take_pending_pty_writes();
            let _ = handle.send_outbound(&replies);
        }

        if !still_attached {
            self.transport.set_link_state(SessionLinkState::Disconnected);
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
            let flushed_sync = self.screen.flush_expired_sync_update();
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
        let flushed_sync = self.screen.flush_expired_sync_update();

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
    pub const fn cell_metrics(&self) -> TerminalCellMetrics {
        self.screen.surface().cell_metrics()
    }

    /// Updates font-measured cell metrics for hit-testing, cursor geometry, and rendering.
    pub fn set_cell_metrics(&mut self, metrics: TerminalCellMetrics) {
        self.screen.surface_mut().set_cell_metrics(metrics);
    }

    /// Advances playing Kitty Graphics animations to `now_ms`, returning next frame timestamp in ms.
    pub fn tick_kitty_animations(&mut self, now_ms: u64) -> Option<u64> {
        self.screen.surface_mut().tick_kitty_animations(now_ms)
    }

    /// Resizes the VT100 screen grid and records a [`ResizeRequest`] (including pixel dims) for `owo-ptyd`.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<ResizeRequest, TerminalError> {
        self.screen.resize(cols, rows)?;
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
        self.telemetry.link_offline || self.link_state() != SessionLinkState::Connected
    }

    /// Computes the exact VT100 `(cols, rows)` fitting `pane_rect` for this terminal's
    /// current offline banner visibility and active cell metrics.
    #[must_use]
    pub fn grid_for_pane(&self, pane_rect: Rect) -> (u16, u16) {
        terminal_grid_for_pane_with_metrics(
            pane_rect,
            self.is_offline_banner_visible(),
            self.cell_metrics(),
        )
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
    pub fn append_terminal_scene_with_focus_and_blink(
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
                self.screen
                    .surface()
                    .append_surface_scene_in_rect_with_options(
                        grid_rect,
                        opts,
                        theme,
                        scene,
                        hit_rects,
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
                self.screen
                    .surface_mut()
                    .append_surface_scene_in_rect_with_options_cached(
                        grid_rect,
                        opts,
                        theme,
                        scene,
                        hit_rects,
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
    fn from_terminal(term: &PtyStreamTerminal) -> Self {
        let (in_alt_screen, scrollback_len, visible_rows, scroll_offset) =
            term.screen.with_vt(|vt| {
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
                    is_fun,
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
        is_fun,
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

/// Computes the exact VT100 `(cols, rows)` that fit inside `pane` without clipping
/// at the supplied [`TerminalCellMetrics`], accounting for the telemetry strip, frame inset,
/// offline banner, and terminal grid padding.
#[must_use]
pub fn terminal_grid_for_pane_with_metrics(
    pane: Rect,
    show_offline: bool,
    metrics: TerminalCellMetrics,
) -> (u16, u16) {
    let pane = sanitize_pane(pane);
    let vp = terminal_viewport_layout(pane, show_offline);
    let content = vp.grid_content_rect;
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
/// at default `13pt` `0xProto` metrics.
#[must_use]
pub fn terminal_grid_for_pane(pane: Rect, show_offline: bool) -> (u16, u16) {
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
pub fn format_cpu_cluster_value(overall_pct: u8, cluster_pcts: Option<(u8, u8)>) -> String {
    match cluster_pcts {
        Some((p, e)) => format!("P:{}% E:{}%", p.min(100), e.min(100)),
        None => format!("{}%", overall_pct.min(100)),
    }
}

#[allow(clippy::too_many_arguments)]
fn append_telemetry_strip(
    telemetry: &TelemetryStripData,
    cpu_cluster_pcts: Option<(u8, u8)>,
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

pub(crate) fn contrast_on(bg: ColorRgba) -> ColorRgba {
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
        // Box-drawing and Powerline glyphs route to pixel-snapped procedural sprites in SceneText
        // (zero 176B SDF `term_glyph_*` SceneQuads emitted).
        assert!(
            !scene
                .quads
                .iter()
                .any(|q| q.id.starts_with("term_glyph_")),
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
    fn ticket_450_vt100_retains_osc02_title_osc7501_status_and_osc133_semantic_prompt(
    ) -> Result<(), TerminalError> {
        let mut screen = Vt100Screen::new(80, 24)?;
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
        let redacted = screen
            .inferred_activity_title()
            .unwrap_or_default();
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

        let mut replay_screen = Vt100Screen::new(80, 24)?;
        replay_screen.feed_replay_bytes(b"\x1b]0;Recovered Title\x07");
        assert!(replay_screen.take_pending_title_signal_dirty());
        assert_eq!(
            replay_screen.inferred_activity_title().as_deref(),
            Some("Recovered Title")
        );
        assert!(!replay_screen.has_pending_pty_writes());
        Ok(())
    }
}
