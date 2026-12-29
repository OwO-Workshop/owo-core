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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

/// Pre-received `SCM_RIGHTS` stream handoff captured if `stream.open` arrives interleaved
/// during an outbound [`DaemonHost::call`], preserving the `u32 BE` framing boundary.
#[derive(Debug)]
pub struct PendingStreamOpen {
    pub notify: StreamOpenNotify,
    pub tag: [u8; 4],
    pub fd: OwnedFd,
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
    pub result: StateWatchResult,
    pub resync_required: bool,
    pub did_resync: bool,
}

/// Outcome returned by [`DaemonHost::subscribe_events_with_cursor`].
#[derive(Debug, Clone)]
pub struct EventSubscribeSyncOutcome {
    pub result: EventSubscribeResult,
    pub resync_required: bool,
}

/// Full snapshot returned by [`DaemonHost::resync_state_and_config`] after a transition gap or
/// hub epoch rollover.
#[derive(Debug, Clone)]
pub struct ResyncSnapshot {
    pub state_entries: Vec<StateEntry>,
    pub config: Option<Map<String, Value>>,
    pub config_rev: Option<u64>,
}

/// Outcome returned by [`DaemonHost::run_reactor`].
#[derive(Debug)]
pub struct ReactorOutcome {
    pub exit: SessionExit,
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
    pending_inbound: VecDeque<Envelope>,
    pending_stream_opens: VecDeque<PendingStreamOpen>,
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
        Self {
            stream,
            raw_fd: None,
            hello: session.hello,
            register: session.register,
            cursor: session.cursor,
            max_frame_bytes,
            next_odd_id,
            pending_inbound: VecDeque::from(session.buffered_frames),
            pending_stream_opens: VecDeque::new(),
            pending_exit: None,
            drain_unexpected_stream_fds: false,
            idempotency: IdempotencyTable::default(),
            config_tracker: ConfigApplyTracker::new(),
            clock: UptimeClock,
        }
    }

    /// Configures whether unexpected `SCM_RIGHTS` `stream.open` file descriptors arriving on the
    /// control socket are immediately drained (`true` for daemons that do not host binary streams).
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
        let pub_params = self.config_tracker.state_publish_params(service_id)?;
        let val = serde_json::to_value(&pub_params)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize state.publish: {err}")))?;
        let Value::Object(map) = val else {
            return Err(CtlError::InvalidFrame(
                "state.publish params did not serialize to object".into(),
            ));
        };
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
        let watch = StateWatchParams {
            service_id: service_id.clone(),
            key: key.clone(),
            host_id: host_id.clone(),
            hub_epoch: since_seq.and(active_epoch),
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
        let raw = self.call("state.watch", map)?;
        let resync_required = raw
            .get("resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parsed: StateWatchResult = serde_json::from_value(Value::Object(raw))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid state.watch result: {err}")))?;

        if resync_required && since_seq.is_some() {
            let full = StateWatchParams {
                service_id,
                key,
                host_id,
                hub_epoch: None,
                since_seq: None,
            };
            let full_val = serde_json::to_value(&full)
                .map_err(|err| CtlError::InvalidFrame(format!("serialize state.watch: {err}")))?;
            let Value::Object(full_map) = full_val else {
                return Err(CtlError::InvalidFrame(
                    "state.watch params did not serialize to object".into(),
                ));
            };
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
    /// updates cursor tracking based on `(hub_epoch, seq, resync_required)`.
    pub fn subscribe_events_with_cursor(
        &mut self,
        topics: Vec<String>,
    ) -> Result<EventSubscribeSyncOutcome, CtlError> {
        let active_epoch = self.cursor.hub_epoch().or(self.hello.hub_epoch);
        let since_seq = self.cursor.since_seq_for_epoch(active_epoch);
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
        let raw = self.call("events.subscribe", map)?;
        let resync_required = raw
            .get("resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let replayed: Vec<Map<String, Value>> = raw
            .get("replayed_events")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_object().cloned())
                    .collect()
            })
            .unwrap_or_default();
        let parsed: EventSubscribeResult = serde_json::from_value(Value::Object(raw))
            .map_err(|err| {
                CtlError::InvalidFrame(format!("invalid events.subscribe result: {err}"))
            })?;
        let has_replayed = !replayed.is_empty();
        for mut ev in replayed {
            let ev_seq = ev.get("seq").and_then(Value::as_u64);
            let ev_ts = ev.get("ts_ms").and_then(Value::as_u64);
            if !ev.contains_key("hub_epoch")
                && let Some(ep) = parsed.hub_epoch.or(active_epoch)
            {
                ev.insert("hub_epoch".to_owned(), Value::from(ep));
            }
            self.pending_inbound.push_back(Envelope::Notify {
                method: "event.emit".to_owned(),
                seq: ev_seq,
                ts_ms: ev_ts,
                params: ev,
            });
        }
        if resync_required {
            self.cursor.mark_resync_required();
        } else if !has_replayed {
            self.cursor
                .observe_snapshot(parsed.hub_epoch.or(active_epoch), parsed.seq);
        }
        Ok(EventSubscribeSyncOutcome {
            result: parsed,
            resync_required,
        })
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
            let watch = StateWatchParams {
                service_id: svc.clone(),
                key: key.clone(),
                host_id: None,
                hub_epoch: None,
                since_seq: None,
            };
            watch.validate()?;
            let val = serde_json::to_value(&watch)
                .map_err(|err| CtlError::InvalidFrame(format!("serialize state.watch: {err}")))?;
            let Value::Object(map) = val else {
                return Err(CtlError::InvalidFrame(
                    "state.watch params did not serialize to object".into(),
                ));
            };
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
        let config_rev = cfg_res
            .get("config_rev")
            .and_then(Value::as_u64)
            .or_else(|| cfg_res.get("generation").and_then(Value::as_u64));
        let config = cfg_res
            .get("config")
            .and_then(Value::as_object)
            .cloned();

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
        !self.pending_inbound.is_empty()
            || !self.pending_stream_opens.is_empty()
            || self.pending_exit.is_some()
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
        let req_id = self.send_request(method, params)?;
        loop {
            let env = match read_frame(&mut self.stream, self.max_frame_bytes) {
                Ok(frame) => frame,
                Err(err) if err.is_peer_closed() => {
                    self.pending_exit = Some(SessionExit::Disconnected);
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
                    self.handle_interleaved_stream_open(seq, ts_ms, params)?;
                }
                req @ Envelope::Req {
                    id: incoming_id, ..
                } => {
                    if self.pending_inbound.len() < MAX_INFLIGHT_REQUESTS {
                        self.pending_inbound.push_back(req);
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
                    self.pending_inbound.push_back(other);
                }
            }
        }
    }

    fn handle_interleaved_stream_open(
        &mut self,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        params: Map<String, Value>,
    ) -> Result<(), CtlError> {
        let Some(fd) = self.raw_fd else {
            self.pending_inbound.push_back(Envelope::Notify {
                method: "stream.open".to_owned(),
                seq,
                ts_ms,
                params,
            });
            return Ok(());
        };
        let notify: StreamOpenNotify = serde_json::from_value(Value::Object(params.clone()))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid stream.open notify: {err}")))?;
        notify.validate()?;
        if notify.transport == Some(StreamTransport::Inband) {
            self.pending_inbound.push_back(Envelope::Notify {
                method: "stream.open".to_owned(),
                seq,
                ts_ms,
                params,
            });
            return Ok(());
        }
        let kind = notify.fd_kind.unwrap_or(StreamFdKind::Socket);
        if self.drain_unexpected_stream_fds {
            let _ = drain_stream_fd(fd, kind)?;
            return Ok(());
        }
        let mut tag = [0u8; 4];
        let (n, received_fd) = recv_stream_fd(fd, &mut tag, kind)?;
        if n != 4 || u32::from_be_bytes(tag) != notify.stream_id {
            return Err(CtlError::InvalidFrame(
                "stream.open SCM_RIGHTS tag mismatch".into(),
            ));
        }
        self.pending_stream_opens.push_back(PendingStreamOpen {
            notify,
            tag,
            fd: received_fd,
        });
        Ok(())
    }

    /// Returns the next buffered or wire [`HostEvent`].
    ///
    /// Automatically responds to `Ping` with `Pong`, ignores `Pong`, tracks `SyncCursor` on
    /// notifications, and drains unexpected `SCM_RIGHTS` FDs when
    /// `drain_unexpected_stream_fds` is enabled.
    pub fn next_event(&mut self) -> Result<HostEvent, CtlError> {
        loop {
            if let Some(stream_open) = self.pending_stream_opens.pop_front() {
                return Ok(HostEvent::StreamOpen(stream_open));
            }
            let env = if let Some(queued) = self.pending_inbound.pop_front() {
                queued
            } else if let Some(exit) = self.pending_exit.take() {
                return Ok(HostEvent::Exit(exit));
            } else {
                match read_frame(&mut self.stream, self.max_frame_bytes) {
                    Ok(frame) => frame,
                    Err(err) if err.is_peer_closed() => {
                        return Ok(HostEvent::Exit(SessionExit::Disconnected));
                    }
                    Err(err) => return Err(err),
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
                    if method == "stream.open" && self.drain_unexpected_stream_fds {
                        if let Some(fd) = self.raw_fd {
                            let is_inband = params
                                .get("transport")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t == "inband");
                            if !is_inband {
                                let kind = match params.get("fd_kind").and_then(Value::as_str) {
                                    Some("shm") => StreamFdKind::Shm,
                                    Some("blob") => StreamFdKind::Blob,
                                    _ => StreamFdKind::Socket,
                                };
                                let _ = drain_stream_fd(fd, kind)?;
                            }
                        }
                        continue;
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
        const TOK_STREAM: usize = 1;
        const TOK_WAKE: usize = 2;

        let stream_fd = self.stream.as_raw_fd();
        if self.raw_fd.is_none() {
            self.raw_fd = Some(stream_fd);
        }

        let mut poller = FdPoller::new()?;
        poller.register_read(stream_fd, TOK_STREAM)?;
        let mut active_wake_fd = wake_fd;
        if let Some(wfd) = active_wake_fd
            && let Err(err) = poller.register_read(wfd, TOK_WAKE)
        {
            let _ = poller.deregister(stream_fd);
            return Err(E::from(err));
        }
        on_waker(poller.waker());

        let mut events: Vec<PollEvent> = Vec::with_capacity(8);
        let exit_res: Result<SessionExit, E> = loop {
            if shutdown.load(Ordering::Acquire) {
                break Ok(SessionExit::Shutdown);
            }
            let wait_timeout = match on_step(self, HostStep::Tick)? {
                StepAction::Exit(exit) => break Ok(exit),
                StepAction::Wait(timeout) => timeout,
                StepAction::Continue => None,
            };
            if self.has_pending() {
                match self.next_event() {
                    Ok(HostEvent::Exit(exit)) => break Ok(exit),
                    Ok(ev) => match on_step(self, HostStep::Event(ev))? {
                        StepAction::Exit(exit) => break Ok(exit),
                        StepAction::Continue | StepAction::Wait(_) => continue,
                    },
                    Err(err) => break Err(E::from(err)),
                }
            }
            if shutdown.load(Ordering::Acquire) {
                break Ok(SessionExit::Shutdown);
            }
            if let Err(err) = poller.wait(&mut events, wait_timeout) {
                break Err(E::from(err));
            }
            let mut stream_ready = false;
            for ev in &events {
                if ev.token == TOK_WAKE {
                    if let Some(wfd) = active_wake_fd {
                        let _ = drain_wake_fd(wfd);
                        if ev.hangup {
                            let _ = poller.deregister(wfd);
                            active_wake_fd = None;
                        }
                    }
                } else if ev.token == TOK_STREAM && (ev.readable || ev.hangup) {
                    stream_ready = true;
                }
            }
            if shutdown.load(Ordering::Acquire) {
                break Ok(SessionExit::Shutdown);
            }
            if !stream_ready {
                continue;
            }
            match self.next_event() {
                Ok(HostEvent::Exit(exit)) => break Ok(exit),
                Ok(ev) => match on_step(self, HostStep::Event(ev))? {
                    StepAction::Exit(exit) => break Ok(exit),
                    StepAction::Continue | StepAction::Wait(_) => {}
                },
                Err(err) => break Err(E::from(err)),
            }
        };

        let _ = poller.deregister(stream_fd);
        if let Some(wfd) = active_wake_fd {
            let _ = poller.deregister(wfd);
        }
        let wakeups = poller.wakeups();
        exit_res.map(|exit| ReactorOutcome { exit, wakeups })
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
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| CtlError::InvalidFrame("host rpc slot mutex poisoned".into()))?;
        *guard = Some(host);
        Ok(())
    }

    /// Removes and returns the currently installed [`DaemonHost`], if any.
    pub fn take(&self) -> Option<DaemonHost<S>> {
        self.inner.lock().ok().and_then(|mut g| g.take())
    }

    /// Executes `f` with a mutable borrow of the installed [`DaemonHost`].
    pub fn with_host<R>(&self, f: impl FnOnce(&mut DaemonHost<S>) -> R) -> Result<R, CtlError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| CtlError::InvalidFrame("host rpc slot mutex poisoned".into()))?;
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
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| CtlError::InvalidFrame("host rpc slot mutex poisoned".into()))?;
        let host = guard.as_mut().ok_or_else(|| {
            CtlError::stream(
                ErrorCode::Unavailable,
                "control-plane daemon session is not currently connected",
            )
        })?;
        host.call(method, params)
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
}
