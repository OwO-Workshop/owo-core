//! Sharded P-core PTY worker pool (`#463`).
//!
//! Moves all non-blocking `AF_UNIX` `socketpair` reads, `OWOR` replay-frame decoding,
//! and `GhosttyVt` parsing off Thread 1 onto `N = min(available_parallelism, 8)`
//! `QOS_CLASS_USER_INTERACTIVE` shards (`fnv1a(session_id) % N`), each backed by a
//! persistent `owo_ctl::io_poll::FdPoller` (`kqueue` `EVFILT_READ` + `EVFILT_USER` +
//! on-demand `EVFILT_WRITE` / `EVFILT_TIMER`).
//!
//! Shards invoke the main-queue wake callback **only** when the active session receives
//! committed output (`is_active && !is_synchronized_update_active() && !paused`). Hidden
//! tabs update `bg_gen` and `events` silently with zero `CVDisplayLink` wakeups.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owo_ctl::agent_profile::AgentActivitySignal;
use owo_ctl::io_poll::{FdPoller, FdPollerWaker, PollEvent, PollInterest};
use owo_ctl::qos::{set_current_thread_qos, ThreadQos};

use crate::left_rail::SessionLinkState;
use crate::pty_transport::{PtyTransport, PTY_MAX_POLL_READ_BYTES};
use crate::terminal_pane::ReplayFrameDecoder;
use crate::terminal_vt::{
    CellAttrs, CellView, CommandOutputSpan, CursorState, FeedMode, GhosttyVt, HyperlinkTarget,
    ProgramStatus, ProgressReport, RowSemanticPrompt, SessionResume, TermModes, TerminalError,
    TerminalImagePlacement, TerminalVt, VtDamage, VtEvent, VtPaletteRgb,
};

/// Upper bound on `QOS_CLASS_USER_INTERACTIVE` shard threads in [`PtyWorkerPool`].
pub const PTY_POOL_MAX_SHARDS: usize = 8;

/// Maximum buffered outbound VT query replies (`PtyWrite`) per shard session.
const MAX_SHARD_PTY_REPLY_BYTES: usize = 64 * 1024;

/// Maximum queued [`VtEvent`]s retained per [`SessionSlot`] before dropping oldest entries.
const MAX_SLOT_EVENTS: usize = 4_096;

/// High bit tagging `EVFILT_TIMER` tokens so they never collide with FD slot tokens.
const TIMER_TOKEN_BIT: usize = 1usize << (usize::BITS - 1);

/// Minimum watchdog timer re-arm interval in milliseconds.
const MIN_SYNC_TIMER_MS: u64 = 5;

/// Split result of draining active vs background terminal activity (`#463`).
///
/// Hidden-tab bytes (`bg_bytes > 0` with `active_bytes == 0 && !status_changed`) must never
/// wake 120 Hz `CVDisplayLink`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PollTerminalResult {
    pub active_bytes: usize,
    pub bg_bytes: usize,
    pub status_changed: bool,
}

impl PollTerminalResult {
    /// Combined active + background byte count (for backwards-compatible `usize` callers).
    #[must_use]
    pub const fn total_bytes(self) -> usize {
        self.active_bytes.saturating_add(self.bg_bytes)
    }
}

/// Callback invoked by a shard thread when the active tab has committed bytes ready to present.
pub type PtyWakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Deterministic 64-bit FNV-1a hash used to pin sessions to shards (`fnv1a(session_id) % N`).
#[must_use]
pub(crate) const fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}

/// Maps `session_id` deterministically to a shard index in `0..shard_count.max(1)`.
#[must_use]
pub fn shard_index_for_session(session_id: &str, shard_count: usize) -> usize {
    let n = shard_count.max(1);
    (fnv1a_64(session_id.as_bytes()) as usize) % n
}

const fn link_state_to_u8(state: SessionLinkState) -> u8 {
    match state {
        SessionLinkState::Connected => 0,
        SessionLinkState::Reconnecting => 1,
        SessionLinkState::Disconnected => 2,
    }
}

const fn link_state_from_u8(raw: u8) -> SessionLinkState {
    match raw {
        0 => SessionLinkState::Connected,
        1 => SessionLinkState::Reconnecting,
        _ => SessionLinkState::Disconnected,
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sub_clamped(atomic: &AtomicUsize, delta: usize) {
    if delta == 0 {
        return;
    }
    let mut cur = atomic.load(Ordering::Acquire);
    while cur > 0 {
        let next = cur.saturating_sub(delta);
        match atomic.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(observed) => cur = observed,
        }
    }
}

fn current_thread_id_hash() -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    thread::current().id().hash(&mut hasher);
    hasher.finish()
}

fn event_changes_status(ev: &VtEvent) -> bool {
    matches!(
        ev,
        VtEvent::TitleChanged(_)
            | VtEvent::CwdChanged { .. }
            | VtEvent::Bell
            | VtEvent::AgentActivity(_)
            | VtEvent::ProgramStatus(_)
            | VtEvent::ProgressReport(_)
            | VtEvent::SessionResume(_)
            | VtEvent::SemanticPrompt(_)
    )
}

/// Per-session state shared between a [`PtyWorkerPool`] shard thread and Thread 1 UI/render.
///
/// The shard thread owns the `UnixStream` (`PtyTransport`) and `ReplayFrameDecoder` directly,
/// acquiring `vt` briefly per coalesced read burst and pushing non-`PtyWrite` events into
/// `events`. Thread 1 checks `active_dirty` / `bg_gen` atomically before locking.
#[derive(Debug)]
pub struct SessionSlot {
    pub vt: Mutex<GhosttyVt>,
    pub is_active: AtomicBool,
    pub active_dirty: AtomicBool,
    pub bg_gen: AtomicU64,
    pub events: Mutex<VecDeque<VtEvent>>,
    attached: AtomicBool,
    attached_fd: AtomicI32,
    link_state: AtomicU8,
    pending_active_bytes: AtomicUsize,
    pending_bg_bytes: AtomicUsize,
    pending_outbound_bytes: AtomicUsize,
    status_changed: AtomicBool,
    last_error: Mutex<Option<String>>,
    shard_idx: AtomicUsize,
    total_parsed_bytes: AtomicU64,
    last_worker_thread_hash: AtomicU64,
}

impl SessionSlot {
    /// Creates a new unattached [`SessionSlot`] wrapping `vt`.
    #[must_use]
    pub fn new(vt: GhosttyVt, is_active: bool) -> Arc<Self> {
        Arc::new(Self {
            vt: Mutex::new(vt),
            is_active: AtomicBool::new(is_active),
            active_dirty: AtomicBool::new(false),
            bg_gen: AtomicU64::new(0),
            events: Mutex::new(VecDeque::new()),
            attached: AtomicBool::new(false),
            attached_fd: AtomicI32::new(-1),
            link_state: AtomicU8::new(link_state_to_u8(SessionLinkState::Connected)),
            pending_active_bytes: AtomicUsize::new(0),
            pending_bg_bytes: AtomicUsize::new(0),
            pending_outbound_bytes: AtomicUsize::new(0),
            status_changed: AtomicBool::new(false),
            last_error: Mutex::new(None),
            shard_idx: AtomicUsize::new(0),
            total_parsed_bytes: AtomicU64::new(0),
            last_worker_thread_hash: AtomicU64::new(0),
        })
    }

