//! Unified full-duplex control-plane daemon host for sync Rust products.
//!
//! Consolidates `hello` + cold `launchd` peer re-verification, `SyncCursor` epoch/seq tracking,
//! full-duplex odd-ID outbound RPC correlation interleaved with inbound `Req`/`Notify`/`Ping`,
//! `SCM_RIGHTS` `stream.open` framing boundary safety, `hub.draining` / `lifecycle.quit` handling,
//! and zero-wakeup `FdPoller` (`kqueue` / `poll(2)`) reactor loops behind one deep module.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::client::{CtlClient, DaemonSession, SyncCursor, SyncStep};
use crate::clock::UptimeClock;
use crate::codec::{read_frame, write_frame};
use crate::error::{CtlError, ErrorCode, ErrorObject};
use crate::io_poll::{FdPoller, FdPollerWaker, PollEvent, drain_wake_fd};
use crate::model::{
    Envelope, EventSubscribeParams, EventSubscribeResult, HelloParams, HelloResult, RegisterParams,
    RegisterResult, StateEntry, StateWatchParams, StateWatchResult, StreamOpenNotify,
};
use crate::operate::{ConfigApplyTracker, ForwardedServiceCall, IdempotencyTable};
use crate::peer::PeerAuthPolicy;
use crate::reconnect::{SessionExit, parse_hub_draining_reconnect_ms};
use crate::stream::{StreamFdKind, StreamTransport, drain_stream_fd, recv_stream_fd};
use crate::{MAX_FRAME_BYTES, MAX_INFLIGHT_REQUESTS};

/// Pre-received `SCM_RIGHTS` stream handoff captured on `stream.open` (during either an
/// interleaved outbound [`DaemonHost::call`] or an idle [`DaemonHost::next_event`]), preserving
/// the `u32 BE` framing boundary.
#[derive(Debug)]
pub struct PendingStreamOpen {
    /// Validated `stream.open` notification metadata.
    pub notify: StreamOpenNotify,
    /// Exact 4-byte big-endian `stream_id` tag received alongside the descriptor.
    pub tag: [u8; 4],
    /// Received `FD_CLOEXEC` file descriptor validated against the declared [`StreamFdKind`].
    pub fd: OwnedFd,
}

/// Resolves the expected `SCM_RIGHTS` [`StreamFdKind`] from a [`StreamOpenNotify`], returning
/// `None` for in-band streams that carry no ancillary file descriptor.
#[must_use]
pub const fn resolve_stream_fd_kind(notify: &StreamOpenNotify) -> Option<StreamFdKind> {
    if let Some(fd_kind) = notify.fd_kind {
        return Some(fd_kind);
    }
    match notify.transport {
        Some(StreamTransport::Shm) => Some(StreamFdKind::Shm),
        Some(StreamTransport::Fd) => Some(StreamFdKind::Socket),
        _ => None,
    }
}

/// Bounded cap on queued inbound frames/streams buffered while awaiting an outbound `call()` reply.
pub(crate) const MAX_PENDING_INBOUND_ITEMS: usize = 1_024;

/// FIFO item buffered while an outbound `call()` awaits its correlated reply, preserving exact
/// wire order between `Envelope` frames and pre-received `SCM_RIGHTS` `stream.open` handoffs.
#[derive(Debug)]
pub(crate) enum PendingHostItem {
    Frame(Envelope),
    StreamOpen(PendingStreamOpen),
}

/// Persistent control-plane state carried across `owod.sock` hub reconnects and `hub.draining`
/// handoffs by [`DaemonHost`], [`crate::ProductDaemonRunner`], and Tokio hosts/runners.
#[derive(Debug, Default)]
pub struct DaemonSessionState {
    /// Monotonic `(hub_epoch, last_seen_seq, resync_required)` transition cursor.
    pub cursor: SyncCursor,
    /// Owner-side bounded monotonic-TTL `service.call` idempotency table.
    pub idempotency: IdempotencyTable,
    /// Live `<service_id>.applied_config` revision and apply-error drift tracker.
    pub config_tracker: ConfigApplyTracker,
    /// Shared handle reused across async Tokio reconnects so live tasks holding
    /// `IdempotencyAbortGuard` always settle into the active table instead of an orphaned `Arc`.
    shared_idempotency: Option<Arc<Mutex<IdempotencyTable>>>,
}

impl DaemonSessionState {
    /// Creates fresh reconnect state with an empty cursor, default idempotency table, and clean
    /// config apply tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a persistent shared [`IdempotencyTable`] handle for async Tokio sessions, moving
    /// any pre-populated `self.idempotency` into the shared handle on first use.
    #[cfg(feature = "tokio")]
    pub(crate) fn shared_idempotency_handle(&mut self) -> Arc<Mutex<IdempotencyTable>> {
        if let Some(ref handle) = self.shared_idempotency {
            return Arc::clone(handle);
        }
        let handle = Arc::new(Mutex::new(std::mem::take(&mut self.idempotency)));
        self.shared_idempotency = Some(Arc::clone(&handle));
        handle
    }
}

/// Shared pure helpers for `state.publish` (`applied_config`), `state.watch`, `events.subscribe`,
/// and `config.get` resync so sync [`DaemonHost`] and async `TokioDaemonHost` share one protocol
/// implementation.
pub(crate) fn build_applied_config_publish_map(
    tracker: &ConfigApplyTracker,
    service_id: &str,
) -> Result<Map<String, Value>, CtlError> {
    let pub_params = tracker.state_publish_params(service_id)?;
    let val = serde_json::to_value(&pub_params)
        .map_err(|err| CtlError::InvalidFrame(format!("serialize state.publish: {err}")))?;
    let Value::Object(map) = val else {
        return Err(CtlError::InvalidFrame(
            "state.publish params did not serialize to object".into(),
        ));
    };
    Ok(map)
}

pub(crate) fn build_state_watch_map(
    service_id: Option<String>,
    key: Option<String>,
    host_id: Option<String>,
    hub_epoch: Option<u64>,
    since_seq: Option<u64>,
) -> Result<Map<String, Value>, CtlError> {
    let watch = StateWatchParams {
        service_id,
        key,
        host_id,
        hub_epoch: since_seq.and(hub_epoch),
        since_seq,
    };
    watch.validate()?;
    let val = serde_json::to_value(&watch)
        .map_err(|err| CtlError::InvalidFrame(format!("serialize state.watch: {err}")))?;
    let Value::Object(map) = val else {
        return Err(CtlError::InvalidFrame(
            "state.watch params did not serialize to object".into(),
        ));
    };
    Ok(map)
}

pub(crate) fn build_event_subscribe_map(
    cursor: &SyncCursor,
    hello_epoch: Option<u64>,
    topics: Vec<String>,
) -> Result<Map<String, Value>, CtlError> {
    let active_epoch = cursor.hub_epoch().or(hello_epoch);
    let since_seq = cursor.since_seq_for_epoch(active_epoch);
    let sub = EventSubscribeParams {
        topics,
        hub_epoch: since_seq.and(active_epoch),
        since_seq,
        extra: Map::new(),
    };
    sub.validate()?;
    let val = serde_json::to_value(&sub)
        .map_err(|err| CtlError::InvalidFrame(format!("serialize events.subscribe: {err}")))?;
    let Value::Object(map) = val else {
        return Err(CtlError::InvalidFrame(
            "events.subscribe params did not serialize to object".into(),
        ));
    };
    Ok(map)
}

/// Reduces an `events.subscribe` result against `cursor` while preserving any pre-existing
/// `cursor.needs_resync()` flag (e.g., from a `hello` `hub_epoch` rollover), since
/// `events.subscribe` does not itself fetch state or config snapshots.
pub(crate) fn apply_events_subscribe_result(
    cursor: &mut SyncCursor,
    hello_epoch: Option<u64>,
    raw: Map<String, Value>,
) -> Result<(EventSubscribeSyncOutcome, Vec<Envelope>), CtlError> {
    let prior_resync = cursor.needs_resync();
    let active_epoch = cursor.hub_epoch().or(hello_epoch);
    let wire_resync_required = raw
        .get("resync_required")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let replayed: Vec<Map<String, Value>> = raw
        .get("replayed_events")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| v.as_object().cloned()).collect())
        .unwrap_or_default();
    let parsed: EventSubscribeResult = serde_json::from_value(Value::Object(raw))
        .map_err(|err| CtlError::InvalidFrame(format!("invalid events.subscribe result: {err}")))?;
    let has_replayed = !replayed.is_empty();
    let mut queued = Vec::with_capacity(replayed.len());
    for mut ev in replayed {
        let ev_seq = ev.get("seq").and_then(Value::as_u64);
        let ev_ts = ev.get("ts_ms").and_then(Value::as_u64);
        if !ev.contains_key("hub_epoch")
            && let Some(ep) = parsed.hub_epoch.or(active_epoch)
        {
            ev.insert("hub_epoch".to_owned(), Value::from(ep));
        }
        queued.push(Envelope::Notify {
            method: "event.emit".to_owned(),
            seq: ev_seq,
            ts_ms: ev_ts,
            params: ev,
        });
    }
    let effective_resync = prior_resync || wire_resync_required;
    if effective_resync {
        cursor.mark_resync_required();
    } else if !has_replayed {
        cursor.observe_snapshot(parsed.hub_epoch.or(active_epoch), parsed.seq);
    }
    Ok((
        EventSubscribeSyncOutcome {
            result: parsed,
            resync_required: effective_resync,
        },
        queued,
    ))
}

pub(crate) fn extract_resync_config(
    cfg_res: &Map<String, Value>,
) -> (Option<Map<String, Value>>, Option<u64>) {
    let config_rev = cfg_res
        .get("config_rev")
        .and_then(Value::as_u64)
        .or_else(|| cfg_res.get("generation").and_then(Value::as_u64));
    let config = cfg_res.get("config").and_then(Value::as_object).cloned();
    (config, config_rev)
}

/// Extra read descriptor registered alongside the control socket in
/// [`DaemonHost::run_reactor_with_options`] and [`HostRpcSlot::run_reactor_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReactorFd {
    /// Open non-negative file descriptor registered for `PollInterest::Readable`.
    pub fd: RawFd,
    /// Caller-chosen token returned in [`ReactorStep::ExtraFd`].
    pub token: usize,
    /// When `true`, automatically drains pending bytes via [`crate::drain_wake_fd`] on readiness
    /// and deregisters on hangup (used for [`crate::WakePipe`] / [`crate::SignalWake`] FDs).
    pub drain_wake: bool,
}

/// Step delivered to [`DaemonHost::run_reactor_with_options`] and
/// [`HostRpcSlot::run_reactor_with_options`].
#[derive(Debug)]
pub enum ReactorStep {
    /// Called before parking on [`FdPoller`] to flush pending publishes, worker completions, or
    /// maintenance timers. Return [`StepAction::Wait`] with `None` for `0 Hz` idle blocking.
    Tick,
    /// Called for each inbound [`HostEvent`] received from `owod`.
    Event(HostEvent),
    /// Called when an extra registered [`ReactorFd`] reports readability or hangup.
    ExtraFd {
        /// Caller-chosen [`ReactorFd::token`].
        token: usize,
        /// Descriptor that became ready or hung up.
        fd: RawFd,
        /// Whether the descriptor is readable.
        readable: bool,
        /// Whether the peer closed or errored on the descriptor.
        hangup: bool,
    },
}

/// Configuration for [`DaemonHost::run_reactor_with_options`] and
/// [`HostRpcSlot::run_reactor_with_options`].
#[derive(Default)]
pub struct ReactorOptions<'a> {
    /// Optional primary wake descriptor (e.g., [`crate::SignalWake::read_fd`]) auto-drained on
    /// readiness and deregistered on hangup.
    pub wake_fd: Option<RawFd>,
    /// Additional read descriptors monitored in the same `kqueue`/`poll(2)` wait.
    pub extra_fds: &'a [ReactorFd],
    /// Optional live wakeup counter incremented after every [`FdPoller::wait`] return.
    pub wakeups_counter: Option<&'a AtomicU64>,
}