    /// Marks whether this session is currently the visible active tab.
    pub fn set_active(&self, active: bool) {
        self.is_active.store(active, Ordering::Release);
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.is_active.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn attached_fd(&self) -> Option<i32> {
        let fd = self.attached_fd.load(Ordering::Acquire);
        (fd >= 0).then_some(fd)
    }

    #[must_use]
    pub fn link_state(&self) -> SessionLinkState {
        link_state_from_u8(self.link_state.load(Ordering::Acquire))
    }

    pub fn set_link_state(&self, state: SessionLinkState) {
        self.link_state
            .store(link_state_to_u8(state), Ordering::Release);
    }

    #[must_use]
    pub fn pending_outbound_len(&self) -> usize {
        self.pending_outbound_bytes.load(Ordering::Acquire)
    }

    /// Atomically takes and clears accumulated active-tab byte count.
    #[must_use]
    pub fn take_active_bytes(&self) -> usize {
        self.pending_active_bytes.swap(0, Ordering::AcqRel)
    }

    /// Atomically takes and clears accumulated hidden-tab byte count.
    #[must_use]
    pub fn take_bg_bytes(&self) -> usize {
        self.pending_bg_bytes.swap(0, Ordering::AcqRel)
    }

    /// Atomically takes and clears `active_dirty`.
    #[must_use]
    pub fn take_active_dirty(&self) -> bool {
        self.active_dirty.swap(false, Ordering::AcqRel)
    }

    /// Atomically takes and clears `status_changed`.
    #[must_use]
    pub fn take_status_changed(&self) -> bool {
        self.status_changed.swap(false, Ordering::AcqRel)
    }

    /// Monotonic background generation bumped on hidden-tab output.
    #[must_use]
    pub fn bg_generation(&self) -> u64 {
        self.bg_gen.load(Ordering::Acquire)
    }

    /// Total bytes parsed on this slot by pool shard workers.
    #[must_use]
    pub fn total_parsed_bytes(&self) -> u64 {
        self.total_parsed_bytes.load(Ordering::Acquire)
    }

    /// Assigned shard index (`fnv1a(session_id) % N`).
    #[must_use]
    pub fn shard_index(&self) -> usize {
        self.shard_idx.load(Ordering::Acquire)
    }

    /// Non-zero hash of the shard worker thread that most recently parsed bytes on this slot.
    #[must_use]
    pub fn last_worker_thread_hash(&self) -> u64 {
        self.last_worker_thread_hash.load(Ordering::Acquire)
    }

    /// Drains all pending [`VtEvent`]s queued by shard parsing into `out`.
    pub fn drain_events(&self, out: &mut Vec<VtEvent>) {
        let mut queue = lock_unpoisoned(&self.events);
        out.extend(queue.drain(..));
    }

    /// Returns `true` if there are queued [`VtEvent`]s waiting to be drained.
    #[must_use]
    pub fn has_pending_events(&self) -> bool {
        !lock_unpoisoned(&self.events).is_empty()
    }

    /// Takes the latest I/O or decode error observed on this slot, if any.
    #[must_use]
    pub fn take_error(&self) -> Option<String> {
        lock_unpoisoned(&self.last_error).take()
    }

    fn set_error(&self, msg: String) {
        *lock_unpoisoned(&self.last_error) = Some(msg);
    }

    fn clear_error(&self) {
        *lock_unpoisoned(&self.last_error) = None;
    }

    fn push_events(&self, events: impl IntoIterator<Item = VtEvent>) -> bool {
        let mut queue = lock_unpoisoned(&self.events);
        let mut any_status = false;
        for ev in events {
            any_status |= event_changes_status(&ev);
            if queue.len() >= MAX_SLOT_EVENTS {
                let _ = queue.pop_front();
            }
            queue.push_back(ev);
        }
        if any_status {
            self.status_changed.store(true, Ordering::Release);
        }
        any_status
    }
}

struct CompactCell {
    row: usize,
    col: u16,
    ch: char,
    width: u8,
    zw_start: u32,
    zw_len: u16,
    attrs: CellAttrs,
    uri_idx: u32,
}

const NO_URI_IDX: u32 = u32::MAX;

/// Flat snapshot arena holding visited cells without per-cell `Vec<char>` or `String` allocations.
struct CellSnapshotArena {
    cells: Vec<CompactCell>,
    zerowidth: Vec<char>,
    uris: Vec<String>,
}

impl CellSnapshotArena {
    fn with_capacity(cell_cap: usize) -> Self {
        Self {
            cells: Vec::with_capacity(cell_cap),
            zerowidth: Vec::new(),
            uris: Vec::new(),
        }
    }

    fn push(&mut self, row: usize, cell: CellView<'_>) {
        let zw_start = self.zerowidth.len() as u32;
        let zw_len = u16::try_from(cell.zerowidth.len()).unwrap_or(u16::MAX);
        if zw_len > 0 {
            self.zerowidth
                .extend_from_slice(&cell.zerowidth[..usize::from(zw_len)]);
        }
        let uri_idx = match cell.hyperlink_uri {
            None => NO_URI_IDX,
            Some(uri) => {
                // Contiguous hyperlink runs match `uris.last()` in O(1) without extra allocations.
                if let Some(last) = self.uris.last() {
                    if last == uri {
                        (self.uris.len() - 1) as u32
                    } else if let Some(pos) = self.uris.iter().position(|u| u == uri) {
                        pos as u32
                    } else {
                        let idx = self.uris.len() as u32;
                        self.uris.push(uri.to_owned());
                        idx
                    }
                } else {
                    self.uris.push(uri.to_owned());
                    0
                }
            }
        };
        self.cells.push(CompactCell {
            row,
            col: cell.col,
            ch: cell.ch,
            width: cell.width,
            zw_start,
            zw_len,
            attrs: cell.attrs,
            uri_idx,
        });
    }

    fn view<'a>(&'a self, cell: &CompactCell) -> CellView<'a> {
        let zw_start = cell.zw_start as usize;
        let zw_end = zw_start.saturating_add(usize::from(cell.zw_len));
        let zerowidth = self.zerowidth.get(zw_start..zw_end).unwrap_or(&[]);
        let hyperlink_uri = if cell.uri_idx == NO_URI_IDX {
            None
        } else {
            self.uris.get(cell.uri_idx as usize).map(String::as_str)
        };
        CellView {
            col: cell.col,
            ch: cell.ch,
            width: cell.width,
            zerowidth,
            attrs: cell.attrs,
            resolved_fg: None,
            resolved_bg: None,
            hyperlink_uri,
            selected: false,
        }
    }
}