/// High-level inbound event surfaced by [`DaemonHost::next_event`].
#[derive(Debug)]
pub enum HostEvent {
    /// Inbound RPC request forwarded by `owod` (e.g., `service.call`).
    Request {
        id: u64,
        method: String,
        params: Map<String, Value>,
    },
    /// Inbound RPC response (`ResOk` or `ResErr`) for an async outbound [`DaemonHost::send_request`].
    Response(Envelope),
    /// Inbound notification evaluated against [`SyncCursor`].
    Notify {
        method: String,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        params: Map<String, Value>,
        sync: SyncStep,
    },
    /// Pre-received `SCM_RIGHTS` `stream.open` handoff captured during an interleaved outbound RPC.
    StreamOpen(PendingStreamOpen),
    /// Session lifecycle exit (`hub.draining`, `lifecycle.quit`, or clean peer close).
    Exit(SessionExit),
}

/// Step delivered to [`DaemonHost::run_reactor`]'s single handler callback.
#[derive(Debug)]
pub enum HostStep {
    /// Called before parking on [`FdPoller`] to flush pending publishes, worker completions, or
    /// maintenance timers. Return [`StepAction::Wait`] with `None` for `0 Hz` idle blocking.
    Tick,
    /// Called for each inbound [`HostEvent`] received from `owod`.
    Event(HostEvent),
}

/// Control decision returned from [`DaemonHost::run_reactor`]'s handler callback.
#[derive(Debug)]
pub enum StepAction {
    /// Continue immediately without changing wait timeout (used after handling an event).
    Continue,
    /// Park on [`FdPoller`] until an event fires or `timeout` elapses (`None` = `0 Hz` idle).
    Wait(Option<Duration>),
    /// Terminate the session cleanly with the given [`SessionExit`].
    Exit(SessionExit),
}

/// Outcome returned by [`DaemonHost::watch_state_with_cursor`].
#[derive(Debug, Clone)]
pub struct StateWatchSyncOutcome {
    /// Final validated `state.watch` response (full resync snapshot when `did_resync` is `true`).
    pub result: StateWatchResult,
    /// Whether `owod` reported `resync_required: true` on the initial incremental watch.
    pub resync_required: bool,
    /// Whether a full-snapshot `state.watch` (`since_seq: None`) ran to recover from a gap.
    pub did_resync: bool,
}

/// Outcome returned by [`DaemonHost::subscribe_events_with_cursor`].
#[derive(Debug, Clone)]
pub struct EventSubscribeSyncOutcome {
    /// Validated `events.subscribe` response from `owod`.
    pub result: EventSubscribeResult,
    /// Whether full state/config resync is required (either from a prior `hello` epoch rollover
    /// or `resync_required: true` on the subscribe response).
    pub resync_required: bool,
}

/// Full snapshot returned by [`DaemonHost::resync_state_and_config`] after a transition gap or
/// hub epoch rollover.
#[derive(Debug, Clone)]
pub struct ResyncSnapshot {
    /// Concatenated `StateEntry` snapshots returned by all requested `watch_filters`.
    pub state_entries: Vec<StateEntry>,
    /// Full config object returned by `config.get`, if present.
    pub config: Option<Map<String, Value>>,
    /// Authoritative configuration revision (`config_rev` or canonical `generation`), if present.
    pub config_rev: Option<u64>,
}

/// Outcome returned by [`DaemonHost::run_reactor`] and [`DaemonHost::run_reactor_with_options`].
#[derive(Debug)]
pub struct ReactorOutcome {
    /// Reason the reactor loop terminated.
    pub exit: SessionExit,
    /// Total number of `FdPoller::wait` returns observed during the session.
    pub wakeups: u64,
}

/// Full-duplex sync `owod.sock` control-plane session host.
///
/// Generic over `S: Read + Write` so Tier 1 tests can drive all correlation, `Ping`/`Pong`,
/// `hub.draining`, `lifecycle.quit`, `SyncCursor`, and `CONFLICT` scenarios over in-memory
/// duplex streams or `UnixStream::pair()` without filesystem socket setup.
pub struct DaemonHost<S = UnixStream> {
    stream: S,
    raw_fd: Option<RawFd>,
    hello: HelloResult,
    register: Option<RegisterResult>,
    cursor: SyncCursor,
    max_frame_bytes: usize,
    next_odd_id: u64,
    pending_items: VecDeque<PendingHostItem>,
    pending_req_count: usize,
    pending_exit: Option<SessionExit>,
    drain_unexpected_stream_fds: bool,
    idempotency: IdempotencyTable,
    config_tracker: ConfigApplyTracker,
    clock: UptimeClock,
}

impl DaemonHost<UnixStream> {
    /// Connects to `socket_path` with `policy`, executes `hello` (including cold `launchd`
    /// post-handshake re-verification), reconciles `cursor` against `hub_epoch`, and sets
    /// socket read/write timeouts.
    pub fn connect(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        let client = CtlClient::connect_with_policy(socket_path, timeout, policy)?;
        let mut host = Self::from_client(client, hello, cursor)?;
        host.raw_fd = Some(host.stream.as_raw_fd());
        host.stream
            .set_read_timeout(Some(timeout))
            .map_err(|err| CtlError::io("set_read_timeout", err))?;
        host.stream
            .set_write_timeout(Some(timeout))
            .map_err(|err| CtlError::io("set_write_timeout", err))?;
        Ok(host)
    }

    /// Connects, completes `hello`, and registers `register` (`service.register`) in one step.
    pub fn connect_and_register(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        register: &RegisterParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        register.validate()?;
        let mut host = Self::connect(socket_path, timeout, policy, hello, cursor)?;
        let _ = host.register(register)?;
        Ok(host)
    }

    /// Connects with `state.cursor` and restores `state.idempotency` and `state.config_tracker`
    /// only after `hello` succeeds, leaving `state` untouched if connect or handshake fails.
    pub fn connect_with_state(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        state: &mut DaemonSessionState,
    ) -> Result<Self, CtlError> {
        let mut host = Self::connect(socket_path, timeout, policy, hello, state.cursor.clone())?;
        host.restore_session_state(state);
        Ok(host)
    }

    /// Connects using `state`, runs post-`hello` initialization `init`, and unconditionally saves
    /// updated `SyncCursor`, `IdempotencyTable`, and `ConfigApplyTracker` back into `state` if
    /// `init` returns `Err`.
    pub fn connect_and_init_with_state<R, E>(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        state: &mut DaemonSessionState,
        init: impl FnOnce(&mut Self) -> Result<R, E>,
    ) -> Result<(Self, R), E>
    where
        E: From<CtlError>,
    {
        let mut host = Self::connect_with_state(socket_path, timeout, policy, hello, state)?;
        match init(&mut host) {
            Ok(extra) => Ok((host, extra)),
            Err(err) => {
                host.save_session_state(state);
                Err(err)
            }
        }
    }

    /// Attaches the underlying `UnixStream` file descriptor for `FdPoller` and `SCM_RIGHTS` handling
    /// when constructed from `UnixStream::pair()` via [`Self::from_client`].
    #[must_use]
    pub fn with_unix_fd(mut self) -> Self {
        self.raw_fd = Some(self.stream.as_raw_fd());
        self
    }
}

impl<S: Read + Write> DaemonHost<S> {
    /// Performs `hello` on an already-connected [`CtlClient`] and wraps it as a full-duplex
    /// [`DaemonHost`] preserving its odd request ID sequence.
    pub fn from_client(
        client: CtlClient<S>,
        hello: &HelloParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        let session = DaemonSession::handshake(client, hello, cursor)?;
        Ok(Self::from_session(session))
    }

    /// Promotes an existing [`DaemonSession`] into a full-duplex [`DaemonHost`].
    #[must_use]
    pub fn from_session(mut session: DaemonSession<S>) -> Self {
        let max_frame_bytes = (session.hello.max_frame_bytes as usize).min(MAX_FRAME_BYTES);
        let next_odd_id = session.client.next_request_id();
        let stream = session.client.into_inner();
        let pending_req_count = session
            .buffered_frames
            .iter()
            .filter(|e| matches!(e, Envelope::Req { .. }))
            .count();
        let pending_items = session
            .buffered_frames
            .into_iter()
            .map(PendingHostItem::Frame)
            .collect();
        Self {
            stream,
            raw_fd: None,
            hello: session.hello,
            register: session.register,
            cursor: session.cursor,
            max_frame_bytes,
            next_odd_id,
            pending_items,
            pending_req_count,
            pending_exit: None,
            drain_unexpected_stream_fds: true,
            idempotency: IdempotencyTable::default(),
            config_tracker: ConfigApplyTracker::new(),
            clock: UptimeClock,
        }
    }

    /// Configures whether unexpected `SCM_RIGHTS` `stream.open` file descriptors arriving on the
    /// control socket are immediately drained (`true` by default; set `false` for daemons that
    /// consume [`HostEvent::StreamOpen`]).
    pub fn set_drain_unexpected_stream_fds(&mut self, drain: bool) {
        self.drain_unexpected_stream_fds = drain;
    }

    /// Returns the negotiated [`HelloResult`].
    #[must_use]
    pub const fn hello(&self) -> &HelloResult {
        &self.hello
    }

    /// Returns the [`RegisterResult`] once [`Self::register`] has completed.
    #[must_use]
    pub const fn register_result(&self) -> Option<&RegisterResult> {
        self.register.as_ref()
    }

    /// Returns the negotiated maximum frame payload size in bytes.
    #[must_use]
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    /// Returns the owned [`SyncCursor`].
    #[must_use]
    pub const fn cursor(&self) -> &SyncCursor {
        &self.cursor
    }

    /// Returns a mutable reference to the owned [`SyncCursor`].
    pub fn cursor_mut(&mut self) -> &mut SyncCursor {
        &mut self.cursor
    }

    /// Injects a persisted owner-side [`IdempotencyTable`] across reconnects.
    #[must_use]
    pub fn with_idempotency(mut self, idempotency: IdempotencyTable) -> Self {
        self.idempotency = idempotency;
        self
    }

    /// Returns the embedded [`ConfigApplyTracker`].
    #[must_use]
    pub const fn config_tracker(&self) -> &ConfigApplyTracker {
        &self.config_tracker
    }

    /// Mutably borrows the embedded [`ConfigApplyTracker`].
    pub fn config_tracker_mut(&mut self) -> &mut ConfigApplyTracker {
        &mut self.config_tracker
    }

    /// Moves persisted `idempotency` and `config_tracker` out of `state` into this host while
    /// preserving the post-`hello` reconciled [`SyncCursor`].
    pub fn restore_session_state(&mut self, state: &mut DaemonSessionState) {
        if let Some(shared) = state.shared_idempotency.take() {
            let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
            self.idempotency = std::mem::take(&mut *guard);
        } else {
            self.idempotency = std::mem::take(&mut state.idempotency);
        }
        self.config_tracker = std::mem::take(&mut state.config_tracker);
    }

    /// Saves updated `cursor`, `idempotency`, and `config_tracker` back into `state` for
    /// continuity across `hub.draining` and hub restarts.
    pub fn save_session_state(&mut self, state: &mut DaemonSessionState) {
        state.cursor = self.cursor.clone();
        state.idempotency = std::mem::take(&mut self.idempotency);
        state.config_tracker = std::mem::take(&mut self.config_tracker);
    }

    /// Runs `f(&mut self)` and unconditionally saves updated [`DaemonSessionState`] back into
    /// `state` before dropping the host.
    pub fn run_and_save_state<R>(
        mut self,
        state: &mut DaemonSessionState,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let out = f(&mut self);
        self.save_session_state(state);
        out
    }

    /// Takes ownership of the embedded [`IdempotencyTable`], leaving an empty table in place
    /// (used when a daemon unlocks [`HostRpcSlot`] during re-entrant `service.call` dispatch).
    pub fn take_idempotency(&mut self) -> IdempotencyTable {
        std::mem::take(&mut self.idempotency)
    }

    /// Replaces the embedded [`IdempotencyTable`].
    pub fn set_idempotency(&mut self, idempotency: IdempotencyTable) {
        self.idempotency = idempotency;
    }

    /// Consumes the host and returns its updated [`SyncCursor`] and [`IdempotencyTable`]
    /// for reconnect continuity across `hub.draining` and hub restarts.
    #[must_use]
    pub fn into_cursor_and_idempotency(self) -> (SyncCursor, IdempotencyTable) {
        (self.cursor, self.idempotency)
    }

    /// Mutably borrows the embedded owner-side [`IdempotencyTable`].
    pub fn idempotency_mut(&mut self) -> &mut IdempotencyTable {
        &mut self.idempotency
    }

    /// Parses an inbound `service.call` and dispatches it through the embedded bounded
    /// [`IdempotencyTable`] so lost-reply retries replay cached results with zero duplicate side
    /// effects while mismatched arguments for the same key fail closed with `CONFLICT`.
    pub fn dispatch_service_call<F>(
        &mut self,
        params: Map<String, Value>,
        handler: F,
    ) -> Result<Map<String, Value>, ErrorObject>
    where
        F: FnOnce(&ForwardedServiceCall) -> Result<Map<String, Value>, ErrorObject>,
    {
        let call = ForwardedServiceCall::from_params_map(params)
            .map_err(|err| err.to_error_object())?;
        self.idempotency
            .run_call_with_clock(&call, &self.clock, handler)
    }

    /// Publishes `<service_id>.applied_config` to `StateTable` AFTER the product has successfully
    /// applied configuration revision `rev`, clearing any prior `config_apply_error`.
    pub fn publish_config_applied(&mut self, service_id: &str, rev: u64) -> Result<(), CtlError> {
        let _ = self.config_tracker.record_applied(rev);
        self.send_applied_config_state(service_id)
    }

    /// Advances `<service_id>.applied_config` on an unrelated `config.changed` rev bump ONLY when
    /// no prior `config_apply_error` is active (preserving visible drift until reload succeeds).
    pub fn publish_unrelated_config_rev_if_clean(
        &mut self,
        service_id: &str,
        rev: u64,
    ) -> Result<(), CtlError> {
        if self.config_tracker.record_unrelated_rev_if_clean(rev).is_none() {
            return Ok(());
        }
        self.send_applied_config_state(service_id)
    }

    /// Publishes `<service_id>.applied_config` to `StateTable` with `config_apply_error` while
    /// keeping the previously applied `applied_config_rev` unchanged so config drift stays visible.
    pub fn publish_config_apply_error(
        &mut self,
        service_id: &str,
        attempted_rev: Option<u64>,
        error_msg: &str,
    ) -> Result<(), CtlError> {
        let _ = self
            .config_tracker
            .record_apply_error(attempted_rev, error_msg);
        self.send_applied_config_state(service_id)
    }

    fn send_applied_config_state(&mut self, service_id: &str) -> Result<(), CtlError> {
        let map = build_applied_config_publish_map(&self.config_tracker, service_id)?;
        self.send_notify("state.publish", map)
    }