/// Summary of metadata fields that changed during [`SharedGhosttyVt::sync_metadata`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VtMetaChanges {
    pub title_or_status_changed: bool,
    pub cwd_changed: bool,
}

#[derive(Debug, Clone, Default)]
struct VtMetaCache {
    title: Option<String>,
    cwd: Option<String>,
    cwd_host: String,
    last_program_status: Option<ProgramStatus>,
    last_session_resume: Option<SessionResume>,
    image_placements: Vec<TerminalImagePlacement>,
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
        let next_imgs = vt.image_placements();
        if self.image_placements.as_slice() != next_imgs {
            self.image_placements.clear();
            self.image_placements.extend_from_slice(next_imgs);
        }
        changes
    }
}

/// [`TerminalVt`] facade over `Arc<SessionSlot>` allowing a [`PtyWorkerPool`] shard thread and
/// Thread 1's [`crate::terminal_surface::OwOMetalSurface`] to share a single [`GhosttyVt`]
/// directly with zero shadow grid.
#[derive(Debug)]
pub struct SharedGhosttyVt {
    slot: Arc<SessionSlot>,
    meta: VtMetaCache,
}

impl SharedGhosttyVt {
    /// Creates an infallible default `80x24` shared VT slot.
    #[must_use]
    pub fn default_80x24() -> Self {
        Self::from_slot(SessionSlot::new(GhosttyVt::default_80x24(), true))
    }

    /// Creates a new `cols x rows` shared VT slot.
    pub fn new(cols: u16, rows: u16) -> Result<Self, TerminalError> {
        Ok(Self::from_slot(SessionSlot::new(
            GhosttyVt::new(cols, rows)?,
            true,
        )))
    }

    /// Wraps an existing `Arc<SessionSlot>`.
    #[must_use]
    pub fn from_slot(slot: Arc<SessionSlot>) -> Self {
        let mut meta = VtMetaCache::default();
        {
            let vt = lock_unpoisoned(&slot.vt);
            let _ = meta.sync_from_vt(&vt);
        }
        Self { slot, meta }
    }

    /// Returns the underlying `Arc<SessionSlot>` shared with the PTY worker shard.
    #[must_use]
    pub const fn slot(&self) -> &Arc<SessionSlot> {
        &self.slot
    }

    /// Refreshes cached borrowed metadata (`title`, `cwd`, `ProgramStatus`, `SessionResume`,
    /// Kitty placements) from the inner `GhosttyVt`, returning which fields changed so overflow
    /// in `MAX_SLOT_EVENTS` can never silently drop title/CWD dirty flags.
    pub(crate) fn sync_metadata(&mut self) -> VtMetaChanges {
        let vt = lock_unpoisoned(&self.slot.vt);
        self.meta.sync_from_vt(&vt)
    }
}

impl TerminalVt for SharedGhosttyVt {
    fn cols(&self) -> u16 {
        lock_unpoisoned(&self.slot.vt).cols()
    }

    fn rows(&self) -> u16 {
        lock_unpoisoned(&self.slot.vt).rows()
    }

    fn generation(&self) -> u64 {
        lock_unpoisoned(&self.slot.vt).generation()
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalError> {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.resize(cols, rows)?;
        let _ = self.meta.sync_from_vt(&vt);
        Ok(())
    }

    fn feed_bytes(&mut self, data: &[u8], mode: FeedMode, out_events: &mut Vec<VtEvent>) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.feed_bytes(data, mode, out_events);
        let _ = self.meta.sync_from_vt(&vt);
    }

    fn modes(&self) -> TermModes {
        lock_unpoisoned(&self.slot.vt).modes()
    }

    fn cursor(&self) -> CursorState {
        lock_unpoisoned(&self.slot.vt).cursor()
    }

    fn scroll_offset(&self) -> usize {
        lock_unpoisoned(&self.slot.vt).scroll_offset()
    }

    fn scrollback_len(&self) -> usize {
        lock_unpoisoned(&self.slot.vt).scrollback_len()
    }

    fn scrollback_bytes(&self) -> usize {
        lock_unpoisoned(&self.slot.vt).scrollback_bytes()
    }

    fn scroll_region(&self) -> (u16, u16) {
        lock_unpoisoned(&self.slot.vt).scroll_region()
    }

    fn scroll_lines(&mut self, delta: isize) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.scroll_lines(delta);
        let _ = self.meta.sync_from_vt(&vt);
    }

    fn scroll_to_bottom(&mut self) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.scroll_to_bottom();
        let _ = self.meta.sync_from_vt(&vt);
    }

    fn clear_scrollback(&mut self) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.clear_scrollback();
        let _ = self.meta.sync_from_vt(&vt);
    }

    fn is_synchronized_update_active(&self) -> bool {
        lock_unpoisoned(&self.slot.vt).is_synchronized_update_active()
    }

    fn flush_expired_sync_update(&mut self, out_events: &mut Vec<VtEvent>) -> bool {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        let flushed = vt.flush_expired_sync_update(out_events);
        if flushed {
            let _ = self.meta.sync_from_vt(&vt);
        }
        flushed
    }

    fn force_flush_sync_update(&mut self, out_events: &mut Vec<VtEvent>) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.force_flush_sync_update(out_events);
        let _ = self.meta.sync_from_vt(&vt);
    }

    fn set_palette(&mut self, palette: VtPaletteRgb) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.set_palette(palette);
    }

    fn palette(&self) -> VtPaletteRgb {
        lock_unpoisoned(&self.slot.vt).palette()
    }

    fn title(&self) -> Option<&str> {
        self.meta.title.as_deref()
    }

    fn cwd(&self) -> Option<&str> {
        self.meta.cwd.as_deref()
    }

    fn cwd_host(&self) -> &str {
        &self.meta.cwd_host
    }

    fn osc_agent_signal(&self) -> Option<AgentActivitySignal> {
        lock_unpoisoned(&self.slot.vt).osc_agent_signal()
    }

    fn last_program_status(&self) -> Option<&ProgramStatus> {
        self.meta.last_program_status.as_ref()
    }

    fn last_progress(&self) -> Option<ProgressReport> {
        lock_unpoisoned(&self.slot.vt).last_progress()
    }

    fn last_session_resume(&self) -> Option<&SessionResume> {
        self.meta.last_session_resume.as_ref()
    }

    fn bell_count(&self) -> u64 {
        lock_unpoisoned(&self.slot.vt).bell_count()
    }

    fn take_damage(&mut self) -> VtDamage {
        lock_unpoisoned(&self.slot.vt).take_damage()
    }

    fn visit_visible_row(&self, vis_row: usize, f: &mut dyn FnMut(CellView<'_>)) {
        // Snapshot under lock and invoke `f` after unlocking so re-entrant callbacks
        // (e.g. `hovered_link_span_in_vt` calling `hyperlink_at_abs`) can never self-deadlock.
        let arena = {
            let vt = lock_unpoisoned(&self.slot.vt);
            let mut arena = CellSnapshotArena::with_capacity(usize::from(vt.cols()));
            vt.visit_visible_row(vis_row, &mut |cell| arena.push(vis_row, cell));
            arena
        };
        for cell in &arena.cells {
            f(arena.view(cell));
        }
    }

    fn visit_visible_rows(&self, f: &mut dyn FnMut(usize, CellView<'_>)) {
        let arena = {
            let vt = lock_unpoisoned(&self.slot.vt);
            let cap = usize::from(vt.rows()).saturating_mul(usize::from(vt.cols()));
            let mut arena = CellSnapshotArena::with_capacity(cap);
            vt.visit_visible_rows(&mut |row, cell| arena.push(row, cell));
            arena
        };
        for cell in &arena.cells {
            f(cell.row, arena.view(cell));
        }
    }

    fn visit_abs_row(&self, abs_row: usize, f: &mut dyn FnMut(CellView<'_>)) -> bool {
        let (found, arena) = {
            let vt = lock_unpoisoned(&self.slot.vt);
            let mut arena = CellSnapshotArena::with_capacity(usize::from(vt.cols()));
            let ok = vt.visit_abs_row(abs_row, &mut |cell| arena.push(abs_row, cell));
            (ok, arena)
        };
        if found {
            for cell in &arena.cells {
                f(arena.view(cell));
            }
        }
        found
    }

    fn visible_row_to_abs(&self, vis_row: usize) -> Option<usize> {
        lock_unpoisoned(&self.slot.vt).visible_row_to_abs(vis_row)
    }

    fn total_row_count(&self) -> usize {
        lock_unpoisoned(&self.slot.vt).total_row_count()
    }

    fn hyperlink_at_abs(&self, abs_row: usize, col: usize) -> Option<HyperlinkTarget> {
        lock_unpoisoned(&self.slot.vt).hyperlink_at_abs(abs_row, col)
    }

    fn recent_scrollback_tail(&self, max_lines: usize) -> Vec<String> {
        lock_unpoisoned(&self.slot.vt).recent_scrollback_tail(max_lines)
    }

    fn line_text(&self, row: u16) -> Option<String> {
        lock_unpoisoned(&self.slot.vt).line_text(row)
    }

    fn visible_lines(&self) -> Vec<String> {
        lock_unpoisoned(&self.slot.vt).visible_lines()
    }

    fn word_span_at(&self, abs_row: usize, col: u16) -> Option<(u16, u16)> {
        lock_unpoisoned(&self.slot.vt).word_span_at(abs_row, col)
    }

    fn logical_line_span_at(&self, abs_row: usize) -> Option<((usize, u16), (usize, u16))> {
        lock_unpoisoned(&self.slot.vt).logical_line_span_at(abs_row)
    }

    fn extract_selection_text(
        &self,
        start: (usize, u16),
        end: (usize, u16),
        rectangle: bool,
    ) -> Option<String> {
        lock_unpoisoned(&self.slot.vt).extract_selection_text(start, end, rectangle)
    }

    fn search_matches(
        &mut self,
        query: &str,
        max_matches: usize,
    ) -> Option<Vec<(usize, u16, u16)>> {
        lock_unpoisoned(&self.slot.vt).search_matches(query, max_matches)
    }

    fn row_semantic_prompt_at_abs(&self, abs_row: usize) -> RowSemanticPrompt {
        lock_unpoisoned(&self.slot.vt).row_semantic_prompt_at_abs(abs_row)
    }

    fn scroll_prompts(&mut self, delta: isize) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.scroll_prompts(delta);
        let _ = self.meta.sync_from_vt(&vt);
    }

    fn command_output_span_at(&self, abs_row: usize) -> Option<CommandOutputSpan> {
        lock_unpoisoned(&self.slot.vt).command_output_span_at(abs_row)
    }

    fn latest_command_output_span(&self, max_row: usize) -> Option<CommandOutputSpan> {
        lock_unpoisoned(&self.slot.vt).latest_command_output_span(max_row)
    }

    fn image_placements(&self) -> &[TerminalImagePlacement] {
        &self.meta.image_placements
    }

    fn set_cell_pixel_size(&mut self, cell_width_px: u32, cell_height_px: u32) {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        vt.set_cell_pixel_size(cell_width_px, cell_height_px);
        let _ = self.meta.sync_from_vt(&vt);
    }

    fn tick_kitty_animations(&mut self, now_ms: u64) -> Option<u64> {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        let next = vt.tick_kitty_animations(now_ms);
        let _ = self.meta.sync_from_vt(&vt);
        next
    }

    fn with_coherent_mut<R>(&mut self, f: &mut dyn FnMut(&mut dyn TerminalVt) -> R) -> R {
        let mut vt = lock_unpoisoned(&self.slot.vt);
        let _ = self.meta.sync_from_vt(&vt);
        f(&mut *vt)
    }
}

enum ShardCmd {
    Attach {
        token: usize,
        slot: Arc<SessionSlot>,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_outbound: Vec<u8>,
    },
    Write {
        token: usize,
        data: Vec<u8>,
    },
    Detach {
        token: usize,
    },
}

struct ShardHandle {
    cmd_tx: Mutex<Option<mpsc::Sender<ShardCmd>>>,
    waker: FdPollerWaker,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ShardHandle {
    fn send(&self, cmd: ShardCmd) -> Result<(), TerminalError> {
        {
            let guard = lock_unpoisoned(&self.cmd_tx);
            let Some(ref tx) = *guard else {
                return Err(TerminalError::NotAttached);
            };
            tx.send(cmd).map_err(|_| TerminalError::NotAttached)?;
        }
        let _ = self.waker.wake();
        Ok(())
    }

    fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        *lock_unpoisoned(&self.cmd_tx) = None;
        let _ = self.waker.wake();
    }
}

impl Drop for ShardHandle {
    fn drop(&mut self) {
        self.signal_shutdown();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Owned attachment handle for a session multiplexed on [`PtyWorkerPool`].
///
/// Detaches cleanly from the owning shard on [`Self::detach`] or [`Drop`].
pub struct PtyPoolHandle {
    pool: Arc<PtyWorkerPool>,
    shard_idx: usize,
    token: usize,
    slot: Arc<SessionSlot>,
    detached: AtomicBool,
}

impl std::fmt::Debug for PtyPoolHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtyPoolHandle")
            .field("shard_idx", &self.shard_idx)
            .field("token", &self.token)
            .field("detached", &self.detached.load(Ordering::Relaxed))
            .finish()
    }
}

impl PtyPoolHandle {
    /// Enqueues outbound PTY bytes for non-blocking delivery on the owning shard.
    pub fn send_outbound(&self, bytes: &[u8]) -> Result<usize, TerminalError> {
        if self.detached.load(Ordering::Acquire) || !self.slot.is_attached() {
            return Err(TerminalError::NotAttached);
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        self.slot
            .pending_outbound_bytes
            .fetch_add(bytes.len(), Ordering::AcqRel);
        if let Err(err) = self.pool.shards[self.shard_idx].send(ShardCmd::Write {
            token: self.token,
            data: bytes.to_vec(),
        }) {
            sub_clamped(&self.slot.pending_outbound_bytes, bytes.len());
            return Err(err);
        }
        Ok(bytes.len())
    }

    /// Detaches the session from its owning shard (idempotent).
    pub fn detach(&self) {
        if !self.detached.swap(true, Ordering::AcqRel) {
            self.slot.attached.store(false, Ordering::Release);
            self.slot.attached_fd.store(-1, Ordering::Release);
            self.slot.set_link_state(SessionLinkState::Disconnected);
            self.slot.pending_outbound_bytes.store(0, Ordering::Release);
            let _ = self.pool.shards[self.shard_idx].send(ShardCmd::Detach { token: self.token });
        }
    }
}

impl Drop for PtyPoolHandle {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Fixed-size sharded `QOS_CLASS_USER_INTERACTIVE` PTY worker pool (`#463`).
///
/// Spawns `N = min(available_parallelism, 8)` shard threads, each running a persistent
/// `FdPoller` (`kqueue` `EVFILT_READ` + `EVFILT_USER` + on-demand `EVFILT_WRITE` / `EVFILT_TIMER`).
pub struct PtyWorkerPool {
    shards: Vec<ShardHandle>,
    next_token: AtomicUsize,
    attached_count: Arc<AtomicUsize>,
    paused: Arc<AtomicBool>,
    wake_deferred: Arc<AtomicBool>,
    on_active_ready: PtyWakeCallback,
}

impl std::fmt::Debug for PtyWorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtyWorkerPool")
            .field("shards", &self.shards.len())
            .field("attached_count", &self.attached_count.load(Ordering::Relaxed))
            .field("paused", &self.paused.load(Ordering::Relaxed))
            .finish()
    }
}

impl PtyWorkerPool {
    /// Returns the default shard count: `min(available_parallelism(), 8)` (clamped `>= 1`).
    #[must_use]
    pub fn default_shard_count() -> usize {
        thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(1, PTY_POOL_MAX_SHARDS)
    }

    /// Creates a new `PtyWorkerPool` with `shard_count.clamp(1, 8)` `UserInteractive` shards.
    pub fn new(
        shard_count: usize,
        on_active_ready: PtyWakeCallback,
    ) -> Result<Arc<Self>, TerminalError> {
        let count = shard_count.clamp(1, PTY_POOL_MAX_SHARDS);
        let attached_count = Arc::new(AtomicUsize::new(0));
        let paused = Arc::new(AtomicBool::new(false));
        let wake_deferred = Arc::new(AtomicBool::new(false));
        let mut shards = Vec::with_capacity(count);
        for idx in 0..count {
            let poller = FdPoller::new()
                .map_err(|err| TerminalError::Io(io::Error::other(err.to_string())))?;
            let waker = poller.waker();
            let (cmd_tx, cmd_rx) = mpsc::channel::<ShardCmd>();
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_clone = Arc::clone(&shutdown);
            let attached_clone = Arc::clone(&attached_count);
            let paused_clone = Arc::clone(&paused);
            let deferred_clone = Arc::clone(&wake_deferred);
            let wake_cb = Arc::clone(&on_active_ready);
            let join = thread::Builder::new()
                .name(format!("mux-pty-{idx}"))
                .spawn(move || {
                    if let Err(err) = set_current_thread_qos(ThreadQos::UserInteractive) {
                        eprintln!(
                            "owo-mux: failed to set UserInteractive QoS on mux-pty-{idx}: {err}"
                        );
                    }
                    run_pty_shard(
                        poller,
                        cmd_rx,
                        shutdown_clone,
                        attached_clone,
                        paused_clone,
                        deferred_clone,
                        wake_cb,
                    );
                })
                .map_err(TerminalError::Io)?;
            shards.push(ShardHandle {
                cmd_tx: Mutex::new(Some(cmd_tx)),
                waker,
                shutdown,
                join: Some(join),
            });
        }
        Ok(Arc::new(Self {
            shards,
            next_token: AtomicUsize::new(1),
            attached_count,
            paused,
            wake_deferred,
            on_active_ready,
        }))
    }

    /// Creates a new `PtyWorkerPool` using [`Self::default_shard_count`].
    pub fn with_default_shards(on_active_ready: PtyWakeCallback) -> Result<Arc<Self>, TerminalError> {
        Self::new(Self::default_shard_count(), on_active_ready)
    }

    /// Number of `UserInteractive` shard threads in this pool.
    #[must_use]
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// Returns `true` while at least one PTY stream is currently registered on a shard.
    #[must_use]
    pub fn has_attached_sessions(&self) -> bool {
        self.attached_count.load(Ordering::Acquire) > 0
    }

    /// Pauses or resumes main-queue wakeups (e.g. during window occlusion).
    ///
    /// While paused, shards still drain PTY sockets so `owo-ptyd` never stalls on write timeouts.
    /// Uses `SeqCst` ordering paired with `notify_active_or_defer` so ARM64 Store-Load reordering
    /// can never lose an occlusion-resume wakeup.
    pub fn set_paused(&self, paused: bool) {
        let was_paused = self.paused.swap(paused, Ordering::SeqCst);
        if was_paused && !paused && self.wake_deferred.swap(false, Ordering::SeqCst) {
            (self.on_active_ready)();
        }
    }

    /// Attaches `stream` + `decoder` to `slot` on shard `fnv1a(session_id) % N`.
    ///
    /// Any `initial_bytes` are decoded synchronously into `slot.vt` before registering `stream`
    /// with the shard so stream ordering is strictly preserved and invalid `OWOR` headers fail
    /// closed immediately.
    pub fn attach_session(
        self: &Arc<Self>,
        session_id: &str,
        slot: Arc<SessionSlot>,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
        is_active: bool,
    ) -> Result<PtyPoolHandle, TerminalError> {
        self.attach_session_with_initial(
            session_id,
            slot,
            stream,
            decoder,
            initial_bytes,
            false,
            is_active,
        )
    }

    /// Attaches `stream` + `decoder`, feeding `initial_bytes` either through `decoder` (when
    /// `initial_is_raw_replay == false`) or directly in `FeedMode::Replay` (for legacy unframed
    /// replay payloads) atomically before the shard begins reading `stream`.
    #[allow(clippy::too_many_arguments)]
    pub fn attach_session_with_initial(
        self: &Arc<Self>,
        session_id: &str,
        slot: Arc<SessionSlot>,
        stream: UnixStream,
        mut decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
        initial_is_raw_replay: bool,
        is_active: bool,
    ) -> Result<PtyPoolHandle, TerminalError> {
        let initial_outbound = self.attach_session_with_replay_mode(
            session_id,
            Arc::clone(&slot),
            &stream,
            &mut decoder,
            initial_bytes,
            initial_is_raw_replay,
            is_active,
        )?;
        self.finish_attach(
            session_id,
            slot,
            stream,
            decoder,
            initial_outbound,
            is_active,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_session_with_replay_mode(
        &self,
        _session_id: &str,
        slot: Arc<SessionSlot>,
        stream: &UnixStream,
        decoder: &mut ReplayFrameDecoder,
        initial_bytes: &[u8],
        initial_is_raw_replay: bool,
        _is_active: bool,
    ) -> Result<Vec<u8>, TerminalError> {
        stream.set_nonblocking(true)?;
        let mut initial_outbound = Vec::new();
        if !initial_bytes.is_empty() {
            let mut batch_events = Vec::new();
            {
                let mut vt = lock_unpoisoned(&slot.vt);
                if initial_is_raw_replay {
                    vt.feed_bytes(initial_bytes, FeedMode::Replay, &mut batch_events);
                } else {
                    decoder.feed(initial_bytes, &mut |mode, chunk| {
                        vt.feed_bytes(chunk, mode, &mut batch_events);
                    })?;
                }
            }
            let mut forwarded = Vec::new();
            for ev in batch_events {
                match ev {
                    VtEvent::PtyWrite(bytes) => {
                        if initial_outbound.len().saturating_add(bytes.len())
                            <= MAX_SHARD_PTY_REPLY_BYTES
                        {
                            initial_outbound.extend_from_slice(&bytes);
                        }
                    }
                    other => forwarded.push(other),
                }
            }
            if !forwarded.is_empty() {
                let _ = slot.push_events(forwarded);
            }
        }
        Ok(initial_outbound)
    }

    fn finish_attach(
        self: &Arc<Self>,
        session_id: &str,
        slot: Arc<SessionSlot>,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_outbound: Vec<u8>,
        is_active: bool,
    ) -> Result<PtyPoolHandle, TerminalError> {
        let shard_idx = shard_index_for_session(session_id, self.shards.len());
        let token = alloc_slot_token(&self.next_token);
        let raw_fd = stream.as_raw_fd();

        slot.is_active.store(is_active, Ordering::Release);
        slot.attached.store(true, Ordering::Release);
        slot.attached_fd.store(raw_fd, Ordering::Release);
        slot.set_link_state(SessionLinkState::Connected);
        slot.pending_outbound_bytes
            .store(initial_outbound.len(), Ordering::Release);
        slot.shard_idx.store(shard_idx, Ordering::Release);
        slot.clear_error();

        self.attached_count.fetch_add(1, Ordering::AcqRel);
        if let Err(err) = self.shards[shard_idx].send(ShardCmd::Attach {
            token,
            slot: Arc::clone(&slot),
            stream,
            decoder,
            initial_outbound,
        }) {
            sub_clamped(&self.attached_count, 1);
            slot.attached.store(false, Ordering::Release);
            slot.attached_fd.store(-1, Ordering::Release);
            slot.set_link_state(SessionLinkState::Disconnected);
            slot.pending_outbound_bytes.store(0, Ordering::Release);
            return Err(err);
        }

        Ok(PtyPoolHandle {
            pool: Arc::clone(self),
            shard_idx,
            token,
            slot,
            detached: AtomicBool::new(false),
        })
    }
}

impl Drop for PtyWorkerPool {
    fn drop(&mut self) {
        for shard in &self.shards {
            shard.signal_shutdown();
        }
    }
}

fn alloc_slot_token(next_token: &AtomicUsize) -> usize {
    loop {
        let raw = next_token.fetch_add(1, Ordering::Relaxed);
        let token = raw & !TIMER_TOKEN_BIT;
        if token != 0 {
            return token;
        }
    }
}

struct ShardSession {
    slot: Arc<SessionSlot>,
    transport: PtyTransport,
    decoder: ReplayFrameDecoder,
    fd: RawFd,
    interest: PollInterest,
    sync_timer_armed: bool,
    counted_attached: bool,
}

const fn timer_token_for(token: usize) -> usize {
    TIMER_TOKEN_BIT | (token & !TIMER_TOKEN_BIT)
}

fn notify_active_or_defer(
    paused: &AtomicBool,
    wake_deferred: &AtomicBool,
    on_active_ready: &PtyWakeCallback,
) {
    if paused.load(Ordering::SeqCst) {
        wake_deferred.store(true, Ordering::SeqCst);
        // Re-check `paused` after storing `wake_deferred` to close the ARM64 Store-Load race
        // with `set_paused(false)`.
        if !paused.load(Ordering::SeqCst) && wake_deferred.swap(false, Ordering::SeqCst) {
            on_active_ready();
        }
    } else {
        on_active_ready();
    }
}

fn detach_shard_session(
    token: usize,
    sess: &mut ShardSession,
    poller: &mut FdPoller,
    attached_count: &AtomicUsize,
) {
    if sess.sync_timer_armed {
        let _ = poller.disarm_timer(timer_token_for(token));
        sess.sync_timer_armed = false;
    }
    let _ = poller.deregister(sess.fd);
    sess.transport.detach();
    sess.slot.attached.store(false, Ordering::Release);
    sess.slot.attached_fd.store(-1, Ordering::Release);
    sess.slot.set_link_state(SessionLinkState::Disconnected);
    sess.slot.pending_outbound_bytes.store(0, Ordering::Release);
    if sess.counted_attached {
        sess.counted_attached = false;
        sub_clamped(attached_count, 1);
    }
}

impl ShardSession {
    fn sync_poll_interest(&mut self, token: usize, poller: &mut FdPoller) {
        let desired = if self.transport.pending_outbound_len() > 0 {
            PollInterest::ReadWrite
        } else {
            PollInterest::Readable
        };
        if desired != self.interest && poller.modify(self.fd, token, desired).is_ok() {
            self.interest = desired;
        }
    }

    fn sync_watchdog_timer(
        &mut self,
        token: usize,
        remaining_ms: Option<u64>,
        force_rearm: bool,
        poller: &mut FdPoller,
    ) {
        let timer_token = timer_token_for(token);
        match remaining_ms {
            Some(ms) if force_rearm || !self.sync_timer_armed => {
                if poller
                    .arm_timer(timer_token, Duration::from_millis(ms.max(MIN_SYNC_TIMER_MS)))
                    .is_ok()
                {
                    self.sync_timer_armed = true;
                }
            }
            Some(_) => {}
            None if self.sync_timer_armed => {
                let _ = poller.disarm_timer(timer_token);
                self.sync_timer_armed = false;
            }
            None => {}
        }
    }
}

fn dispatch_vt_events(sess: &mut ShardSession, vt_events: &mut Vec<VtEvent>) {
    if vt_events.is_empty() {
        return;
    }
    let mut forwarded = Vec::new();
    for ev in vt_events.drain(..) {
        match ev {
            VtEvent::PtyWrite(bytes) => {
                if sess
                    .transport
                    .pending_outbound_len()
                    .saturating_add(bytes.len())
                    <= MAX_SHARD_PTY_REPLY_BYTES
                {
                    sess.transport.enqueue_outbound(&bytes);
                    sess.slot
                        .pending_outbound_bytes
                        .fetch_add(bytes.len(), Ordering::AcqRel);
                }
            }
            other => forwarded.push(other),
        }
    }
    if !forwarded.is_empty() {
        let _ = sess.slot.push_events(forwarded);
    }
}

fn record_slot_output(
    slot: &SessionSlot,
    bytes: usize,
    sync_active: bool,
    paused: &AtomicBool,
    wake_deferred: &AtomicBool,
    on_active_ready: &PtyWakeCallback,
) {
    if bytes == 0 {
        return;
    }
    if slot.is_active() {
        slot.pending_active_bytes.fetch_add(bytes, Ordering::AcqRel);
        if !sync_active {
            slot.active_dirty.store(true, Ordering::SeqCst);
            notify_active_or_defer(paused, wake_deferred, on_active_ready);
        }
    } else {
        slot.pending_bg_bytes.fetch_add(bytes, Ordering::AcqRel);
        slot.bg_gen.fetch_add(1, Ordering::AcqRel);
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_disconnected_session(
    sess: &mut ShardSession,
    token: usize,
    poller: &mut FdPoller,
    attached_count: &AtomicUsize,
    paused: &AtomicBool,
    wake_deferred: &AtomicBool,
    on_active_ready: &PtyWakeCallback,
    error_msg: Option<String>,
) {
    if let Some(msg) = error_msg {
        sess.slot.set_error(msg);
    }
    sess.slot.status_changed.store(true, Ordering::Release);
    detach_shard_session(token, sess, poller, attached_count);
    if sess.slot.is_active() {
        sess.slot.active_dirty.store(true, Ordering::SeqCst);
        notify_active_or_defer(paused, wake_deferred, on_active_ready);
    } else {
        sess.slot.bg_gen.fetch_add(1, Ordering::AcqRel);
    }
}

fn flush_shard_outbound(
    sess: &mut ShardSession,
    token: usize,
    poller: &mut FdPoller,
    attached_count: &AtomicUsize,
    paused: &AtomicBool,
    wake_deferred: &AtomicBool,
    on_active_ready: &PtyWakeCallback,
) -> bool {
    let flush_res = sess.transport.flush_outbound();
    if !sess.transport.is_attached() {
        // Immediately clean up `FdPoller`'s internal registration map before any other work.
        let _ = poller.deregister(sess.fd);
    }
    match flush_res {
        Ok(written) => {
            sub_clamped(&sess.slot.pending_outbound_bytes, written);
            if !sess.transport.is_attached() {
                finish_disconnected_session(
                    sess,
                    token,
                    poller,
                    attached_count,
                    paused,
                    wake_deferred,
                    on_active_ready,
                    None,
                );
                return false;
            }
            sess.sync_poll_interest(token, poller);
            true
        }
        Err(err) => {
            // Disconnect fail-closed on ANY non-WouldBlock/non-Interrupted write error so
            // level-triggered `EVFILT_WRITE` can never spin at 100% CPU on ESHUTDOWN/EIO.
            finish_disconnected_session(
                sess,
                token,
                poller,
                attached_count,
                paused,
                wake_deferred,
                on_active_ready,
                Some(err.to_string()),
            );
            false
        }
    }
}

fn run_pty_shard(
    mut poller: FdPoller,
    cmd_rx: mpsc::Receiver<ShardCmd>,
    shutdown: Arc<AtomicBool>,
    attached_count: Arc<AtomicUsize>,
    paused: Arc<AtomicBool>,
    wake_deferred: Arc<AtomicBool>,
    on_active_ready: PtyWakeCallback,
) {
    let worker_hash = current_thread_id_hash();
    let mut sessions: HashMap<usize, ShardSession> = HashMap::new();
    let mut poll_events: Vec<PollEvent> = Vec::with_capacity(64);
    let mut coalesced: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut vt_events: Vec<VtEvent> = Vec::with_capacity(16);

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ShardCmd::Attach {
                    token,
                    slot,
                    stream,
                    decoder,
                    initial_outbound,
                } => {
                    let mut transport = PtyTransport::new();
                    if let Err(err) = transport.attach(stream) {
                        slot.set_error(err.to_string());
                        slot.status_changed.store(true, Ordering::Release);
                        slot.attached.store(false, Ordering::Release);
                        slot.attached_fd.store(-1, Ordering::Release);
                        slot.set_link_state(SessionLinkState::Disconnected);
                        slot.pending_outbound_bytes.store(0, Ordering::Release);
                        sub_clamped(&attached_count, 1);
                        if slot.is_active() {
                            slot.active_dirty.store(true, Ordering::SeqCst);
                            notify_active_or_defer(&paused, &wake_deferred, &on_active_ready);
                        }
                        continue;
                    }
                    let Some(fd) = transport.attached_fd() else {
                        slot.status_changed.store(true, Ordering::Release);
                        slot.attached.store(false, Ordering::Release);
                        slot.attached_fd.store(-1, Ordering::Release);
                        slot.set_link_state(SessionLinkState::Disconnected);
                        slot.pending_outbound_bytes.store(0, Ordering::Release);
                        sub_clamped(&attached_count, 1);
                        continue;
                    };
                    if !initial_outbound.is_empty() {
                        transport.enqueue_outbound(&initial_outbound);
                    }
                    let mut sess = ShardSession {
                        slot,
                        transport,
                        decoder,
                        fd,
                        interest: PollInterest::Readable,
                        sync_timer_armed: false,
                        counted_attached: true,
                    };
                    let interest = if sess.transport.pending_outbound_len() > 0 {
                        PollInterest::ReadWrite
                    } else {
                        PollInterest::Readable
                    };
                    if let Err(err) = poller.register(fd, token, interest) {
                        finish_disconnected_session(
                            &mut sess,
                            token,
                            &mut poller,
                            &attached_count,
                            &paused,
                            &wake_deferred,
                            &on_active_ready,
                            Some(err.to_string()),
                        );
                        continue;
                    }
                    sess.interest = interest;
                    let remaining_ms = lock_unpoisoned(&sess.slot.vt).sync_update_remaining_ms();
                    sess.sync_watchdog_timer(token, remaining_ms, true, &mut poller);
                    if sess.transport.pending_outbound_len() > 0
                        && !flush_shard_outbound(
                            &mut sess,
                            token,
                            &mut poller,
                            &attached_count,
                            &paused,
                            &wake_deferred,
                            &on_active_ready,
                        )
                    {
                        continue;
                    }
                    sessions.insert(token, sess);
                }
                ShardCmd::Write { token, data } => {
                    let keep = if let Some(sess) = sessions.get_mut(&token) {
                        sess.transport.enqueue_outbound(&data);
                        flush_shard_outbound(
                            sess,
                            token,
                            &mut poller,
                            &attached_count,
                            &paused,
                            &wake_deferred,
                            &on_active_ready,
                        )
                    } else {
                        true
                    };
                    if !keep {
                        sessions.remove(&token);
                    }
                }
                ShardCmd::Detach { token } => {
                    if let Some(mut sess) = sessions.remove(&token) {
                        detach_shard_session(token, &mut sess, &mut poller, &attached_count);
                    }
                }
            }
        }

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        if poller.wait(&mut poll_events, None).is_err() {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
            continue;
        }

        for ev in poll_events.drain(..) {
            if ev.wake {
                continue;
            }
            if ev.timer {
                let token = ev.token & !TIMER_TOKEN_BIT;
                let keep = if let Some(sess) = sessions.get_mut(&token) {
                    sess.sync_timer_armed = false;
                    vt_events.clear();
                    let (flushed, remaining_ms) = {
                        let mut vt = lock_unpoisoned(&sess.slot.vt);
                        let flushed = vt.flush_expired_sync_update(&mut vt_events);
                        (flushed, vt.sync_update_remaining_ms())
                    };
                    dispatch_vt_events(sess, &mut vt_events);
                    sess.sync_watchdog_timer(token, remaining_ms, true, &mut poller);
                    if flushed {
                        sess.slot
                            .last_worker_thread_hash
                            .store(worker_hash, Ordering::Release);
                        record_slot_output(
                            &sess.slot,
                            1,
                            remaining_ms.is_some(),
                            &paused,
                            &wake_deferred,
                            &on_active_ready,
                        );
                    }
                    if sess.transport.pending_outbound_len() > 0 {
                        flush_shard_outbound(
                            sess,
                            token,
                            &mut poller,
                            &attached_count,
                            &paused,
                            &wake_deferred,
                            &on_active_ready,
                        )
                    } else {
                        true
                    }
                } else {
                    true
                };
                if !keep {
                    sessions.remove(&token);
                }
                continue;
            }

            let token = ev.token;
            let mut remove_session = false;
            if let Some(sess) = sessions.get_mut(&token) {
                if ev.readable || ev.hangup {
                    coalesced.clear();
                    let drain_res = sess
                        .transport
                        .drain_readable(&mut coalesced, PTY_MAX_POLL_READ_BYTES);
                    if !sess.transport.is_attached() {
                        // Clean up `FdPoller` immediately upon EOF/disconnect before VT parsing.
                        let _ = poller.deregister(sess.fd);
                    }
                    let total = coalesced.len();
                    vt_events.clear();
                    let mut decode_err: Option<TerminalError> = None;
                    let (flushed_sync, remaining_ms) = {
                        let mut vt = lock_unpoisoned(&sess.slot.vt);
                        if !coalesced.is_empty() {
                            if let Err(err) = sess.decoder.feed(&coalesced, &mut |mode, chunk| {
                                vt.feed_bytes(chunk, mode, &mut vt_events);
                            }) {
                                decode_err = Some(err);
                            }
                        }
                        let flushed = if decode_err.is_none() {
                            vt.flush_expired_sync_update(&mut vt_events)
                        } else {
                            false
                        };
                        (flushed, vt.sync_update_remaining_ms())
                    };

                    if let Some(err) = decode_err {
                        // Fail closed immediately without counting rejected OWOR header bytes or
                        // double-waking the main queue.
                        sess.decoder = ReplayFrameDecoder::Live;
                        finish_disconnected_session(
                            sess,
                            token,
                            &mut poller,
                            &attached_count,
                            &paused,
                            &wake_deferred,
                            &on_active_ready,
                            Some(err.to_string()),
                        );
                        remove_session = true;
                    } else {
                        if total > 0 || flushed_sync {
                            sess.slot
                                .total_parsed_bytes
                                .fetch_add(total as u64, Ordering::AcqRel);
                            sess.slot
                                .last_worker_thread_hash
                                .store(worker_hash, Ordering::Release);
                        }

                        dispatch_vt_events(sess, &mut vt_events);
                        let effective_bytes = total.max(usize::from(flushed_sync));
                        record_slot_output(
                            &sess.slot,
                            effective_bytes,
                            remaining_ms.is_some(),
                            &paused,
                            &wake_deferred,
                            &on_active_ready,
                        );
                        sess.sync_watchdog_timer(token, remaining_ms, false, &mut poller);

                        if let Err(err) = drain_res {
                            finish_disconnected_session(
                                sess,
                                token,
                                &mut poller,
                                &attached_count,
                                &paused,
                                &wake_deferred,
                                &on_active_ready,
                                Some(err.to_string()),
                            );
                            remove_session = true;
                        } else if !sess.transport.is_attached() {
                            finish_disconnected_session(
                                sess,
                                token,
                                &mut poller,
                                &attached_count,
                                &paused,
                                &wake_deferred,
                                &on_active_ready,
                                None,
                            );
                            remove_session = true;
                        }
                    }
                }

                if !remove_session
                    && (ev.writable || sess.transport.pending_outbound_len() > 0)
                    && !flush_shard_outbound(
                        sess,
                        token,
                        &mut poller,
                        &attached_count,
                        &paused,
                        &wake_deferred,
                        &on_active_ready,
                    )
                {
                    remove_session = true;
                }
            }
            if remove_session {
                sessions.remove(&token);
            }
        }
    }

    for (token, mut sess) in sessions {
        detach_shard_session(token, &mut sess, &mut poller, &attached_count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_shard_distribution_is_deterministic_and_in_bounds() {
        let idx1 = shard_index_for_session("sess-alpha-1", 8);
        let idx2 = shard_index_for_session("sess-alpha-1", 8);
        assert_eq!(idx1, idx2);
        assert!(idx1 < 8);
        assert_eq!(shard_index_for_session("any", 0), 0);
    }

    #[test]
    fn shared_vt_visitor_callbacks_are_reentrant_without_deadlock() -> Result<(), TerminalError> {
        let mut vt = SharedGhosttyVt::new(40, 4)?;
        let mut events = Vec::new();
        vt.feed_bytes(
            b"\x1b]8;;https://owo.dev\x07link\x1b]8;;\x07",
            FeedMode::Live,
            &mut events,
        );
        let mut saw_uri = false;
        vt.visit_visible_row(0, &mut |cell| {
            if cell.col == 0 {
                if let Some(abs) = vt.visible_row_to_abs(0) {
                    saw_uri |= vt.hyperlink_at_abs(abs, 0).is_some();
                }
            }
        });
        assert!(saw_uri);
        let mut saw_rows = false;
        vt.visit_visible_rows(&mut |row, cell| {
            if row == 0 && cell.col == 0 {
                saw_rows |= vt.cols() == 40;
            }
        });
        assert!(saw_rows);
        let abs0 = vt.visible_row_to_abs(0).unwrap_or(0);
        let mut saw_abs = false;
        assert!(vt.visit_abs_row(abs0, &mut |cell| {
            if cell.col == 0 {
                saw_abs |= vt.hyperlink_at_abs(abs0, 0).is_some();
            }
        }));
        assert!(saw_abs);
        Ok(())
    }

    #[test]
    fn sub_clamped_never_underflows() {
        let count = AtomicUsize::new(5);
        sub_clamped(&count, 3);
        assert_eq!(count.load(Ordering::Acquire), 2);
        sub_clamped(&count, 100);
        assert_eq!(count.load(Ordering::Acquire), 0);
    }
}