    /// Executes `state.watch` carrying `(hub_epoch, since_seq)` from [`Self::cursor`]. When `owod`
    /// reports `resync_required: true`, automatically re-issues a full snapshot watch
    /// (`since_seq: None`) and updates the cursor to the returned `(hub_epoch, seq)`.
    pub fn watch_state_with_cursor(
        &mut self,
        service_id: Option<String>,
        key: Option<String>,
        host_id: Option<String>,
    ) -> Result<StateWatchSyncOutcome, CtlError> {
        let active_epoch = self.cursor.hub_epoch().or(self.hello.hub_epoch);
        let since_seq = self.cursor.since_seq_for_epoch(active_epoch);
        let map = build_state_watch_map(
            service_id.clone(),
            key.clone(),
            host_id.clone(),
            active_epoch,
            since_seq,
        )?;
        let raw = self.call("state.watch", map)?;
        let resync_required = raw
            .get("resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parsed: StateWatchResult = serde_json::from_value(Value::Object(raw))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid state.watch result: {err}")))?;

        if resync_required && since_seq.is_some() {
            let full_map = build_state_watch_map(service_id, key, host_id, None, None)?;
            let full_raw = self.call("state.watch", full_map)?;
            let full_parsed: StateWatchResult = serde_json::from_value(Value::Object(full_raw))
                .map_err(|err| {
                    CtlError::InvalidFrame(format!("invalid state.watch resync result: {err}"))
                })?;
            self.cursor
                .observe_snapshot(full_parsed.hub_epoch.or(active_epoch), full_parsed.seq);
            return Ok(StateWatchSyncOutcome {
                result: full_parsed,
                resync_required: true,
                did_resync: true,
            });
        }

        self.cursor
            .observe_snapshot(parsed.hub_epoch.or(active_epoch), parsed.seq);
        Ok(StateWatchSyncOutcome {
            result: parsed,
            resync_required,
            did_resync: resync_required,
        })
    }

    /// Executes `events.subscribe` carrying `(hub_epoch, since_seq)` from [`Self::cursor`],
    /// buffers any in-window `replayed_events` into the inbound queue for ordered delivery, and
    /// updates cursor tracking based on `(hub_epoch, seq, resync_required)` without clearing a
    /// pre-existing epoch-rollover `resync_required` flag.
    pub fn subscribe_events_with_cursor(
        &mut self,
        topics: Vec<String>,
    ) -> Result<EventSubscribeSyncOutcome, CtlError> {
        let map = build_event_subscribe_map(&self.cursor, self.hello.hub_epoch, topics)?;
        let raw = self.call("events.subscribe", map)?;
        let (outcome, queued) =
            apply_events_subscribe_result(&mut self.cursor, self.hello.hub_epoch, raw)?;
        for env in queued {
            self.push_pending_item(PendingHostItem::Frame(env))?;
        }
        Ok(outcome)
    }

    /// Executes full transition-gap recovery: issues full-snapshot `state.watch` (`since_seq: None`)
    /// for each filter in `watch_filters` (or skips state watch when empty) plus `config.get`,
    /// clearing `cursor.resync_required` ONLY when recovery succeeds without epoch/seq poisoning.
    pub fn resync_state_and_config(
        &mut self,
        watch_filters: &[(Option<String>, Option<String>)],
    ) -> Result<ResyncSnapshot, CtlError> {
        let mut state_entries = Vec::new();
        let mut latest_epoch = self.cursor.hub_epoch().or(self.hello.hub_epoch);
        let mut latest_seq: Option<u64> = None;

        for (svc, key) in watch_filters {
            let map = build_state_watch_map(svc.clone(), key.clone(), None, None, None)?;
            let raw = self.call("state.watch", map)?;
            let parsed: StateWatchResult = serde_json::from_value(Value::Object(raw))
                .map_err(|err| {
                    CtlError::InvalidFrame(format!("invalid state.watch resync result: {err}"))
                })?;
            if let Some(ep) = parsed.hub_epoch.filter(|&e| e > 0)
                && latest_epoch != Some(ep)
            {
                latest_epoch = Some(ep);
                latest_seq = None;
            }
            if let Some(seq) = parsed.seq.filter(|&s| s > 0) {
                latest_seq = Some(latest_seq.map_or(seq, |prev| prev.max(seq)));
            }
            state_entries.extend(parsed.snapshot);
        }

        let cfg_res = self.call("config.get", Map::new())?;
        let (config, config_rev) = extract_resync_config(&cfg_res);

        // Reset cursor cleanly to the converged snapshot (if no state.watch ran, clear stale seq).
        if watch_filters.is_empty() {
            self.cursor.on_reconnect(latest_epoch);
            self.cursor.clear_resync();
        } else {
            self.cursor.observe_snapshot(latest_epoch, latest_seq);
        }
        Ok(ResyncSnapshot {
            state_entries,
            config,
            config_rev,
        })
    }

    /// Returns the underlying stream's raw descriptor if available.
    #[must_use]
    pub const fn raw_fd(&self) -> Option<RawFd> {
        self.raw_fd
    }

    /// Borrows the underlying transport stream.
    #[must_use]
    pub const fn stream(&self) -> &S {
        &self.stream
    }

    /// Mutably borrows the underlying transport stream.
    pub fn stream_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    /// Consumes the host and returns the updated [`SyncCursor`] for the next reconnect.
    #[must_use]
    pub fn into_cursor(self) -> SyncCursor {
        self.cursor
    }

    /// Consumes the host and returns the underlying stream.
    #[must_use]
    pub fn into_inner(self) -> S {
        self.stream
    }

    /// Returns `true` when buffered inbound frames, pre-received streams, or a pending session
    /// exit are waiting to be drained without blocking on the socket.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending_items.is_empty() || self.pending_exit.is_some()
    }

    /// Returns `true` when a lifecycle exit (`hub.draining`, `lifecycle.quit`, or peer EOF) was
    /// recorded during a prior outbound [`Self::call`].
    #[must_use]
    pub const fn has_pending_exit(&self) -> bool {
        self.pending_exit.is_some()
    }

    /// Takes any pending [`SessionExit`] recorded when an outbound [`Self::call`] was interrupted
    /// by `hub.draining`, `lifecycle.quit`, or peer EOF, without touching buffered inbound frames.
    pub fn take_pending_exit(&mut self) -> Option<SessionExit> {
        self.pending_exit.take()
    }

    fn push_pending_item(&mut self, item: PendingHostItem) -> Result<(), CtlError> {
        if self.pending_items.len() >= MAX_PENDING_INBOUND_ITEMS {
            return Err(CtlError::InvalidFrame(
                "daemon inbound buffer overflow during outbound RPC".into(),
            ));
        }
        if matches!(item, PendingHostItem::Frame(Envelope::Req { .. })) {
            self.pending_req_count = self.pending_req_count.saturating_add(1);
        }
        self.pending_items.push_back(item);
        Ok(())
    }

    fn pop_pending_item(&mut self) -> Option<PendingHostItem> {
        let item = self.pending_items.pop_front()?;
        if matches!(item, PendingHostItem::Frame(Envelope::Req { .. })) {
            self.pending_req_count = self.pending_req_count.saturating_sub(1);
        }
        Some(item)
    }

    fn allocate_odd_id(&mut self) -> Result<u64, CtlError> {
        let id = self.next_odd_id;
        self.next_odd_id = id
            .checked_add(2)
            .ok_or_else(|| CtlError::InvalidFrame("client request id overflow".into()))?;
        Ok(id)
    }

    /// Registers this daemon's `AbilityManifest` (`service.register`) via full-duplex [`Self::call`].
    pub fn register(&mut self, register: &RegisterParams) -> Result<&RegisterResult, CtlError> {
        register.validate()?;
        let reg_val = serde_json::to_value(register)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize register: {err}")))?;
        let Value::Object(reg_map) = reg_val else {
            return Err(CtlError::InvalidFrame(
                "register params did not serialize to object".into(),
            ));
        };
        let reg_res_map = self.call("service.register", reg_map)?;
        let reg_res: RegisterResult = serde_json::from_value(Value::Object(reg_res_map))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid register result: {err}")))?;
        Ok(self.register.insert(reg_res))
    }

    /// Sends a raw [`Envelope`] on the control connection.
    pub fn send_envelope(&mut self, env: &Envelope) -> Result<(), CtlError> {
        write_frame(&mut self.stream, env, self.max_frame_bytes)
    }

    /// Sends a one-way `notify` frame (`state.publish`, `events.emit`, `log.emit`, etc.).
    pub fn send_notify(
        &mut self,
        method: impl Into<String>,
        params: Map<String, Value>,
    ) -> Result<(), CtlError> {
        self.send_envelope(&Envelope::Notify {
            method: method.into(),
            seq: None,
            ts_ms: None,
            params,
        })
    }

    /// Sends an outbound odd-ID request without waiting for its reply, returning the allocated
    /// request ID so the caller can correlate the matching [`HostEvent::Response`] on its loop.
    pub fn send_request(
        &mut self,
        method: impl Into<String>,
        params: Map<String, Value>,
    ) -> Result<u64, CtlError> {
        let id = self.allocate_odd_id()?;
        self.send_envelope(&Envelope::Req {
            id,
            method: method.into(),
            params,
        })?;
        Ok(id)
    }

    /// Replies to an inbound request with `ResOk`.
    pub fn reply_ok(&mut self, id: u64, result: Map<String, Value>) -> Result<(), CtlError> {
        self.send_envelope(&Envelope::ResOk { id, result })
    }

    /// Replies to an inbound request with `ResErr`.
    pub fn reply_err(&mut self, id: u64, error: ErrorObject) -> Result<(), CtlError> {
        self.send_envelope(&Envelope::ResErr { id, error })
    }

    /// Executes a synchronous full-duplex RPC over the persistent session.
    ///
    /// Interleaved `Ping` frames receive immediate `Pong` replies; interleaved inbound `Req`,
    /// `Notify`, and unrelated `ResOk`/`ResErr` frames are queued in order for subsequent
    /// [`Self::next_event`] calls; interleaved `SCM_RIGHTS` `stream.open` handoffs consume their
    /// 4-byte tag/FD right away so the `u32 BE` JSON framing boundary stays intact.
    pub fn call(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        if self.pending_exit.is_some() {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "control session is exiting",
            ));
        }
        let req_id = self.send_request(method, params)?;
        loop {
            let env = match read_frame(&mut self.stream, self.max_frame_bytes) {
                Ok(frame) => frame,
                Err(err) if err.is_peer_closed() => {
                    let _ = self.pending_exit.get_or_insert(SessionExit::Disconnected);
                    return Err(err);
                }
                Err(err) => return Err(err),
            };
            match env {
                Envelope::ResOk { id, result } if id == req_id => return Ok(result),
                Envelope::ResErr { id, error } if id == req_id => {
                    return Err(CtlError::Remote(error));
                }
                Envelope::Ping { ts_ms } => {
                    self.send_envelope(&Envelope::Pong { ts_ms })?;
                }
                Envelope::Pong { .. } => {}
                Envelope::Notify {
                    ref method,
                    ref params,
                    ..
                } if method == "hub.draining" => {
                    let reconnect_after_ms = parse_hub_draining_reconnect_ms(params);
                    self.pending_exit = Some(SessionExit::Draining { reconnect_after_ms });
                    return Err(CtlError::stream(
                        ErrorCode::Unavailable,
                        "hub is draining for graceful handoff",
                    ));
                }
                Envelope::Notify { ref method, .. } if method == "lifecycle.quit" => {
                    self.pending_exit = Some(SessionExit::Shutdown);
                    return Err(CtlError::stream(
                        ErrorCode::Unavailable,
                        "lifecycle.quit received",
                    ));
                }
                Envelope::Notify {
                    method,
                    seq,
                    ts_ms,
                    params,
                } if method == "stream.open" => {
                    match self.process_stream_open(&params)? {
                        StreamOpenAction::Drained => {}
                        StreamOpenAction::Received(pending) => {
                            self.push_pending_item(PendingHostItem::StreamOpen(pending))?;
                        }
                        StreamOpenAction::PassThroughNotify => {
                            self.push_pending_item(PendingHostItem::Frame(Envelope::Notify {
                                method,
                                seq,
                                ts_ms,
                                params,
                            }))?;
                        }
                    }
                }
                req @ Envelope::Req {
                    id: incoming_id, ..
                } => {
                    if self.pending_req_count < MAX_INFLIGHT_REQUESTS {
                        self.push_pending_item(PendingHostItem::Frame(req))?;
                    } else {
                        self.reply_err(
                            incoming_id,
                            ErrorObject::new(
                                ErrorCode::TooManyInflight,
                                "daemon inbound request queue full",
                            ),
                        )?;
                    }
                }
                other => {
                    self.push_pending_item(PendingHostItem::Frame(other))?;
                }
            }
        }
    }

    fn process_stream_open(
        &mut self,
        params: &Map<String, Value>,
    ) -> Result<StreamOpenAction, CtlError> {
        let Some(fd) = self.raw_fd else {
            return Ok(if self.drain_unexpected_stream_fds {
                StreamOpenAction::Drained
            } else {
                StreamOpenAction::PassThroughNotify
            });
        };
        let notify: StreamOpenNotify = serde_json::from_value(Value::Object(params.clone()))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid stream.open notify: {err}")))?;
        notify.validate()?;
        let Some(kind) = resolve_stream_fd_kind(&notify) else {
            return Ok(if self.drain_unexpected_stream_fds {
                StreamOpenAction::Drained
            } else {
                StreamOpenAction::PassThroughNotify
            });
        };
        if self.drain_unexpected_stream_fds {
            let drained_id = drain_stream_fd(fd, kind)?;
            if drained_id != notify.stream_id {
                return Err(CtlError::InvalidFrame(
                    "stream.open SCM_RIGHTS tag mismatch".into(),
                ));
            }
            return Ok(StreamOpenAction::Drained);
        }
        let mut tag = [0u8; 4];
        let (n, received_fd) = recv_stream_fd(fd, &mut tag, kind)?;
        if n != 4 || u32::from_be_bytes(tag) != notify.stream_id {
            return Err(CtlError::InvalidFrame(
                "stream.open SCM_RIGHTS tag mismatch".into(),
            ));
        }
        Ok(StreamOpenAction::Received(PendingStreamOpen {
            notify,
            tag,
            fd: received_fd,
        }))
    }

    /// Returns the next buffered or wire [`HostEvent`].
    ///
    /// Automatically responds to `Ping` with `Pong`, ignores `Pong`, tracks `SyncCursor` on
    /// notifications, and handles `SCM_RIGHTS` `stream.open` handoffs identically to
    /// [`Self::call`] (draining unexpected FDs when `drain_unexpected_stream_fds` is `true`, or
    /// delivering tag-verified [`HostEvent::StreamOpen`] otherwise).
    pub fn next_event(&mut self) -> Result<HostEvent, CtlError> {
        loop {
            let env = match self.pop_pending_item() {
                Some(PendingHostItem::StreamOpen(stream_open)) => {
                    return Ok(HostEvent::StreamOpen(stream_open));
                }
                Some(PendingHostItem::Frame(queued)) => queued,
                None => {
                    if let Some(exit) = self.pending_exit.take() {
                        return Ok(HostEvent::Exit(exit));
                    }
                    match read_frame(&mut self.stream, self.max_frame_bytes) {
                        Ok(frame) => frame,
                        Err(err) if err.is_peer_closed() => {
                            return Ok(HostEvent::Exit(SessionExit::Disconnected));
                        }
                        Err(err) => return Err(err),
                    }
                }
            };

            match env {
                Envelope::Ping { ts_ms } => {
                    self.send_envelope(&Envelope::Pong { ts_ms })?;
                }
                Envelope::Pong { .. } => {}
                Envelope::Req { id, method, params } => {
                    return Ok(HostEvent::Request { id, method, params });
                }
                resp @ (Envelope::ResOk { .. } | Envelope::ResErr { .. }) => {
                    return Ok(HostEvent::Response(resp));
                }
                Envelope::Notify {
                    method,
                    seq,
                    ts_ms,
                    params,
                } => {
                    if method == "hub.draining" {
                        let reconnect_after_ms = parse_hub_draining_reconnect_ms(&params);
                        return Ok(HostEvent::Exit(SessionExit::Draining {
                            reconnect_after_ms,
                        }));
                    }
                    if method == "lifecycle.quit" {
                        return Ok(HostEvent::Exit(SessionExit::Shutdown));
                    }
                    if method == "stream.open" {
                        match self.process_stream_open(&params)? {
                            StreamOpenAction::Drained => continue,
                            StreamOpenAction::Received(pending) => {
                                return Ok(HostEvent::StreamOpen(pending));
                            }
                            StreamOpenAction::PassThroughNotify => {}
                        }
                    }
                    let sync = self.cursor.observe_notify(&method, seq, &params);
                    if matches!(sync, SyncStep::Stale) {
                        continue;
                    }
                    return Ok(HostEvent::Notify {
                        method,
                        seq,
                        ts_ms,
                        params,
                        sync,
                    });
                }
            }
        }
    }
}

enum StreamOpenAction {
    Drained,
    Received(PendingStreamOpen),
    PassThroughNotify,
}

trait ReactorHost {
    fn stream_fd(&mut self) -> Result<RawFd, CtlError>;
    fn has_pending(&mut self) -> Result<bool, CtlError>;
    fn next_event(&mut self) -> Result<HostEvent, CtlError>;
}

impl<S: Read + Write + AsRawFd> ReactorHost for &mut DaemonHost<S> {
    fn stream_fd(&mut self) -> Result<RawFd, CtlError> {
        let fd = self.stream.as_raw_fd();
        if self.raw_fd.is_none() {
            self.raw_fd = Some(fd);
        }
        Ok(fd)
    }

    fn has_pending(&mut self) -> Result<bool, CtlError> {
        Ok(DaemonHost::has_pending(self))
    }

    fn next_event(&mut self) -> Result<HostEvent, CtlError> {
        DaemonHost::next_event(self)
    }
}

impl<S: Read + Write + AsRawFd> ReactorHost for &HostRpcSlot<S> {
    fn stream_fd(&mut self) -> Result<RawFd, CtlError> {
        self.with_host(|h| {
            let fd = h.stream.as_raw_fd();
            if h.raw_fd.is_none() {
                h.raw_fd = Some(fd);
            }
            fd
        })
    }

    fn has_pending(&mut self) -> Result<bool, CtlError> {
        self.with_host(|h| DaemonHost::has_pending(h))
    }

    fn next_event(&mut self) -> Result<HostEvent, CtlError> {
        self.with_host(DaemonHost::next_event)?
    }
}

struct ReactorRegistrations {
    poller: FdPoller,
    stream_fd: RawFd,
    active_wake_fd: Option<RawFd>,
    extra_fds: Vec<Option<ReactorFd>>,
}

impl Drop for ReactorRegistrations {
    fn drop(&mut self) {
        let _ = self.poller.deregister(self.stream_fd);
        if let Some(wfd) = self.active_wake_fd {
            let _ = self.poller.deregister(wfd);
        }
        for extra in self.extra_fds.iter().flatten() {
            let _ = self.poller.deregister(extra.fd);
        }
    }
}

fn run_reactor_inner<H, E, FW, FS>(
    mut host: H,
    shutdown: &AtomicBool,
    options: ReactorOptions<'_>,
    on_waker: FW,
    mut on_step: FS,
) -> Result<ReactorOutcome, E>
where
    H: ReactorHost,
    E: From<CtlError>,
    FW: FnOnce(FdPollerWaker),
    FS: FnMut(&mut H, ReactorStep) -> Result<StepAction, E>,
{
    const TOK_STREAM: usize = 1;
    const TOK_WAKE: usize = 2;
    const TOK_EXTRA_BASE: usize = 3;
    const CLOSED_WAKE_FALLBACK: Duration = Duration::from_millis(50);

    let stream_fd = host.stream_fd()?;
    if stream_fd < 0 {
        return Err(E::from(CtlError::InvalidParams(
            "reactor stream_fd must be non-negative".into(),
        )));
    }
    if let Some(wfd) = options.wake_fd
        && (wfd < 0 || wfd == stream_fd)
    {
        return Err(E::from(CtlError::InvalidParams(
            "reactor wake_fd must be non-negative and distinct from stream_fd".into(),
        )));
    }
    for (idx, extra) in options.extra_fds.iter().enumerate() {
        if extra.fd < 0
            || extra.fd == stream_fd
            || options.wake_fd == Some(extra.fd)
            || options.extra_fds[..idx].iter().any(|prev| prev.fd == extra.fd)
        {
            return Err(E::from(CtlError::InvalidParams(
                "reactor extra_fds must be non-negative and pairwise distinct".into(),
            )));
        }
    }

    let poller = FdPoller::new()?;
    let mut regs = ReactorRegistrations {
        poller,
        stream_fd,
        active_wake_fd: None,
        extra_fds: Vec::with_capacity(options.extra_fds.len()),
    };
    regs.poller.register_read(stream_fd, TOK_STREAM)?;
    if let Some(wfd) = options.wake_fd {
        regs.poller.register_read(wfd, TOK_WAKE)?;
        regs.active_wake_fd = Some(wfd);
    }
    for (idx, extra) in options.extra_fds.iter().copied().enumerate() {
        regs.poller.register_read(extra.fd, TOK_EXTRA_BASE + idx)?;
        regs.extra_fds.push(Some(extra));
    }
    on_waker(regs.poller.waker());

    let mut any_drain_wake_closed = false;
    let mut events: Vec<PollEvent> = Vec::with_capacity(8 + options.extra_fds.len());
    let mut ready_extras: Vec<(usize, RawFd, bool, bool)> =
        Vec::with_capacity(options.extra_fds.len());

    let exit_res: Result<SessionExit, E> = 'reactor: loop {
        if shutdown.load(Ordering::Acquire) {
            break Ok(SessionExit::Shutdown);
        }
        let mut wait_timeout = match on_step(&mut host, ReactorStep::Tick)? {
            StepAction::Exit(exit) => break Ok(exit),
            StepAction::Wait(timeout) => timeout,
            StepAction::Continue => None,
        };
        if host.has_pending()? {
            match host.next_event() {
                Ok(HostEvent::Exit(exit)) => break Ok(exit),
                Ok(ev) => match on_step(&mut host, ReactorStep::Event(ev))? {
                    StepAction::Exit(exit) => break Ok(exit),
                    StepAction::Continue | StepAction::Wait(_) => continue,
                },
                Err(err) => break Err(E::from(err)),
            }
        }
        if shutdown.load(Ordering::Acquire) {
            break Ok(SessionExit::Shutdown);
        }
        if any_drain_wake_closed {
            wait_timeout = Some(wait_timeout.map_or(CLOSED_WAKE_FALLBACK, |t| {
                t.min(CLOSED_WAKE_FALLBACK)
            }));
        }
        if let Err(err) = regs.poller.wait(&mut events, wait_timeout) {
            break Err(E::from(err));
        }
        if let Some(counter) = options.wakeups_counter {
            counter.fetch_add(1, Ordering::Release);
        }

        let mut stream_ready = false;
        ready_extras.clear();
        for ev in &events {
            if ev.token == TOK_WAKE {
                if let Some(wfd) = regs.active_wake_fd {
                    let _ = drain_wake_fd(wfd);
                    if ev.hangup {
                        let _ = regs.poller.deregister(wfd);
                        regs.active_wake_fd = None;
                        any_drain_wake_closed = true;
                    }
                }
            } else if ev.token == TOK_STREAM && (ev.readable || ev.hangup) {
                stream_ready = true;
            } else if ev.token >= TOK_EXTRA_BASE {
                let idx = ev.token - TOK_EXTRA_BASE;
                if let Some(slot) = regs.extra_fds.get_mut(idx)
                    && let Some(extra) = *slot
                {
                    if extra.drain_wake {
                        let _ = drain_wake_fd(extra.fd);
                        if ev.hangup {
                            let _ = regs.poller.deregister(extra.fd);
                            *slot = None;
                            any_drain_wake_closed = true;
                        }
                    }
                    ready_extras.push((extra.token, extra.fd, ev.readable, ev.hangup));
                }
            }
        }
        if shutdown.load(Ordering::Acquire) {
            break Ok(SessionExit::Shutdown);
        }
        for (token, fd, readable, hangup) in ready_extras.drain(..) {
            match on_step(
                &mut host,
                ReactorStep::ExtraFd {
                    token,
                    fd,
                    readable,
                    hangup,
                },
            )? {
                StepAction::Exit(exit) => break 'reactor Ok(exit),
                StepAction::Continue | StepAction::Wait(_) => {}
            }
        }
        if shutdown.load(Ordering::Acquire) {
            break Ok(SessionExit::Shutdown);
        }
        if !stream_ready {
            continue;
        }
        match host.next_event() {
            Ok(HostEvent::Exit(exit)) => break Ok(exit),
            Ok(ev) => match on_step(&mut host, ReactorStep::Event(ev))? {
                StepAction::Exit(exit) => break Ok(exit),
                StepAction::Continue | StepAction::Wait(_) => {}
            },
            Err(err) => break Err(E::from(err)),
        }
    };

    let wakeups = regs.poller.wakeups();
    drop(regs);
    exit_res.map(|exit| ReactorOutcome { exit, wakeups })
}

impl<S: Read + Write + AsRawFd> DaemonHost<S> {
    /// Drives a persistent zero-wakeup [`FdPoller`] reactor loop on this host until `shutdown`
    /// becomes `true`, the control connection exits, or `on_step` returns [`StepAction::Exit`].
    ///
    /// - `wake_fd`: optional `WakePipe` / [`crate::SignalWake`] read descriptor registered alongside
    ///   the control socket so `SIGINT`/`SIGTERM` or background threads wake an indefinite wait
    ///   in `< 50 ms`.
    /// - `on_waker`: called once with the [`FdPollerWaker`] before entering the loop so background
    ///   workers can wake the reactor directly.
    /// - `on_step`: single mutable handler receiving [`HostStep::Tick`] (before parking) and
    ///   [`HostStep::Event`] (on each inbound control event). Returning
    ///   `StepAction::Wait(None)` on `Tick` parks indefinitely with `0 Hz` idle wakeups.
    pub fn run_reactor<E, FW, FS>(
        &mut self,
        shutdown: &AtomicBool,
        wake_fd: Option<RawFd>,
        on_waker: FW,
        mut on_step: FS,
    ) -> Result<ReactorOutcome, E>
    where
        E: From<CtlError>,
        FW: FnOnce(FdPollerWaker),
        FS: FnMut(&mut Self, HostStep) -> Result<StepAction, E>,
    {
        self.run_reactor_with_options(
            shutdown,
            ReactorOptions {
                wake_fd,
                extra_fds: &[],
                wakeups_counter: None,
            },
            on_waker,
            |host, step| match step {
                ReactorStep::Tick => on_step(host, HostStep::Tick),
                ReactorStep::Event(ev) => on_step(host, HostStep::Event(ev)),
                ReactorStep::ExtraFd { .. } => Ok(StepAction::Continue),
            },
        )
    }

    /// Drives a persistent zero-wakeup [`FdPoller`] reactor loop supporting extensible extra read
    /// descriptors ([`ReactorOptions::extra_fds`]) and a live wakeup counter.
    pub fn run_reactor_with_options<E, FW, FS>(
        &mut self,
        shutdown: &AtomicBool,
        options: ReactorOptions<'_>,
        on_waker: FW,
        mut on_step: FS,
    ) -> Result<ReactorOutcome, E>
    where
        E: From<CtlError>,
        FW: FnOnce(FdPollerWaker),
        FS: FnMut(&mut Self, ReactorStep) -> Result<StepAction, E>,
    {
        run_reactor_inner(self, shutdown, options, on_waker, |host, step| {
            on_step(*host, step)
        })
    }
}

/// Thread-safe slot holding an active [`DaemonHost`] so synchronous domain hooks (such as
/// `owo-ptyd`'s workspace and auth resolvers) can execute outbound RPCs directly over the
/// persistent `owod.sock` connection without dialing ephemeral `PeerRole::Client` sockets.
pub struct HostRpcSlot<S = UnixStream> {
    inner: Arc<Mutex<Option<DaemonHost<S>>>>,
}

impl<S> Clone for HostRpcSlot<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S> Default for HostRpcSlot<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> std::fmt::Debug for HostRpcSlot<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRpcSlot").finish_non_exhaustive()
    }
}

impl<S> HostRpcSlot<S> {
    /// Creates an empty [`HostRpcSlot`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
        }
    }

    /// Installs a connected [`DaemonHost`] into the slot.
    pub fn install(&self, host: DaemonHost<S>) -> Result<(), CtlError> {
        let mut guard = self.inner.lock().map_err(|_| CtlError::LockPoisoned)?;
        *guard = Some(host);
        Ok(())
    }

    /// Removes and returns the currently installed [`DaemonHost`], if any, recovering across
    /// poisoned locks so the underlying socket FD and session state are never leaked.
    pub fn take(&self) -> Option<DaemonHost<S>> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Executes `f` with a mutable borrow of the installed [`DaemonHost`].
    pub fn with_host<R>(&self, f: impl FnOnce(&mut DaemonHost<S>) -> R) -> Result<R, CtlError> {
        let mut guard = self.inner.lock().map_err(|_| CtlError::LockPoisoned)?;
        let host = guard.as_mut().ok_or_else(|| {
            CtlError::stream(
                ErrorCode::Unavailable,
                "control-plane daemon session is not currently connected",
            )
        })?;
        Ok(f(host))
    }
}

impl<S: Read + Write> HostRpcSlot<S> {
    /// Executes an outbound full-duplex RPC on the installed persistent [`DaemonHost`].
    pub fn call(
        &self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        let mut guard = self.inner.lock().map_err(|_| CtlError::LockPoisoned)?;
        let host = guard.as_mut().ok_or_else(|| {
            CtlError::stream(
                ErrorCode::Unavailable,
                "control-plane daemon session is not currently connected",
            )
        })?;
        host.call(method, params)
    }
}

impl<S: Read + Write + AsRawFd> HostRpcSlot<S> {
    /// Drives the shared [`FdPoller`] reactor loop while keeping the slot unlocked across
    /// `on_step` callbacks so synchronous resolvers can execute re-entrant [`Self::call`] RPCs
    /// on the same thread without deadlocking.
    pub fn run_reactor_with_options<E, FW, FS>(
        &self,
        shutdown: &AtomicBool,
        options: ReactorOptions<'_>,
        on_waker: FW,
        mut on_step: FS,
    ) -> Result<ReactorOutcome, E>
    where
        E: From<CtlError>,
        FW: FnOnce(FdPollerWaker),
        FS: FnMut(&Self, ReactorStep) -> Result<StepAction, E>,
    {
        run_reactor_inner(self, shutdown, options, on_waker, |slot, step| {
            on_step(*slot, step)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io_poll::WakePipe;
    use crate::model::{AbilityManifest, ClientIdentity, PeerRole};
    use crate::peer::{CallerOrigin, PeerCodeSigningIdentity, VerifiedPeer};
    use crate::reconnect::{BackoffConfig, ProductDaemonRunner, RunnerExit};
    use crate::stream::send_stream_fd;
    use crate::{MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR};
    use serde_json::json;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::Instant;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn dummy_peer(uid: u32, pid: i32, signed: bool) -> VerifiedPeer {
        VerifiedPeer {
            euid: uid,
            egid: 20,
            pid,
            pidversion: 1,
            audit_token: [uid, uid, 20, uid, 20, pid as u32, 1, 1],
            origin: CallerOrigin::LocalCli,
            code_signing: signed.then(|| PeerCodeSigningIdentity {
                signing_identifier: Some("dev.owo.owod".to_owned()),
                team_identifier: Some("TEAM123456".to_owned()),
                is_adhoc: false,
                is_valid: true,
            }),
        }
    }

    fn hello_ok_result(hub_epoch: u64) -> Map<String, Value> {
        let val = json!({
            "protocol": PROTOCOL_NAME,
            "negotiated_protocol_version": PROTOCOL_VERSION_STR,
            "server_protocol_version": PROTOCOL_VERSION_STR,
            "server_min_protocol_version": PROTOCOL_VERSION_STR,
            "daemon_version": "2.0.0",
            "session_id": "ses_0123456789abcdef",
            "max_frame_bytes": MAX_FRAME_BYTES,
            "ping_interval_ms": 0,
            "idle_timeout_ms": 45000,
            "capabilities": [],
            "snapshot": { "config_rev": 1 },
            "features": [],
            "client_id": "cli-test-1",
            "hub_epoch": hub_epoch
        });
        val.as_object().cloned().unwrap_or_default()
    }

    fn sample_hello() -> HelloParams {
        HelloParams::product("testsvc", "2.0.0", &["commands", "state.publish"], &[])
    }

    fn sample_register() -> RegisterParams {
        RegisterParams {
            service_id: "testsvc".to_owned(),
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".to_owned(), "state.publish".to_owned()],
            abilities: AbilityManifest {
                commands: Vec::new(),
                events: Vec::new(),
                macro_layers: Vec::new(),
                surfaces: Vec::new(),
                extra: Map::new(),
            },
            extra: Map::new(),
        }
    }

    #[test]
    fn golden_sync_cold_launchd_reverify_succeeds_and_rejects_untransitioned() -> TestResult {
        // 1. Cold launchd peer (euid=0, pid=1) transitions to verified user daemon -> succeeds.
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let req = read_frame(&mut server_sock, MAX_FRAME_BYTES)?;
            let Envelope::Req { id, method, .. } = req else {
                return Err(CtlError::InvalidFrame("expected hello req".into()));
            };
            assert_eq!(method, "hello");
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id,
                    result: hello_ok_result(7),
                },
                MAX_FRAME_BYTES,
            )
        });

        let policy = PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: Some("TEAM123456".to_owned()),
            ..PeerAuthPolicy::default()
        };
        let mut client = CtlClient::from_stream(client_sock, dummy_peer(0, 1, false))
            .with_peer_reverify(policy.clone(), |_stream, _pol| {
                Ok(dummy_peer(501, 4242, true))
            });
        let host = DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?;
        assert_eq!(host.hello().hub_epoch, Some(7));
        assert_eq!(host.cursor().hub_epoch(), Some(7));
        server_thread.join().map_err(|_| "server panicked")??;

        // 2. Cold launchd peer that fails to transition (still uid=0, pid=1) -> fails closed!
        let (client_sock2, mut server_sock2) = UnixStream::pair()?;
        let server_thread2 = thread::spawn(move || -> Result<(), CtlError> {
            let req = read_frame(&mut server_sock2, MAX_FRAME_BYTES)?;
            let Envelope::Req { id, .. } = req else {
                return Err(CtlError::InvalidFrame("expected hello req".into()));
            };
            write_frame(
                &mut server_sock2,
                &Envelope::ResOk {
                    id,
                    result: hello_ok_result(7),
                },
                MAX_FRAME_BYTES,
            )
        });
        client = CtlClient::from_stream(client_sock2, dummy_peer(0, 1, false))
            .with_peer_reverify(policy, |_stream, _pol| Ok(dummy_peer(0, 1, false)));
        let err = DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())
            .err()
            .ok_or("expected cold launchd untransitioned peer to fail")?;
        assert!(
            crate::is_security_error(&err),
            "untransitioned launchd peer must classify as security error, got {err}"
        );
        server_thread2.join().map_err(|_| "server2 panicked")??;
        Ok(())
    }

    #[test]
    fn golden_sync_full_duplex_interleaving_ping_and_sync_cursor_rollover() -> TestResult {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            // 1. Handshake (epoch 10)
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(10),
                },
                MAX_FRAME_BYTES,
            )?;

            // 2. Client issues outbound `config.get`; before replying, server sends:
            //    - Ping (expects immediate Pong)
            //    - Inbound `service.call` Req (id=2)
            //    - State delta Notify (seq=1, hub_epoch=10)
            //    - Epoch rollover Notify (seq=1, hub_epoch=11)
            //    - Finally ResOk for `config.get`
            let Envelope::Req {
                id: cfg_id, method, ..
            } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected config.get".into()));
            };
            assert_eq!(method, "config.get");
            write_frame(
                &mut server_sock,
                &Envelope::Ping { ts_ms: 999 },
                MAX_FRAME_BYTES,
            )?;
            let pong = read_frame(&mut server_sock, MAX_FRAME_BYTES)?;
            assert_eq!(pong, Envelope::Pong { ts_ms: 999 });

            write_frame(
                &mut server_sock,
                &Envelope::Req {
                    id: 2,
                    method: "service.call".to_owned(),
                    params: json!({"service_id": "testsvc", "action": "ping"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "state.delta".to_owned(),
                    seq: Some(1),
                    ts_ms: Some(100),
                    params: json!({"hub_epoch": 10})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "state.delta".to_owned(),
                    seq: Some(1),
                    ts_ms: Some(101),
                    params: json!({"hub_epoch": 11})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: cfg_id,
                    result: json!({"value": "ok"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;

            // 3. Receive reply to inbound `service.call` id=2
            let reply = read_frame(&mut server_sock, MAX_FRAME_BYTES)?;
            assert!(matches!(reply, Envelope::ResOk { id: 2, .. }));

            // 4. Send `hub.draining`
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "hub.draining".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({"reconnect_after_ms": 120})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )
        });

        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let mut host = DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?;

        let cfg = host.call("config.get", Map::new())?;
        assert_eq!(cfg.get("value").and_then(Value::as_str), Some("ok"));
        assert!(host.has_pending());

        // Interleaved inbound `service.call` preserved in exact order
        match host.next_event()? {
            HostEvent::Request { id, method, .. } => {
                assert_eq!(id, 2);
                assert_eq!(method, "service.call");
                host.reply_ok(id, Map::new())?;
            }
            other => return Err(format!("expected Request, got {other:?}").into()),
        }

        // First notify accepted on epoch 10
        match host.next_event()? {
            HostEvent::Notify { method, sync, .. } => {
                assert_eq!(method, "state.delta");
                assert_eq!(sync, SyncStep::Accepted);
            }
            other => return Err(format!("expected Notify, got {other:?}").into()),
        }

        // Second notify triggers epoch rollover resync (10 -> 11)
        match host.next_event()? {
            HostEvent::Notify { method, sync, .. } => {
                assert_eq!(method, "state.delta");
                assert_eq!(sync, SyncStep::ResyncRequired);
            }
            other => return Err(format!("expected epoch rollover Notify, got {other:?}").into()),
        }
        assert_eq!(host.cursor().hub_epoch(), Some(11));

        // Final `hub.draining` produces Draining exit with 120 ms delay
        match host.next_event()? {
            HostEvent::Exit(SessionExit::Draining { reconnect_after_ms }) => {
                assert_eq!(reconnect_after_ms, 120);
            }
            other => return Err(format!("expected Draining exit, got {other:?}").into()),
        }

        server_thread.join().map_err(|_| "server panicked")??;
        Ok(())
    }

    #[test]
    fn golden_sync_scm_rights_stream_open_preserves_framing_boundary() -> TestResult {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(20),
                },
                MAX_FRAME_BYTES,
            )?;

            // Client calls `state.get`; before replying, server sends `stream.open` + SCM_RIGHTS FD.
            let Envelope::Req { id: req_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected state.get".into()));
            };
            let stream_id: u32 = 42;
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "stream.open".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({
                        "stream_id": stream_id,
                        "purpose": "pty.io",
                        "transport": "fd",
                        "fd_kind": "socket"
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let (side_a, _side_b) =
                UnixStream::pair().map_err(|err| CtlError::io("UnixStream::pair", err))?;
            send_stream_fd(
                server_sock.as_raw_fd(),
                &stream_id.to_be_bytes(),
                side_a.as_fd(),
            )?;

            // Immediately follow with the JSON reply to `state.get`; framing must remain aligned.
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: req_id,
                    result: json!({"aligned": true})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )
        });

        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let mut host =
            DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?.with_unix_fd();
        host.set_drain_unexpected_stream_fds(true);

        let res = host.call("state.get", Map::new())?;
        assert_eq!(res.get("aligned").and_then(Value::as_bool), Some(true));
        server_thread.join().map_err(|_| "server panicked")??;
        Ok(())
    }

    #[test]
    fn golden_sync_security_halted_conflict_and_draining_runner_semantics() -> TestResult {
        // 1. SecurityHalted halts immediately on attempt 1 with zero retries.
        let shutdown = AtomicBool::new(false);
        let mut attempts = 0usize;
        let mut runner = ProductDaemonRunner::new_uptime(BackoffConfig::default(), 7);
        let exit = runner.run(
            &shutdown,
            || -> Result<(), CtlError> {
                attempts += 1;
                Err(CtlError::PeerAuth("team id mismatch".into()))
            },
            |()| SessionExit::Shutdown,
        );
        assert_eq!(exit, RunnerExit::SecurityHalted);
        assert_eq!(attempts, 1);

        // 2. CONFLICT exits cleanly with zero retry and sets `exited_on_conflict()`.
        let mut conflict_attempts = 0usize;
        let mut conflict_runner = ProductDaemonRunner::new_uptime(BackoffConfig::default(), 9);
        let conflict_exit = conflict_runner.run(
            &shutdown,
            || -> Result<(), CtlError> {
                conflict_attempts += 1;
                Err(CtlError::Remote(ErrorObject::new(
                    ErrorCode::Conflict,
                    "service_id already registered",
                )))
            },
            |()| SessionExit::Shutdown,
        );
        assert_eq!(conflict_exit, RunnerExit::Shutdown);
        assert!(conflict_runner.exited_on_conflict());
        assert_eq!(conflict_attempts, 1);

        // 3. `hub.draining` reconnects without escalating backoff attempt count.
        let mut drain_sessions = 0usize;
        let mut drain_runner = ProductDaemonRunner::new_uptime(BackoffConfig::default(), 11);
        let drain_exit = drain_runner.run(
            &shutdown,
            || -> Result<usize, CtlError> {
                drain_sessions += 1;
                Ok(drain_sessions)
            },
            |n| {
                if n == 1 {
                    SessionExit::Draining {
                        reconnect_after_ms: 10,
                    }
                } else {
                    SessionExit::Shutdown
                }
            },
        );
        assert_eq!(drain_exit, RunnerExit::Shutdown);
        assert_eq!(drain_sessions, 2);
        assert_eq!(drain_runner.machine().attempt(), 0);
        Ok(())
    }

    #[test]
    fn golden_sync_zero_hz_idle_and_fast_wake_on_shutdown() -> TestResult {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(30),
                },
                MAX_FRAME_BYTES,
            )?;
            let Envelope::Req { id: r_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected register".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: r_id,
                    result: json!({
                        "service_id": "testsvc",
                        "registered": true,
                        "registry_rev": 1,
                        "registered_at_unix_ms": 1_700_000_000_000_u64
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            // Hold socket open silently while daemon idles for the 5 s 0 Hz criterion.
            thread::sleep(Duration::from_secs(6));
            Ok(())
        });

        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let mut host =
            DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?.with_unix_fd();
        let _ = host.register(&sample_register())?;

        let wake_pipe = WakePipe::new()?;
        let waker = wake_pipe.waker();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_trigger = Arc::clone(&shutdown);
        let trigger_time = Arc::new(Mutex::new(None::<Instant>));
        let trigger_time_writer = Arc::clone(&trigger_time);

        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_secs(5));
            if let Ok(mut slot) = trigger_time_writer.lock() {
                *slot = Some(Instant::now());
            }
            shutdown_trigger.store(true, Ordering::SeqCst);
            let _ = waker.wake();
        });

        let outcome: ReactorOutcome = host.run_reactor::<CtlError, _, _>(
            &shutdown,
            Some(wake_pipe.read_fd()),
            |_| {},
            |_, step| match step {
                HostStep::Tick => Ok(StepAction::Wait(None)),
                HostStep::Event(_) => Ok(StepAction::Continue),
            },
        )?;
        let wake_latency = trigger_time
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed())
            .ok_or("trigger timestamp missing")?;

        assert!(matches!(outcome.exit, SessionExit::Shutdown));
        assert_eq!(
            outcome.wakeups, 1,
            "idle daemon must record 0 timer wakeups and exactly 1 wakeup on shutdown signal"
        );
        assert!(
            wake_latency < Duration::from_millis(50),
            "shutdown wake latency {wake_latency:?} exceeded 50 ms budget"
        );

        stopper.join().map_err(|_| "stopper panicked")?;
        server_thread.join().map_err(|_| "server panicked")??;
        Ok(())
    }

    #[test]
    fn host_rpc_slot_routes_outbound_calls_over_existing_session() -> TestResult {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(1),
                },
                MAX_FRAME_BYTES,
            )?;
            let Envelope::Req { id, method, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected workspace_resolve".into()));
            };
            assert_eq!(method, "config.workspace_resolve");
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id,
                    result: json!({"resolved_path": "/tmp/ws"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )
        });

        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let host = DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?;
        let slot = HostRpcSlot::new();
        slot.install(host)?;
        let res = slot.call("config.workspace_resolve", Map::new())?;
        assert_eq!(
            res.get("resolved_path").and_then(Value::as_str),
            Some("/tmp/ws")
        );
        let _ = slot.take();
        server_thread.join().map_err(|_| "server panicked")??;
        Ok(())
    }

    #[test]
    fn hello_params_product_roundtrips_with_protocol_constants() {
        let h = HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                service_id: Some("svc".to_owned()),
                version: "2.0.0".to_owned(),
                pid: 1,
                instance_id: "svc-1".to_owned(),
            },
            capabilities: Vec::new(),
            features: Vec::new(),
            required_features: Vec::new(),
        };
        assert!(h.validate().is_ok());
    }

    #[test]
    fn unified_stream_open_delivers_host_event_in_both_idle_and_interleaved_call() -> TestResult {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(40),
                },
                MAX_FRAME_BYTES,
            )?;

            // 1. Idle `stream.open` (no outbound `call` in flight) -> must deliver HostEvent::StreamOpen.
            let sid1: u32 = 11;
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "stream.open".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({
                        "stream_id": sid1,
                        "purpose": "pty.io",
                        "transport": "fd",
                        "fd_kind": "socket"
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let (mut s1_a, s1_b) =
                UnixStream::pair().map_err(|e| CtlError::io("pair1", e))?;
            s1_a.write_all(b"idle")
                .map_err(|e| CtlError::io("write idle", e))?;
            send_stream_fd(server_sock.as_raw_fd(), &sid1.to_be_bytes(), s1_b.as_fd())?;

            // 2. Interleaved `stream.open` during outbound `config.get` -> also HostEvent::StreamOpen.
            let Envelope::Req { id: cfg_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected config.get".into()));
            };
            let sid2: u32 = 22;
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "stream.open".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({
                        "stream_id": sid2,
                        "purpose": "pty.io",
                        "transport": "fd",
                        "fd_kind": "socket"
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let (mut s2_a, s2_b) =
                UnixStream::pair().map_err(|e| CtlError::io("pair2", e))?;
            s2_a.write_all(b"call")
                .map_err(|e| CtlError::io("write call", e))?;
            send_stream_fd(server_sock.as_raw_fd(), &sid2.to_be_bytes(), s2_b.as_fd())?;

            // 3. Inband `stream.open` (no FD) -> passes through as HostEvent::Notify.
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "stream.open".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({
                        "stream_id": 33,
                        "purpose": "inband.test",
                        "transport": "inband"
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: cfg_id,
                    result: json!({"ok": true})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let _ = read_frame(&mut server_sock, MAX_FRAME_BYTES);
            drop((s1_a, s2_a));
            Ok(())
        });

        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let mut host =
            DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?.with_unix_fd();
        host.set_drain_unexpected_stream_fds(false);

        match host.next_event()? {
            HostEvent::StreamOpen(PendingStreamOpen { notify, tag, fd }) => {
                assert_eq!(notify.stream_id, 11);
                assert_eq!(u32::from_be_bytes(tag), 11);
                let mut sock = UnixStream::from(fd);
                let mut buf = [0u8; 4];
                sock.read_exact(&mut buf)?;
                assert_eq!(&buf, b"idle");
            }
            other => return Err(format!("expected idle StreamOpen, got {other:?}").into()),
        }

        let res = host.call("config.get", Map::new())?;
        assert_eq!(res.get("ok").and_then(Value::as_bool), Some(true));

        match host.next_event()? {
            HostEvent::StreamOpen(PendingStreamOpen { notify, tag, fd }) => {
                assert_eq!(notify.stream_id, 22);
                assert_eq!(u32::from_be_bytes(tag), 22);
                let mut sock = UnixStream::from(fd);
                let mut buf = [0u8; 4];
                sock.read_exact(&mut buf)?;
                assert_eq!(&buf, b"call");
            }
            other => return Err(format!("expected interleaved StreamOpen, got {other:?}").into()),
        }

        match host.next_event()? {
            HostEvent::Notify { method, params, .. } => {
                assert_eq!(method, "stream.open");
                assert_eq!(params.get("stream_id").and_then(Value::as_u64), Some(33));
            }
            other => return Err(format!("expected inband Notify, got {other:?}").into()),
        }

        drop(host);
        server_thread.join().map_err(|_| "server panicked")??;
        Ok(())
    }

    #[test]
    fn reactor_extra_fds_and_rpc_slot_reactor_support_reentrant_calls_and_live_wakeups()
    -> TestResult {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(55),
                },
                MAX_FRAME_BYTES,
            )?;
            // Send an inbound `service.call` whose handler issues a re-entrant outbound `config.get`.
            write_frame(
                &mut server_sock,
                &Envelope::Req {
                    id: 2,
                    method: "service.call".to_owned(),
                    params: json!({"service_id": "testsvc", "action": "probe"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let Envelope::Req { id: cfg_id, method, .. } =
                read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected re-entrant config.get".into()));
            };
            assert_eq!(method, "config.get");
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: cfg_id,
                    result: json!({"from_reentrant": true})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let reply = read_frame(&mut server_sock, MAX_FRAME_BYTES)?;
            assert!(matches!(reply, Envelope::ResOk { id: 2, .. }));
            Ok(())
        });

        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let host = DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?.with_unix_fd();
        let slot = HostRpcSlot::new();
        slot.install(host)?;

        let extra_pipe = WakePipe::new()?;
        let extra_waker = extra_pipe.waker();
        let live_wakeups = AtomicU64::new(0);
        let shutdown = AtomicBool::new(false);
        let mut saw_extra = false;
        let mut saw_reentrant = false;

        let extra_fds = [ReactorFd {
            fd: extra_pipe.read_fd(),
            token: 777,
            drain_wake: true,
        }];
        let outcome = slot.run_reactor_with_options::<CtlError, _, _>(
            &shutdown,
            ReactorOptions {
                wake_fd: None,
                extra_fds: &extra_fds,
                wakeups_counter: Some(&live_wakeups),
            },
            |_| {},
            |rpc_slot, step| match step {
                ReactorStep::Tick => Ok(StepAction::Wait(None)),
                ReactorStep::Event(HostEvent::Request { id, .. }) => {
                    let nested = rpc_slot.call("config.get", Map::new())?;
                    saw_reentrant =
                        nested.get("from_reentrant").and_then(Value::as_bool) == Some(true);
                    rpc_slot.with_host(|h| h.reply_ok(id, Map::new()))??;
                    extra_waker.wake()?;
                    Ok(StepAction::Continue)
                }
                ReactorStep::Event(_) => Ok(StepAction::Continue),
                ReactorStep::ExtraFd { token, .. } => {
                    assert_eq!(token, 777);
                    saw_extra = true;
                    Ok(StepAction::Exit(SessionExit::Shutdown))
                }
            },
        )?;

        assert!(saw_reentrant);
        assert!(saw_extra);
        assert!(matches!(outcome.exit, SessionExit::Shutdown));
        assert_eq!(live_wakeups.load(Ordering::Acquire), outcome.wakeups);
        assert!(outcome.wakeups >= 2);
        let _ = slot.take();
        server_thread.join().map_err(|_| "server panicked")??;
        Ok(())
    }

    #[test]
    fn session_state_persists_cursor_idempotency_and_config_tracker_across_sessions() -> TestResult
    {
        let mut state = DaemonSessionState::new();
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(88),
                },
                MAX_FRAME_BYTES,
            )?;
            // Consume applied_config publish notifications.
            let _ = read_frame(&mut server_sock, MAX_FRAME_BYTES)?;
            let _ = read_frame(&mut server_sock, MAX_FRAME_BYTES)?;
            Ok(())
        });

        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let mut host = DaemonHost::from_client(client, &sample_hello(), state.cursor.clone())?;
        host.restore_session_state(&mut state);
        host.run_and_save_state(&mut state, |h| -> Result<(), CtlError> {
            let mut params = Map::new();
            params.insert("service_id".into(), json!("testsvc"));
            params.insert("action".into(), json!("create"));
            params.insert("arguments".into(), json!({"name": "alpha"}));
            params.insert("idempotency_key".into(), json!("ik-persist-1"));
            let mut runs = 0usize;
            let res = h
                .dispatch_service_call(params, |_| {
                    runs += 1;
                    Ok(json!({"created": runs}).as_object().cloned().unwrap_or_default())
                })
                .map_err(CtlError::Remote)?;
            assert_eq!(res.get("created").and_then(Value::as_u64), Some(1));
            h.publish_config_applied("testsvc", 4)?;
            h.publish_config_apply_error("testsvc", Some(5), "bad value")?;
            Ok(())
        })?;
        server_thread.join().map_err(|_| "server panicked")??;

        assert_eq!(state.cursor.hub_epoch(), Some(88));
        assert_eq!(state.config_tracker.applied_config_rev(), Some(4));
        assert_eq!(state.config_tracker.failed_config_rev(), Some(5));
        assert_eq!(state.config_tracker.config_apply_error(), Some("bad value"));

        // Second session restores state -> replayed idempotency_key executes 0 times, mismatched
        // args fail closed with Conflict, and unrelated config bump sends zero wire publishes.
        let (client_sock2, mut server_sock2) = UnixStream::pair()?;
        let server_thread2 = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock2, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock2,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(88),
                },
                MAX_FRAME_BYTES,
            )?;
            // Must receive EOF directly without any spurious `applied_config` publish.
            let next = read_frame(&mut server_sock2, MAX_FRAME_BYTES);
            assert!(
                matches!(next, Err(ref err) if err.is_peer_closed()),
                "unrelated config bump during active error must not publish; got {next:?}"
            );
            Ok(())
        });
        let client2 = CtlClient::from_stream(client_sock2, dummy_peer(501, 100, true));
        let mut host2 = DaemonHost::from_client(client2, &sample_hello(), state.cursor.clone())?;
        host2.restore_session_state(&mut state);
        let mut runs2 = 0usize;
        let mut replay_params = Map::new();
        replay_params.insert("service_id".into(), json!("testsvc"));
        replay_params.insert("action".into(), json!("create"));
        replay_params.insert("arguments".into(), json!({"name": "alpha"}));
        replay_params.insert("idempotency_key".into(), json!("ik-persist-1"));
        let replayed = host2
            .dispatch_service_call(replay_params, |_| {
                runs2 += 1;
                Ok(Map::new())
            })
            .map_err(CtlError::Remote)?;
        assert_eq!(runs2, 0, "idempotency key must replay across reconnects");
        assert_eq!(replayed.get("created").and_then(Value::as_u64), Some(1));

        let mut conflict_params = Map::new();
        conflict_params.insert("service_id".into(), json!("testsvc"));
        conflict_params.insert("action".into(), json!("create"));
        conflict_params.insert("arguments".into(), json!({"name": "beta"}));
        conflict_params.insert("idempotency_key".into(), json!("ik-persist-1"));
        let conflict = host2.dispatch_service_call(conflict_params, |_| Ok(Map::new()));
        assert!(
            matches!(conflict, Err(ref err) if err.code == ErrorCode::Conflict),
            "mismatched args on persisted key must return Conflict, got {conflict:?}"
        );

        host2.publish_unrelated_config_rev_if_clean("testsvc", 6)?;
        assert_eq!(host2.config_tracker().applied_config_rev(), Some(4));
        assert_eq!(
            host2.config_tracker().config_apply_error(),
            Some("bad value")
        );
        drop(host2);
        server_thread2.join().map_err(|_| "server2 panicked")??;
        Ok(())
    }

    #[test]
    fn epoch_rollover_resync_fifo_order_burst_notify_pending_exit_and_tag_mismatch() -> TestResult {
        // 1. Epoch rollover (1 -> 2) preserves resync_required across subscribe_events_with_cursor;
        //    watch_state_with_cursor auto-resyncs on resync_required=true; call() buffers 64 Notify
        //    frames + [Req, StreamOpen] in exact FIFO order without starving MAX_INFLIGHT_REQUESTS;
        //    pending_exit(Draining) survives subsequent call()/EOF; idle drain + tag mismatch work.
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let server_thread = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(2),
                },
                MAX_FRAME_BYTES,
            )?;

            // A. events.subscribe replies resync_required=false; host must still report true because
            //    hello rolled hub_epoch 1 -> 2!
            let Envelope::Req { id: sub_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected events.subscribe".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: sub_id,
                    result: json!({
                        "subscribed": ["config.changed"],
                        "hub_epoch": 2,
                        "seq": 10,
                        "resync_required": false
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;

            // B. watch_state_with_cursor with seq=10 gets resync_required=true -> must auto-issue
            //    a second state.watch with since_seq omitted.
            let Envelope::Req {
                id: w1_id,
                method: w1_method,
                ..
            } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected state.watch #1".into()));
            };
            assert_eq!(w1_method, "state.watch");
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: w1_id,
                    result: json!({
                        "subscribed": true,
                        "hub_epoch": 2,
                        "seq": 10,
                        "resync_required": true,
                        "snapshot": []
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let Envelope::Req {
                id: w2_id,
                method: w2_method,
                params: w2_params,
            } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected state.watch #2".into()));
            };
            assert_eq!(w2_method, "state.watch");
            assert!(
                !w2_params.contains_key("since_seq"),
                "auto-resync state.watch must omit since_seq"
            );
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: w2_id,
                    result: json!({
                        "subscribed": true,
                        "hub_epoch": 2,
                        "seq": 12,
                        "snapshot": []
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;

            // C. Outbound call("ping.test") interleaved with 40 Notify frames, then Req(id=200),
            //    then StreamOpen(id=44). Verify FIFO order and zero false TooManyInflight.
            let Envelope::Req { id: c_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected ping.test".into()));
            };
            for idx in 0u64..40 {
                write_frame(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "event.emit".to_owned(),
                        seq: Some(13 + idx),
                        ts_ms: None,
                        params: json!({"topic": "burst", "n": idx, "hub_epoch": 2})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )?;
            }
            write_frame(
                &mut server_sock,
                &Envelope::Req {
                    id: 200,
                    method: "service.call".to_owned(),
                    params: Map::new(),
                },
                MAX_FRAME_BYTES,
            )?;
            let sid: u32 = 44;
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "stream.open".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({
                        "stream_id": sid,
                        "purpose": "fifo.test",
                        "transport": "fd",
                        "fd_kind": "socket"
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let (s_a, s_b) = UnixStream::pair().map_err(|e| CtlError::io("fifo pair", e))?;
            send_stream_fd(server_sock.as_raw_fd(), &sid.to_be_bytes(), s_b.as_fd())?;
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: c_id,
                    result: Map::new(),
                },
                MAX_FRAME_BYTES,
            )?;

            // D. Second call receives hub.draining { reconnect_after_ms: 333 } then server closes.
            let Envelope::Req { .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)? else {
                return Err(CtlError::InvalidFrame("expected drain call".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::Notify {
                    method: "hub.draining".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({"reconnect_after_ms": 333})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            drop(s_a);
            Ok(())
        });

        let mut old_cursor = SyncCursor::new();
        old_cursor.observe_snapshot(Some(1), Some(5));
        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let mut host = DaemonHost::from_client(client, &sample_hello(), old_cursor)?.with_unix_fd();
        host.set_drain_unexpected_stream_fds(false);

        let sub = host.subscribe_events_with_cursor(vec!["config.changed".into()])?;
        assert!(
            sub.resync_required,
            "subscribe_events_with_cursor must preserve prior hello epoch-rollover resync_required"
        );
        assert!(host.cursor().needs_resync());

        // Set cursor to epoch 2, seq 10 so watch_state_with_cursor sends incremental since_seq=10.
        host.cursor_mut().observe_snapshot(Some(2), Some(10));
        let watch = host.watch_state_with_cursor(None, None, None)?;
        assert!(watch.resync_required && watch.did_resync);
        assert_eq!(watch.result.seq, Some(12));

        let _ = host.call("ping.test", Map::new())?;
        for idx in 0u64..40 {
            match host.next_event()? {
                HostEvent::Notify { params, .. } => {
                    assert_eq!(params.get("n").and_then(Value::as_u64), Some(idx));
                }
                other => return Err(format!("expected burst Notify #{idx}, got {other:?}").into()),
            }
        }
        // Req(id=200) MUST arrive BEFORE StreamOpen(id=44) (strict FIFO wire order).
        assert!(matches!(
            host.next_event()?,
            HostEvent::Request { id: 200, .. }
        ));
        assert!(matches!(
            host.next_event()?,
            HostEvent::StreamOpen(PendingStreamOpen { notify, .. }) if notify.stream_id == 44
        ));

        let err1 = host.call("after.drain", Map::new());
        assert!(err1.is_err());
        assert!(host.has_pending_exit());
        // Calling again must short-circuit without overwriting Draining with Disconnected!
        let err2 = host.call("second.call", Map::new());
        assert!(err2.is_err());
        assert!(matches!(
            host.take_pending_exit(),
            Some(SessionExit::Draining {
                reconnect_after_ms: 333
            })
        ));
        server_thread.join().map_err(|_| "server panicked")??;

        // 2. Idle unexpected FD drain (default drain_unexpected_stream_fds=true) + tag mismatch fail-closed.
        let (c_sock, mut s_sock) = UnixStream::pair()?;
        let srv = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut s_sock, MAX_FRAME_BYTES)? else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut s_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(3),
                },
                MAX_FRAME_BYTES,
            )?;
            // Valid unexpected stream.open -> silently drained, then next Notify delivered intact.
            let sid_ok: u32 = 71;
            write_frame(
                &mut s_sock,
                &Envelope::Notify {
                    method: "stream.open".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({"stream_id": sid_ok, "purpose": "x", "transport": "fd", "fd_kind": "socket"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let (_a1, b1) = UnixStream::pair().map_err(|e| CtlError::io("p1", e))?;
            send_stream_fd(s_sock.as_raw_fd(), &sid_ok.to_be_bytes(), b1.as_fd())?;
            write_frame(
                &mut s_sock,
                &Envelope::Notify {
                    method: "after.drain".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: Map::new(),
                },
                MAX_FRAME_BYTES,
            )?;
            // Mismatched tag -> must fail closed!
            write_frame(
                &mut s_sock,
                &Envelope::Notify {
                    method: "stream.open".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: json!({"stream_id": 72, "purpose": "x", "transport": "fd", "fd_kind": "socket"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                },
                MAX_FRAME_BYTES,
            )?;
            let (_a2, b2) = UnixStream::pair().map_err(|e| CtlError::io("p2", e))?;
            send_stream_fd(s_sock.as_raw_fd(), &999u32.to_be_bytes(), b2.as_fd())?;
            Ok(())
        });
        let cli = CtlClient::from_stream(c_sock, dummy_peer(501, 100, true));
        let mut drain_host = DaemonHost::from_client(cli, &sample_hello(), SyncCursor::new())?.with_unix_fd();
        assert!(matches!(
            drain_host.next_event()?,
            HostEvent::Notify { ref method, .. } if method == "after.drain"
        ));
        assert!(matches!(
            drain_host.next_event(),
            Err(CtlError::InvalidFrame(_))
        ));
        srv.join().map_err(|_| "srv panicked")??;
        Ok(())
    }

    #[test]
    fn reactor_with_options_rejects_duplicate_fds_and_supports_drain_wake_false() -> TestResult {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let srv = thread::spawn(move || -> Result<(), CtlError> {
            let Envelope::Req { id: h_id, .. } = read_frame(&mut server_sock, MAX_FRAME_BYTES)?
            else {
                return Err(CtlError::InvalidFrame("expected hello".into()));
            };
            write_frame(
                &mut server_sock,
                &Envelope::ResOk {
                    id: h_id,
                    result: hello_ok_result(9),
                },
                MAX_FRAME_BYTES,
            )?;
            let _ = read_frame(&mut server_sock, MAX_FRAME_BYTES);
            Ok(())
        });
        let client = CtlClient::from_stream(client_sock, dummy_peer(501, 100, true));
        let mut host =
            DaemonHost::from_client(client, &sample_hello(), SyncCursor::new())?.with_unix_fd();
        let shutdown = AtomicBool::new(false);

        // 1. Duplicate FD matching stream_fd must be rejected fail-closed.
        let dup_extra = [ReactorFd {
            fd: host.stream().as_raw_fd(),
            token: 1,
            drain_wake: false,
        }];
        let dup_res = host.run_reactor_with_options::<CtlError, _, _>(
            &shutdown,
            ReactorOptions {
                wake_fd: None,
                extra_fds: &dup_extra,
                wakeups_counter: None,
            },
            |_| {},
            |_, _| Ok(StepAction::Wait(None)),
        );
        assert!(matches!(dup_res, Err(CtlError::InvalidParams(_))));

        // 2. Direct `DaemonHost::run_reactor_with_options` with `drain_wake: false` extra FD wakes
        //    once without auto-draining bytes from the FD, preserving 0 Hz idle wakeup count.
        let (mut extra_tx, mut extra_rx) = UnixStream::pair()?;
        let extra = [ReactorFd {
            fd: extra_rx.as_raw_fd(),
            token: 42,
            drain_wake: false,
        }];
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            let _ = extra_tx.write_all(b"Z");
        });
        let mut saw_extra = false;
        let outcome = host.run_reactor_with_options::<CtlError, _, _>(
            &shutdown,
            ReactorOptions {
                wake_fd: None,
                extra_fds: &extra,
                wakeups_counter: None,
            },
            |_| {},
            |_, step| match step {
                ReactorStep::Tick => Ok(StepAction::Wait(None)),
                ReactorStep::ExtraFd {
                    token, readable, ..
                } => {
                    assert_eq!(token, 42);
                    assert!(readable);
                    saw_extra = true;
                    Ok(StepAction::Exit(SessionExit::Shutdown))
                }
                ReactorStep::Event(_) => Ok(StepAction::Continue),
            },
        )?;
        trigger.join().map_err(|_| "trigger panicked")?;
        assert!(saw_extra);
        assert_eq!(outcome.wakeups, 1);
        let mut byte = [0u8; 1];
        extra_rx.read_exact(&mut byte)?;
        assert_eq!(&byte, b"Z", "drain_wake: false must leave payload unread");

        drop(host);
        srv.join().map_err(|_| "srv panicked")??;
        Ok(())
    }
}
