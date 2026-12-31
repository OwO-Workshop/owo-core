//! Opt-in Tokio async control-plane adapter (`feature = "tokio"`).
//!
//! Default features of `owo-ctl` remain 100% zero-async so Zone B1 sync binaries incur zero Tokio
//! dependencies. Async apps (`apps/owo-print`, `apps/owo-osrs`) opt into `owo-ctl/tokio` to share
//! cancel-safe exact-boundary `u32 BE` framing, verified connect + cold `launchd` post-`hello`
//! re-verification, `SCM_RIGHTS` `stream.open` draining, `SyncCursor` tracking, `ReconnectMachine`
//! + `EVFILT_VNODE` async directory wake, and full-duplex session hosting.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io;
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, Interest};
use tokio::net::UnixStream;
use tokio::sync::watch;

use crate::client::{SyncCursor, SyncStep, validate_hello_negotiation};
use crate::clock::{Clock, UptimeClock};
use crate::codec::{check_json_depth, validate_frame_len};
use crate::error::{CtlError, ErrorCode, ErrorObject};
pub use crate::host::resolve_stream_fd_kind;
use crate::host::{
    DaemonSessionState, EventSubscribeSyncOutcome, HostEvent, MAX_PENDING_INBOUND_ITEMS,
    PendingHostItem, PendingStreamOpen, ResyncSnapshot, StateWatchSyncOutcome,
    apply_events_subscribe_result, build_applied_config_publish_map, build_event_subscribe_map,
    build_state_watch_map, extract_resync_config,
};
use crate::io_poll::DirWatcher;
use crate::model::{
    Envelope, HelloParams, HelloResult, RegisterParams, RegisterResult, StateWatchResult,
    StreamOpenNotify,
};
use crate::operate::{
    ConfigApplyTracker, ForwardedServiceCall, IdempotencyAbortGuard, IdempotencyDecision,
    IdempotencyReservation, IdempotencyTable,
};
use crate::peer::{
    PeerAuthPolicy, VerifiedPeer, is_launchd_socket_activation_peer,
    resolve_current_build_peer_auth, verify_client_peer_with_policy,
};
use crate::reconnect::{
    BackoffConfig, DaemonStepError, ReconnectMachine, RunnerExit, SessionExit,
    clamp_drain_reconnect_ms, is_conflict_error, parse_hub_draining_reconnect_ms,
};
use crate::stream::{StreamFdKind, drain_stream_fd, recv_stream_fd};
use crate::transport::connect_verified_with_policy;
use crate::{MAX_FRAME_BYTES, MAX_INFLIGHT_REQUESTS, MAX_JSON_DEPTH};

/// Default timeout for draining unexpected `stream.open` `SCM_RIGHTS` FDs.
pub const DEFAULT_STREAM_FD_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Optional cold-`launchd` re-verifier injected by tests.
type CustomReverify = Box<dyn FnOnce(&PeerAuthPolicy) -> Result<VerifiedPeer, CtlError> + Send>;

/// Validates a raw frame payload's framing envelope: non-empty, no trailing CR/LF, UTF-8,
/// and `MAX_JSON_DEPTH`. Full JSON parse is left to typed envelope readers.
pub fn validate_raw_payload_bytes(buf: &[u8]) -> Result<(), CtlError> {
    if buf.is_empty() {
        return Err(CtlError::InvalidFrame(
            "zero-length payload is forbidden".into(),
        ));
    }
    if matches!(buf.last(), Some(b'\n' | b'\r')) {
        return Err(CtlError::InvalidFrame(
            "trailing CR/LF is forbidden on wire frames".into(),
        ));
    }
    let _ = std::str::from_utf8(buf)
        .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
    check_json_depth(buf, MAX_JSON_DEPTH)?;
    Ok(())
}

/// Validates and decodes a `u32 BE` JSON frame payload enforcing non-empty, no trailing CR/LF,
/// UTF-8, and `MAX_JSON_DEPTH`.
pub fn decode_json_payload(buf: &[u8]) -> Result<Value, CtlError> {
    validate_raw_payload_bytes(buf)?;
    serde_json::from_slice(buf)
        .map_err(|err| CtlError::InvalidFrame(format!("invalid JSON frame: {err}")))
}

/// Writes a single `u32 BE` length-prefixed JSON [`Value`] validated via `owo_ctl::codec`.
pub async fn write_json_frame_async<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| CtlError::InvalidFrame(format!("serialize JSON frame: {err}")))?;
    write_raw_frame_async(writer, &bytes, max_frame_bytes).await
}

/// Writes a strongly-typed [`Envelope`] as a `u32 BE` length-prefixed JSON frame.
pub async fn write_envelope_async<W: AsyncWrite + Unpin>(
    writer: &mut W,
    env: &Envelope,
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    let val = serde_json::to_value(env)
        .map_err(|err| CtlError::InvalidFrame(format!("serialize envelope: {err}")))?;
    write_json_frame_async(writer, &val, max_frame_bytes).await
}

/// Cancel-safe exact-boundary `u32 BE` JSON frame reader for `tokio::select!`.
///
/// Reads only the exact 4-byte length header and exact `len`-byte JSON payload so bytes
/// following a `stream.open` notification (4-byte `stream_id` tag + `SCM_RIGHTS` FD) are never
/// over-read or desynchronized.
#[derive(Debug)]
pub struct AsyncFrameReader {
    header: [u8; 4],
    header_pos: usize,
    body: Vec<u8>,
    body_pos: usize,
    max_frame_bytes: usize,
}

impl Default for AsyncFrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncFrameReader {
    /// Creates a reader capped at [`MAX_FRAME_BYTES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_frame_bytes(MAX_FRAME_BYTES)
    }

    /// Creates a reader capped at `max_frame_bytes` (clamped to [`MAX_FRAME_BYTES`]).
    #[must_use]
    pub fn with_max_frame_bytes(max_frame_bytes: usize) -> Self {
        Self {
            header: [0u8; 4],
            header_pos: 0,
            body: Vec::new(),
            body_pos: 0,
            max_frame_bytes: max_frame_bytes.min(MAX_FRAME_BYTES),
        }
    }

    /// Updates the maximum permitted payload length (clamped to [`MAX_FRAME_BYTES`]).
    pub fn set_max_frame_bytes(&mut self, max_frame_bytes: usize) {
        self.max_frame_bytes = max_frame_bytes.min(MAX_FRAME_BYTES);
    }

    /// Reads the next complete JSON [`Value`] frame, returning `Ok(None)` on clean 0-byte EOF.
    ///
    /// Cancel-safe: dropping the future mid-read preserves partial header/body progress across
    /// `tokio::select!` iterations.
    pub async fn next_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Value>, CtlError> {
        let Some(payload) = self.next_raw_payload(reader).await? else {
            return Ok(None);
        };
        let val = serde_json::from_slice(&payload)
            .map_err(|err| CtlError::InvalidFrame(format!("invalid JSON frame: {err}")))?;
        Ok(Some(val))
    }

    /// Reads and decodes the next strongly-typed [`Envelope`], returning `Ok(None)` on clean EOF.
    pub async fn next_envelope<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Envelope>, CtlError> {
        let Some(val) = self.next_frame(reader).await? else {
            return Ok(None);
        };
        let env: Envelope = serde_json::from_value(val)
            .map_err(|err| CtlError::InvalidFrame(format!("invalid envelope: {err}")))?;
        Ok(Some(env))
    }

    /// Reads the next validated JSON payload bytes 1:1, returning `Ok(None)` on clean EOF.
    ///
    /// Used by stdio bridges that must relay exact wire bytes without re-serializing JSON.
    pub async fn next_raw_payload<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Vec<u8>>, CtlError> {
        loop {
            if self.header_pos < 4 {
                let n = reader
                    .read(&mut self.header[self.header_pos..])
                    .await
                    .map_err(|err| CtlError::io("async read frame header", err))?;
                if n == 0 {
                    if self.header_pos == 0 {
                        return Ok(None);
                    }
                    self.header_pos = 0;
                    return Err(CtlError::InvalidFrame(
                        "unexpected EOF mid-frame header".into(),
                    ));
                }
                self.header_pos += n;
                if self.header_pos == 4 {
                    let raw_len = u32::from_be_bytes(self.header);
                    let len = match validate_frame_len(raw_len, self.max_frame_bytes) {
                        Ok(len) => len,
                        Err(err) => {
                            self.header_pos = 0;
                            return Err(err);
                        }
                    };
                    self.body.resize(len, 0);
                    self.body_pos = 0;
                }
                continue;
            }
            if self.body_pos < self.body.len() {
                let n = reader
                    .read(&mut self.body[self.body_pos..])
                    .await
                    .map_err(|err| CtlError::io("async read frame body", err))?;
                if n == 0 {
                    self.header_pos = 0;
                    self.body.clear();
                    self.body_pos = 0;
                    return Err(CtlError::InvalidFrame(
                        "unexpected EOF mid-frame payload".into(),
                    ));
                }
                self.body_pos += n;
                continue;
            }
            let payload = std::mem::take(&mut self.body);
            self.header_pos = 0;
            self.body_pos = 0;
            validate_raw_payload_bytes(&payload)?;
            return Ok(Some(payload));
        }
    }
}

/// Writes a validated raw JSON payload as a `u32 BE` length-prefixed frame.
pub async fn write_raw_frame_async<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    if payload.is_empty() {
        return Err(CtlError::InvalidFrame(
            "zero-length payload is forbidden".into(),
        ));
    }
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    let len = u32::try_from(payload.len()).map_err(|_| CtlError::FrameTooLarge {
        len: payload.len(),
        max: cap,
    })?;
    let _ = validate_frame_len(len, cap)?;
    writer
        .write_all(&len.to_be_bytes())
        .await
        .map_err(|err| CtlError::io("async write frame header", err))?;
    writer
        .write_all(payload)
        .await
        .map_err(|err| CtlError::io("async write frame payload", err))?;
    writer
        .flush()
        .await
        .map_err(|err| CtlError::io("async flush frame", err))?;
    Ok(())
}

/// Bridges a synchronous non-blocking `RawFd` read operation (such as `recv_stream_fd` or
/// `drain_stream_fd`) onto Tokio's async socket readiness reactor.
pub async fn try_ctl_read_async<T>(
    stream: &UnixStream,
    mut op: impl FnMut(RawFd) -> Result<T, CtlError>,
) -> Result<T, CtlError> {
    loop {
        stream
            .readable()
            .await
            .map_err(|err| CtlError::io("UnixStream::readable", err))?;
        let mut ctl_err: Option<CtlError> = None;
        let res = stream.try_io(Interest::READABLE, || match op(stream.as_raw_fd()) {
            Ok(val) => Ok(val),
            Err(CtlError::Timeout(_)) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Err(err) => {
                ctl_err = Some(err);
                Err(io::Error::other("owo-ctl stream read failed"))
            }
        });
        match res {
            Ok(val) => return Ok(val),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => {
                if let Some(ctl) = ctl_err {
                    return Err(ctl);
                }
                return Err(CtlError::io("UnixStream::try_io", err));
            }
        }
    }
}

/// Resolves the build-appropriate [`PeerAuthPolicy`] off the Tokio executor thread so
/// `Security.framework` queries never block async workers.
pub async fn default_peer_auth_policy_async() -> Result<PeerAuthPolicy, CtlError> {
    tokio::task::spawn_blocking(|| Ok(resolve_current_build_peer_auth()?.peer_policy))
        .await
        .map_err(|err| CtlError::PeerAuth(format!("peer-auth policy task join error: {err}")))?
}

/// Executes an async `service.call` handler behind a shared [`IdempotencyTable`] with RAII
/// [`IdempotencyAbortGuard`] cleanup on task cancellation or panic, returning the framed
/// `ResOk` or `ResErr` [`Envelope`].
pub async fn dispatch_service_call_async<F, Fut>(
    idempotency: &Arc<Mutex<IdempotencyTable>>,
    id: u64,
    call: ForwardedServiceCall,
    handler: F,
) -> Envelope
where
    F: FnOnce(ForwardedServiceCall) -> Fut,
    Fut: Future<Output = Result<Map<String, Value>, ErrorObject>>,
{
    let clock = UptimeClock::new();
    let now_ms = clock.now_ms();
    let token: Option<IdempotencyReservation> = if let Some(key) = call.idempotency_key.as_deref() {
        let mut guard = idempotency.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.begin(
            &call.caller_identity(),
            &call.action,
            key,
            &call.arguments,
            now_ms,
        ) {
            IdempotencyDecision::Execute(tok) => Some(tok),
            IdempotencyDecision::ReplayOk(cached) => return Envelope::ResOk { id, result: cached },
            IdempotencyDecision::ReplayErr(err_obj)
            | IdempotencyDecision::Conflict(err_obj)
            | IdempotencyDecision::InFlight(err_obj) => {
                return Envelope::ResErr { id, error: err_obj };
            }
        }
    } else {
        None
    };

    let mut abort_guard = IdempotencyAbortGuard::new(Arc::clone(idempotency), token);
    let outcome = handler(call).await;
    let done_ms = clock.now_ms();
    match outcome {
        Ok(result) => {
            abort_guard.complete_ok(result.clone(), done_ms);
            Envelope::ResOk { id, result }
        }
        Err(err_obj) => {
            abort_guard.complete_err(err_obj.clone(), done_ms);
            Envelope::ResErr { id, error: err_obj }
        }
    }
}

/// Pure cold-`launchd` post-`hello` peer re-verification helper (testable with a custom verifier).
pub fn reverify_post_hello_peer(
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
    reverify: impl FnOnce(&PeerAuthPolicy) -> Result<VerifiedPeer, CtlError>,
) -> Result<VerifiedPeer, CtlError> {
    if !is_launchd_socket_activation_peer(initial_peer.euid, initial_peer.pid) {
        return Ok(initial_peer.clone());
    }
    let refreshed = reverify(policy)?;
    if is_launchd_socket_activation_peer(refreshed.euid, refreshed.pid) {
        return Err(CtlError::PeerAuth(
            "cold launchd peer did not transition to user-UID daemon after hello handshake".into(),
        ));
    }
    if policy.verify_code_signing {
        let Some(ref sig) = refreshed.code_signing else {
            return Err(CtlError::PeerAuth(
                "post-handshake re-verification omitted required code-signing identity".into(),
            ));
        };
        if !sig.is_valid {
            return Err(CtlError::PeerAuth(
                "post-handshake peer has invalid code signature".into(),
            ));
        }
        if sig.signing_identifier.as_deref().unwrap_or("").is_empty() {
            return Err(CtlError::PeerAuth(
                "post-handshake peer lacks kSecCodeInfoIdentifier".into(),
            ));
        }
        if let Some(ref required_team) = policy.required_team_id
            && !required_team.is_empty()
            && (sig.is_adhoc || sig.team_identifier.as_deref() != Some(required_team.as_str()))
        {
            return Err(CtlError::PeerAuth(format!(
                "post-handshake peer failed Team-ID check (expected {required_team})"
            )));
        }
    }
    Ok(refreshed)
}

/// Re-verifies a cold `launchd` (`euid == 0 && pid == 1`) peer after `hello` completes via
/// `F_DUPFD_CLOEXEC` + `spawn_blocking` so the Tokio runtime thread never blocks on
/// `Security.framework`.
pub async fn reverify_post_hello_peer_async(
    stream: &UnixStream,
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, CtlError> {
    if !is_launchd_socket_activation_peer(initial_peer.euid, initial_peer.pid) {
        return Ok(initial_peer.clone());
    }
    // SAFETY: `F_DUPFD_CLOEXEC` atomically duplicates a live socket descriptor with `FD_CLOEXEC`.
    let dup_raw = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw < 0 {
        return Err(CtlError::io(
            "fcntl(F_DUPFD_CLOEXEC)",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: `dup_raw` is a fresh descriptor returned by `fcntl`.
    let dup_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };
    let peer_clone = initial_peer.clone();
    let policy_clone = policy.clone();
    tokio::task::spawn_blocking(move || {
        reverify_post_hello_peer(&peer_clone, &policy_clone, |p| {
            verify_client_peer_with_policy(dup_fd.as_raw_fd(), p)
        })
    })
    .await
    .map_err(|err| CtlError::PeerAuth(format!("peer re-verification task join error: {err}")))?
}

/// Connects to `socket_path` with `policy` on `spawn_blocking`, clears blocking timeouts,
/// sets `O_NONBLOCK`, and converts the verified socket into a [`tokio::net::UnixStream`].
pub async fn connect_verified_async(
    socket_path: &Path,
    timeout: Duration,
    policy: &PeerAuthPolicy,
) -> Result<(UnixStream, VerifiedPeer), CtlError> {
    let path = socket_path.to_path_buf();
    let policy = policy.clone();
    let (std_stream, peer) = tokio::task::spawn_blocking(move || {
        let (stream, peer) = connect_verified_with_policy(&path, timeout, &policy)?;
        stream
            .set_read_timeout(None)
            .map_err(|err| CtlError::io("clear read timeout", err))?;
        stream
            .set_write_timeout(None)
            .map_err(|err| CtlError::io("clear write timeout", err))?;
        stream
            .set_nonblocking(true)
            .map_err(|err| CtlError::io("set_nonblocking", err))?;
        Ok::<_, CtlError>((stream, peer))
    })
    .await
    .map_err(|err| CtlError::InvalidFrame(format!("connect task join error: {err}")))??;

    let stream = UnixStream::from_std(std_stream)
        .map_err(|err| CtlError::io("tokio::net::UnixStream::from_std", err))?;
    Ok((stream, peer))
}

async fn sleep_or_shutdown(delay: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    let mut stop = pin!(shutdown.wait_for(|&v| v));
    let mut timer = pin!(tokio::time::sleep(delay));
    poll_fn(|cx| {
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(true);
        }
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(false);
        }
        Poll::Pending
    })
    .await
}

/// Waits asynchronously for either `delay` or an `EVFILT_VNODE` change on `socket_path`'s parent
/// directory (macOS `AsyncFd` over `DirWatcher`), waking immediately on `shutdown`.
///
/// When woken early by an `EVFILT_VNODE` directory event, applies seeded `50..=300 ms` wake
/// jitter from `machine` (interruptible by `shutdown`). Returns `true` if `shutdown` triggered.
pub async fn wait_backoff_or_dir_event_async(
    machine: &mut ReconnectMachine,
    delay: Duration,
    socket_path: Option<&Path>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if *shutdown.borrow() {
        return true;
    }

    #[cfg(target_os = "macos")]
    let async_dir_watcher = socket_path
        .and_then(Path::parent)
        .and_then(|dir| DirWatcher::new(dir).ok())
        .and_then(|watcher| {
            // SAFETY: `DirWatcher` exclusively owns its kqueue `OwnedFd` for the full lifetime of
            // `AsyncFd<DirWatcher>` and never closes or transfers the descriptor while registered.
            // Register strictly `Interest::READABLE` because `EVFILT_WRITE` on a kqueue fd is `EINVAL`.
            unsafe { tokio::io::unix::AsyncFd::register_with_interest(watcher, Interest::READABLE) }
                .ok()
        });

    #[cfg(target_os = "macos")]
    let woken_by_dir = if let Some(afd) = async_dir_watcher {
        enum WaitOutcome {
            Shutdown,
            TimedOut,
            DirChanged,
            WatcherError,
        }
        let outcome = {
            let mut stop = pin!(shutdown.wait_for(|&v| v));
            let mut timer = pin!(tokio::time::sleep(delay));
            let mut dir_ready = pin!(afd.readable());
            poll_fn(|cx| {
                if stop.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(WaitOutcome::Shutdown);
                }
                if let Poll::Ready(res) = dir_ready.as_mut().poll(cx) {
                    if let Ok(mut guard) = res {
                        guard.clear_ready();
                        return Poll::Ready(WaitOutcome::DirChanged);
                    }
                    return Poll::Ready(WaitOutcome::WatcherError);
                }
                if timer.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(WaitOutcome::TimedOut);
                }
                Poll::Pending
            })
            .await
        };
        match outcome {
            WaitOutcome::Shutdown => return true,
            WaitOutcome::TimedOut => return false,
            WaitOutcome::WatcherError => return sleep_or_shutdown(delay, shutdown).await,
            WaitOutcome::DirChanged => true,
        }
    } else {
        return sleep_or_shutdown(delay, shutdown).await;
    };

    #[cfg(not(target_os = "macos"))]
    let woken_by_dir = {
        let _ = socket_path;
        return sleep_or_shutdown(delay, shutdown).await;
    };

    if woken_by_dir {
        machine.on_dir_event();
        if let Some(jitter) = machine.next_wake_jitter()
            && sleep_or_shutdown(jitter, shutdown).await
        {
            return true;
        }
    }
    *shutdown.borrow()
}

/// Transport capability trait implemented for production [`tokio::net::UnixStream`] (full
/// `SCM_RIGHTS` FD handoff + cold-`launchd` `LOCAL_PEERTOKEN` re-verification) and in-memory
/// [`tokio::io::DuplexStream`] (deterministic Tier 1 unit tests).
pub trait AsyncCtlStream: AsyncRead + AsyncWrite + Unpin + Send {
    /// Receives a 4-byte big-endian `stream_id` tag and 1 `SCM_RIGHTS` FD before `deadline`,
    /// returning `Ok(None)` on in-memory transports that do not support FD passing.
    fn recv_stream_fd_async(
        &self,
        kind: StreamFdKind,
        deadline: tokio::time::Instant,
    ) -> impl Future<Output = Result<Option<([u8; 4], OwnedFd)>, CtlError>> + Send;

    /// Drains a 4-byte big-endian `stream_id` tag and 1 unexpected `SCM_RIGHTS` FD before
    /// `deadline`, returning `Ok(None)` on in-memory transports.
    fn drain_stream_fd_async(
        &self,
        kind: StreamFdKind,
        deadline: tokio::time::Instant,
    ) -> impl Future<Output = Result<Option<u32>, CtlError>> + Send;

    /// Performs post-`hello` cold-`launchd` peer re-verification on OS Unix sockets.
    fn reverify_post_hello<'a>(
        &'a self,
        initial_peer: &'a VerifiedPeer,
        policy: &'a PeerAuthPolicy,
    ) -> impl Future<Output = Result<VerifiedPeer, CtlError>> + Send + 'a;
}

impl AsyncCtlStream for UnixStream {
    async fn recv_stream_fd_async(
        &self,
        kind: StreamFdKind,
        deadline: tokio::time::Instant,
    ) -> Result<Option<([u8; 4], OwnedFd)>, CtlError> {
        let mut tag = [0u8; 4];
        let (n, fd) = tokio::time::timeout_at(
            deadline,
            try_ctl_read_async(self, |raw| recv_stream_fd(raw, &mut tag, kind)),
        )
        .await
        .map_err(|_| {
            CtlError::Timeout("timed out receiving stream.open SCM_RIGHTS FD".into())
        })??;
        if n != 4 {
            drop(fd);
            return Err(CtlError::InvalidFrame(format!(
                "expected 4-byte stream_id tag on SCM_RIGHTS handoff, got {n} B"
            )));
        }
        Ok(Some((tag, fd)))
    }

    async fn drain_stream_fd_async(
        &self,
        kind: StreamFdKind,
        deadline: tokio::time::Instant,
    ) -> Result<Option<u32>, CtlError> {
        let drained_id = tokio::time::timeout_at(
            deadline,
            try_ctl_read_async(self, |raw| drain_stream_fd(raw, kind)),
        )
        .await
        .map_err(|_| {
            CtlError::Timeout("timed out draining unexpected stream.open SCM_RIGHTS FD".into())
        })??;
        Ok(Some(drained_id))
    }

    async fn reverify_post_hello<'a>(
        &'a self,
        initial_peer: &'a VerifiedPeer,
        policy: &'a PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        reverify_post_hello_peer_async(self, initial_peer, policy).await
    }
}

impl AsyncCtlStream for DuplexStream {
    async fn recv_stream_fd_async(
        &self,
        _kind: StreamFdKind,
        _deadline: tokio::time::Instant,
    ) -> Result<Option<([u8; 4], OwnedFd)>, CtlError> {
        Ok(None)
    }

    async fn drain_stream_fd_async(
        &self,
        _kind: StreamFdKind,
        _deadline: tokio::time::Instant,
    ) -> Result<Option<u32>, CtlError> {
        Ok(None)
    }

    async fn reverify_post_hello<'a>(
        &'a self,
        initial_peer: &'a VerifiedPeer,
        _policy: &'a PeerAuthPolicy,
    ) -> Result<VerifiedPeer, CtlError> {
        if is_launchd_socket_activation_peer(initial_peer.euid, initial_peer.pid) {
            return Err(CtlError::PeerAuth(
                "cold launchd peer cannot be re-verified on an in-memory duplex stream".into(),
            ));
        }
        Ok(initial_peer.clone())
    }
}

struct PendingStreamOpenRead {
    notify: StreamOpenNotify,
    kind: StreamFdKind,
    drain_only: bool,
    deadline: tokio::time::Instant,
}

/// Full-duplex async `owod.sock` control-plane session host powered by Tokio.
///
/// Mirrors [`crate::DaemonHost`] with `SyncCursor` tracking, owner-side [`IdempotencyTable`],
/// [`ConfigApplyTracker`], cursor-aware `state.watch`/`events.subscribe`/resync helpers, and
/// cancel-safe unified `SCM_RIGHTS` [`HostEvent::StreamOpen`] delivery across both outbound
/// [`Self::call`] and idle [`Self::next_event`] waits.
pub struct TokioDaemonHost<S = UnixStream> {
    stream: S,
    reader: AsyncFrameReader,
    peer: VerifiedPeer,
    hello: HelloResult,
    register: Option<RegisterResult>,
    cursor: SyncCursor,
    idempotency: Arc<Mutex<IdempotencyTable>>,
    config_tracker: ConfigApplyTracker,
    max_frame_bytes: usize,
    next_odd_id: u64,
    pending_items: VecDeque<PendingHostItem>,
    pending_req_count: usize,
    pending_stream_open_read: Option<PendingStreamOpenRead>,
    pending_exit: Option<SessionExit>,
    drain_unexpected_stream_fds: bool,
}

/// RAII guard that persists [`TokioDaemonHost`] session state (`SyncCursor`, `IdempotencyTable`,
/// `ConfigApplyTracker`) back into a [`DaemonSessionState`] on drop — including early `?`,
/// `tokio::select!` cancellation, or panic — unless [`Self::disarm`] is called to transfer the
/// host into the next lifecycle phase.
pub struct SessionStateSaveGuard<'a, S = UnixStream> {
    host: &'a mut TokioDaemonHost<S>,
    state: &'a mut DaemonSessionState,
    armed: bool,
}

impl<S> SessionStateSaveGuard<'_, S> {
    /// Disarms the guard without saving state (e.g., when post-`hello` initialization succeeds and
    /// ownership of the host moves into the serve phase).
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl<S> Deref for SessionStateSaveGuard<'_, S> {
    type Target = TokioDaemonHost<S>;

    fn deref(&self) -> &Self::Target {
        self.host
    }
}

impl<S> DerefMut for SessionStateSaveGuard<'_, S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.host
    }
}

impl<S> Drop for SessionStateSaveGuard<'_, S> {
    fn drop(&mut self) {
        if self.armed {
            self.host.save_session_state(self.state);
        }
    }
}

impl<S> TokioDaemonHost<S> {
    /// Saves updated `cursor` and `config_tracker` back into `state` for continuity across
    /// `hub.draining` and hub restarts while leaving the shared `IdempotencyTable` handle
    /// live in `state` so in-flight async tasks never settle into an orphaned `Arc`.
    pub fn save_session_state(&mut self, state: &mut DaemonSessionState) {
        state.cursor = self.cursor.clone();
        state.config_tracker = std::mem::take(&mut self.config_tracker);
    }

    /// Creates an RAII [`SessionStateSaveGuard`] that automatically calls
    /// [`Self::save_session_state`] when dropped (including on `?` or `tokio::select!`
    /// cancellation) unless [`SessionStateSaveGuard::disarm`]ed.
    #[must_use]
    pub fn state_save_guard<'a>(
        &'a mut self,
        state: &'a mut DaemonSessionState,
    ) -> SessionStateSaveGuard<'a, S> {
        SessionStateSaveGuard {
            host: self,
            state,
            armed: true,
        }
    }
}

impl TokioDaemonHost<UnixStream> {
    /// Connects to `socket_path` with `policy`, executes `hello` within `timeout` (enforcing
    /// cold `launchd` post-`hello` `LOCAL_PEERTOKEN` re-verification), and reconciles `cursor`.
    pub async fn connect(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        let (stream, peer) = connect_verified_async(socket_path, timeout, policy).await?;
        tokio::time::timeout(timeout, Self::from_stream(stream, peer, policy, hello, cursor))
            .await
            .map_err(|_| CtlError::Timeout("timed out awaiting hello handshake".into()))?
    }

    /// Connects with `state.cursor` and restores `state.idempotency` and `state.config_tracker`
    /// only after `hello` succeeds, leaving `state` untouched on connect or handshake failure.
    pub async fn connect_with_state(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        state: &mut DaemonSessionState,
    ) -> Result<Self, CtlError> {
        let mut host =
            Self::connect(socket_path, timeout, policy, hello, state.cursor.clone()).await?;
        host.restore_session_state(state);
        Ok(host)
    }
}

impl<S: AsyncCtlStream> TokioDaemonHost<S> {
    /// Performs `hello` + cold `launchd` re-verification on an already-connected async stream
    /// (enabling Tier 1 conformance tests over `UnixStream::pair()` or `tokio::io::duplex()`).
    pub async fn from_stream(
        stream: S,
        peer: VerifiedPeer,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        Self::from_stream_with_reverify(stream, peer, policy, hello, cursor, None).await
    }

    /// Performs `hello` on `stream` with `state.cursor` and restores `state.idempotency` and
    /// `state.config_tracker` once `hello` succeeds.
    pub async fn from_stream_with_state(
        stream: S,
        peer: VerifiedPeer,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        state: &mut DaemonSessionState,
    ) -> Result<Self, CtlError> {
        let mut host =
            Self::from_stream(stream, peer, policy, hello, state.cursor.clone()).await?;
        host.restore_session_state(state);
        Ok(host)
    }

    /// Performs `hello` on `stream` using an optional custom cold-`launchd` re-verifier (test seam).
    pub async fn from_stream_with_reverify(
        mut stream: S,
        initial_peer: VerifiedPeer,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        mut cursor: SyncCursor,
        custom_reverify: Option<CustomReverify>,
    ) -> Result<Self, CtlError> {
        hello.validate()?;
        let mut reader = AsyncFrameReader::new();
        let hello_val = serde_json::to_value(hello)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize hello: {err}")))?;
        let Value::Object(hello_map) = hello_val else {
            return Err(CtlError::InvalidFrame(
                "hello params did not serialize to object".into(),
            ));
        };
        let req = Envelope::Req {
            id: 1,
            method: "hello".to_owned(),
            params: hello_map,
        };
        write_envelope_async(&mut stream, &req, MAX_FRAME_BYTES).await?;

        let hello_res_map = loop {
            let env = reader.next_envelope(&mut stream).await?.ok_or_else(|| {
                CtlError::io(
                    "hello response",
                    io::Error::new(io::ErrorKind::UnexpectedEof, "EOF waiting for hello"),
                )
            })?;
            match env {
                Envelope::ResOk { id: 1, result } => break result,
                Envelope::ResErr { id: 1, error } => return Err(CtlError::Remote(error)),
                Envelope::Ping { ts_ms } => {
                    write_envelope_async(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES)
                        .await?;
                }
                Envelope::Pong { .. } => {}
                other => {
                    return Err(CtlError::InvalidFrame(format!(
                        "unexpected frame waiting for hello response: {other:?}"
                    )));
                }
            }
        };

        let hello_res: HelloResult = serde_json::from_value(Value::Object(hello_res_map))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid hello result: {err}")))?;
        validate_hello_negotiation(hello, &hello_res)?;

        let verified_peer = match custom_reverify {
            Some(reverify_fn) => reverify_post_hello_peer(&initial_peer, policy, reverify_fn)?,
            None => stream.reverify_post_hello(&initial_peer, policy).await?,
        };

        let max_frame_bytes = (hello_res.max_frame_bytes as usize).min(MAX_FRAME_BYTES);
        reader.set_max_frame_bytes(max_frame_bytes);
        let _ = cursor.on_reconnect(hello_res.hub_epoch);

        Ok(Self {
            stream,
            reader,
            peer: verified_peer,
            hello: hello_res,
            register: None,
            cursor,
            idempotency: Arc::new(Mutex::new(IdempotencyTable::default())),
            config_tracker: ConfigApplyTracker::new(),
            max_frame_bytes,
            next_odd_id: 3,
            pending_items: VecDeque::new(),
            pending_req_count: 0,
            pending_stream_open_read: None,
            pending_exit: None,
            drain_unexpected_stream_fds: true,
        })
    }

    /// Configures whether unexpected `SCM_RIGHTS` `stream.open` FDs are automatically drained
    /// (`true` by default; set `false` for daemons accepting `HostEvent::StreamOpen`).
    pub fn set_drain_unexpected_stream_fds(&mut self, drain: bool) {
        self.drain_unexpected_stream_fds = drain;
    }

    /// Returns the verified peer credentials (post-`launchd` re-verification).
    #[must_use]
    pub const fn peer(&self) -> &VerifiedPeer {
        &self.peer
    }

    /// Returns the negotiated [`HelloResult`].
    #[must_use]
    pub const fn hello(&self) -> &HelloResult {
        &self.hello
    }

    /// Returns the [`RegisterResult`] once registered.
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

    /// Returns a mutable borrow of the owned [`SyncCursor`].
    pub fn cursor_mut(&mut self) -> &mut SyncCursor {
        &mut self.cursor
    }

    /// Returns a cloneable handle to the shared owner-side [`IdempotencyTable`] for spawned
    /// concurrent `service.call` tasks.
    #[must_use]
    pub fn idempotency_handle(&self) -> Arc<Mutex<IdempotencyTable>> {
        Arc::clone(&self.idempotency)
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

    /// Attaches `state`'s persistent shared `IdempotencyTable` handle and moves `config_tracker`
    /// into this host while preserving the post-`hello` reconciled [`SyncCursor`].
    pub fn restore_session_state(&mut self, state: &mut DaemonSessionState) {
        self.idempotency = state.shared_idempotency_handle();
        self.config_tracker = std::mem::take(&mut state.config_tracker);
    }

    /// Borrows the underlying async transport stream.
    #[must_use]
    pub const fn stream(&self) -> &S {
        &self.stream
    }

    /// Returns `true` when buffered inbound frames, pre-received streams, an in-progress
    /// `stream.open` FD read, or a pending session exit are queued.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending_items.is_empty()
            || self.pending_stream_open_read.is_some()
            || self.pending_exit.is_some()
    }

    /// Takes any pending [`SessionExit`] recorded while an outbound [`Self::call`] was
    /// interrupted by `hub.draining`, `lifecycle.quit`, or peer EOF.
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

    /// Shuts down the write half of the underlying stream cleanly.
    pub async fn shutdown(&mut self) {
        let _ = self.stream.shutdown().await;
    }

    fn allocate_odd_id(&mut self) -> Result<u64, CtlError> {
        let id = self.next_odd_id;
        self.next_odd_id = id
            .checked_add(2)
            .ok_or_else(|| CtlError::InvalidFrame("client request id overflow".into()))?;
        Ok(id)
    }

    /// Registers `register` (`service.register`) via full-duplex [`Self::call`].
    pub async fn register(
        &mut self,
        register: &RegisterParams,
    ) -> Result<&RegisterResult, CtlError> {
        register.validate()?;
        let val = serde_json::to_value(register)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize register: {err}")))?;
        let Value::Object(map) = val else {
            return Err(CtlError::InvalidFrame(
                "register params did not serialize to object".into(),
            ));
        };
        let res_map = self.call("service.register", map).await?;
        let res: RegisterResult = serde_json::from_value(Value::Object(res_map))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid register result: {err}")))?;
        Ok(self.register.insert(res))
    }

    /// Sends an [`Envelope`] on the connection.
    pub async fn send_envelope(&mut self, env: &Envelope) -> Result<(), CtlError> {
        write_envelope_async(&mut self.stream, env, self.max_frame_bytes).await
    }

    /// Sends a `service.call` reply envelope, translating per-request [`CtlError::FrameTooLarge`]
    /// into a bounded `ResErr(FRAME_TOO_LARGE)` on the same request ID without tearing down the
    /// control session.
    pub async fn write_service_reply(&mut self, reply: &Envelope) -> Result<(), CtlError> {
        match self.send_envelope(reply).await {
            Ok(()) => Ok(()),
            Err(CtlError::FrameTooLarge { len, max }) => {
                let id = match reply {
                    Envelope::ResOk { id, .. } | Envelope::ResErr { id, .. } => *id,
                    _ => return Err(CtlError::FrameTooLarge { len, max }),
                };
                self.reply_err(
                    id,
                    ErrorObject::new(
                        ErrorCode::FrameTooLarge,
                        format!("response payload ({len} bytes) exceeds max_frame_bytes ({max})"),
                    ),
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    /// Sends a one-way `notify` frame.
    pub async fn send_notify(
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
        .await
    }

    /// Sends an outbound odd-ID request without waiting for its reply, returning the allocated
    /// request ID so the caller can correlate the matching [`HostEvent::Response`].
    pub async fn send_request(
        &mut self,
        method: impl Into<String>,
        params: Map<String, Value>,
    ) -> Result<u64, CtlError> {
        let id = self.allocate_odd_id()?;
        self.send_envelope(&Envelope::Req {
            id,
            method: method.into(),
            params,
        })
        .await?;
        Ok(id)
    }

    /// Replies to an inbound request with `ResOk`.
    pub async fn reply_ok(&mut self, id: u64, result: Map<String, Value>) -> Result<(), CtlError> {
        self.send_envelope(&Envelope::ResOk { id, result }).await
    }

    /// Replies to an inbound request with `ResErr`.
    pub async fn reply_err(&mut self, id: u64, error: ErrorObject) -> Result<(), CtlError> {
        self.send_envelope(&Envelope::ResErr { id, error }).await
    }

    /// Publishes `<service_id>.applied_config` to `StateTable` AFTER the product has successfully
    /// applied configuration revision `rev`, clearing any prior `config_apply_error`.
    pub async fn publish_config_applied(
        &mut self,
        service_id: &str,
        rev: u64,
    ) -> Result<(), CtlError> {
        let _ = self.config_tracker.record_applied(rev);
        self.send_applied_config_state(service_id).await
    }

    /// Advances `<service_id>.applied_config` on an unrelated `config.changed` rev bump ONLY when
    /// no prior `config_apply_error` is active (preserving visible drift until reload succeeds).
    pub async fn publish_unrelated_config_rev_if_clean(
        &mut self,
        service_id: &str,
        rev: u64,
    ) -> Result<(), CtlError> {
        if self
            .config_tracker
            .record_unrelated_rev_if_clean(rev)
            .is_none()
        {
            return Ok(());
        }
        self.send_applied_config_state(service_id).await
    }

    /// Publishes `<service_id>.applied_config` to `StateTable` with `config_apply_error` while
    /// keeping the previously applied `applied_config_rev` unchanged so config drift stays visible.
    pub async fn publish_config_apply_error(
        &mut self,
        service_id: &str,
        attempted_rev: Option<u64>,
        error_msg: &str,
    ) -> Result<(), CtlError> {
        let _ = self
            .config_tracker
            .record_apply_error(attempted_rev, error_msg);
        self.send_applied_config_state(service_id).await
    }

    async fn send_applied_config_state(&mut self, service_id: &str) -> Result<(), CtlError> {
        let map = build_applied_config_publish_map(&self.config_tracker, service_id)?;
        self.send_notify("state.publish", map).await
    }

    /// Executes `state.watch` carrying `(hub_epoch, since_seq)` from [`Self::cursor`]. When `owod`
    /// reports `resync_required: true`, automatically re-issues a full snapshot watch
    /// (`since_seq: None`) and updates the cursor to the returned `(hub_epoch, seq)`.
    pub async fn watch_state_with_cursor(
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
        let raw = self.call("state.watch", map).await?;
        let resync_required = raw
            .get("resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parsed: StateWatchResult = serde_json::from_value(Value::Object(raw))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid state.watch result: {err}")))?;

        if resync_required && since_seq.is_some() {
            let full_map = build_state_watch_map(service_id, key, host_id, None, None)?;
            let full_raw = self.call("state.watch", full_map).await?;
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

    /// Applies an `events.subscribe` result map to [`Self::cursor`] and queues any in-window
    /// `replayed_events` for ordered delivery through [`Self::next_event`] without clearing a
    /// pre-existing epoch-rollover `resync_required` flag.
    pub fn handle_events_subscribe_result(
        &mut self,
        raw: Map<String, Value>,
    ) -> Result<EventSubscribeSyncOutcome, CtlError> {
        let (outcome, queued) =
            apply_events_subscribe_result(&mut self.cursor, self.hello.hub_epoch, raw)?;
        for env in queued {
            self.push_pending_item(PendingHostItem::Frame(env))?;
        }
        Ok(outcome)
    }

    /// Sends a non-blocking `events.subscribe` carrying `(hub_epoch, since_seq)` from
    /// [`Self::cursor`]; correlate the reply via [`Self::handle_events_subscribe_result`].
    pub async fn send_events_subscribe_with_cursor(
        &mut self,
        topics: Vec<String>,
    ) -> Result<u64, CtlError> {
        let map = build_event_subscribe_map(&self.cursor, self.hello.hub_epoch, topics)?;
        self.send_request("events.subscribe", map).await
    }

    /// Executes `events.subscribe` carrying `(hub_epoch, since_seq)` from [`Self::cursor`],
    /// buffers any in-window `replayed_events` into the inbound queue for ordered delivery, and
    /// updates cursor tracking based on `(hub_epoch, seq, resync_required)`.
    pub async fn subscribe_events_with_cursor(
        &mut self,
        topics: Vec<String>,
    ) -> Result<EventSubscribeSyncOutcome, CtlError> {
        let map = build_event_subscribe_map(&self.cursor, self.hello.hub_epoch, topics)?;
        let raw = self.call("events.subscribe", map).await?;
        self.handle_events_subscribe_result(raw)
    }

    /// Executes full transition-gap recovery: issues full-snapshot `state.watch` (`since_seq: None`)
    /// for each filter in `watch_filters` (or skips state watch when empty) plus `config.get`,
    /// clearing `cursor.resync_required` ONLY when recovery succeeds cleanly.
    pub async fn resync_state_and_config(
        &mut self,
        watch_filters: &[(Option<String>, Option<String>)],
    ) -> Result<ResyncSnapshot, CtlError> {
        let mut state_entries = Vec::new();
        let mut latest_epoch = self.cursor.hub_epoch().or(self.hello.hub_epoch);
        let mut latest_seq: Option<u64> = None;

        for (svc, key) in watch_filters {
            let map = build_state_watch_map(svc.clone(), key.clone(), None, None, None)?;
            let raw = self.call("state.watch", map).await?;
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

        let cfg_res = self.call("config.get", Map::new()).await?;
        let (config, config_rev) = extract_resync_config(&cfg_res);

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

    /// Completes any in-progress `stream.open` `SCM_RIGHTS` read saved prior to cancellation,
    /// preserving exact `u32 BE` framing across `tokio::select!` drops.
    async fn finish_pending_stream_open_read(
        &mut self,
    ) -> Result<Option<PendingStreamOpen>, CtlError> {
        let Some((kind, drain_only, deadline)) = self
            .pending_stream_open_read
            .as_ref()
            .map(|p| (p.kind, p.drain_only, p.deadline))
        else {
            return Ok(None);
        };
        if drain_only {
            let drained = self.stream.drain_stream_fd_async(kind, deadline).await;
            let pending = self.pending_stream_open_read.take();
            let Some(drained_id) = drained? else {
                return Ok(None);
            };
            if let Some(p) = pending
                && drained_id != p.notify.stream_id
            {
                return Err(CtlError::InvalidFrame(
                    "stream.open SCM_RIGHTS tag mismatch".into(),
                ));
            }
            return Ok(None);
        }
        let received = self.stream.recv_stream_fd_async(kind, deadline).await;
        let pending = self.pending_stream_open_read.take();
        let Some((tag, fd)) = received? else {
            return Ok(None);
        };
        let Some(p) = pending else {
            drop(fd);
            return Ok(None);
        };
        if u32::from_be_bytes(tag) != p.notify.stream_id {
            drop(fd);
            return Err(CtlError::InvalidFrame(
                "stream.open SCM_RIGHTS tag mismatch".into(),
            ));
        }
        Ok(Some(PendingStreamOpen {
            notify: p.notify,
            tag,
            fd,
        }))
    }

    /// Parses a `stream.open` notify and arms `pending_stream_open_read` when an `SCM_RIGHTS` FD
    /// follows on the wire; returns `true` if the frame should pass through as raw
    /// `HostEvent::Notify` (in-band streams when not draining).
    fn prepare_stream_open(&mut self, params: &Map<String, Value>) -> Result<bool, CtlError> {
        let notify: StreamOpenNotify = serde_json::from_value(Value::Object(params.clone()))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid stream.open notify: {err}")))?;
        notify.validate()?;
        let Some(kind) = resolve_stream_fd_kind(&notify) else {
            return Ok(!self.drain_unexpected_stream_fds);
        };
        self.pending_stream_open_read = Some(PendingStreamOpenRead {
            notify,
            kind,
            drain_only: self.drain_unexpected_stream_fds,
            deadline: tokio::time::Instant::now() + DEFAULT_STREAM_FD_DRAIN_TIMEOUT,
        });
        Ok(false)
    }

    /// Executes a full-duplex async RPC over the persistent session, preserving interleaved
    /// inbound `Req`/`Notify`/`Res` frames and handling `SCM_RIGHTS` `stream.open` FDs identically
    /// to [`Self::next_event`].
    pub async fn call(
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
        if let Some(pending) = self.finish_pending_stream_open_read().await? {
            self.push_pending_item(PendingHostItem::StreamOpen(pending))?;
        }
        let req_id = self.send_request(method, params).await?;

        loop {
            if let Some(pending) = self.finish_pending_stream_open_read().await? {
                self.push_pending_item(PendingHostItem::StreamOpen(pending))?;
            }
            let env = match self.reader.next_envelope(&mut self.stream).await {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    let _ = self.pending_exit.get_or_insert(SessionExit::Disconnected);
                    return Err(CtlError::io(
                        format!("await '{method}' response"),
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!("EOF waiting for '{method}' response"),
                        ),
                    ));
                }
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
                    self.send_envelope(&Envelope::Pong { ts_ms }).await?;
                }
                Envelope::Pong { .. } => {}
                Envelope::Notify {
                    ref method,
                    ref params,
                    ..
                } if method == "hub.draining" => {
                    self.pending_exit = Some(SessionExit::Draining {
                        reconnect_after_ms: parse_hub_draining_reconnect_ms(params),
                    });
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
                    params,
                    seq,
                    ts_ms,
                } if method == "stream.open" => {
                    if self.prepare_stream_open(&params)? {
                        self.push_pending_item(PendingHostItem::Frame(Envelope::Notify {
                            method,
                            seq,
                            ts_ms,
                            params,
                        }))?;
                    } else if let Some(pending) = self.finish_pending_stream_open_read().await? {
                        self.push_pending_item(PendingHostItem::StreamOpen(pending))?;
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
                        )
                        .await?;
                    }
                }
                other => self.push_pending_item(PendingHostItem::Frame(other))?,
            }
        }
    }

    /// Receives the next buffered or wire [`HostEvent`] (cancel-safe in `tokio::select!`,
    /// including across `SCM_RIGHTS` `stream.open` FD handoffs).
    pub async fn next_event(&mut self) -> Result<HostEvent, CtlError> {
        loop {
            if let Some(pending) = self.finish_pending_stream_open_read().await? {
                return Ok(HostEvent::StreamOpen(pending));
            }
            let env = match self.pop_pending_item() {
                Some(PendingHostItem::StreamOpen(stream_open)) => {
                    return Ok(HostEvent::StreamOpen(stream_open));
                }
                Some(PendingHostItem::Frame(queued)) => queued,
                None => {
                    if let Some(exit) = self.pending_exit.take() {
                        return Ok(HostEvent::Exit(exit));
                    }
                    match self.reader.next_envelope(&mut self.stream).await {
                        Ok(Some(frame)) => frame,
                        Ok(None) => return Ok(HostEvent::Exit(SessionExit::Disconnected)),
                        Err(err) if err.is_peer_closed() => {
                            return Ok(HostEvent::Exit(SessionExit::Disconnected));
                        }
                        Err(err) => return Err(err),
                    }
                }
            };

            match env {
                Envelope::Ping { ts_ms } => {
                    self.send_envelope(&Envelope::Pong { ts_ms }).await?;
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
                        return Ok(HostEvent::Exit(SessionExit::Draining {
                            reconnect_after_ms: parse_hub_draining_reconnect_ms(&params),
                        }));
                    }
                    if method == "lifecycle.quit" {
                        return Ok(HostEvent::Exit(SessionExit::Shutdown));
                    }
                    if method == "stream.open" {
                        let pass_through = self.prepare_stream_open(&params)?;
                        if !pass_through {
                            if let Some(pending) = self.finish_pending_stream_open_read().await? {
                                return Ok(HostEvent::StreamOpen(pending));
                            }
                            continue;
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

/// Outcome of the connect/handshake phase in [`TokioDaemonRunner::run_driver`].
#[derive(Debug)]
pub enum ConnectOutcome<S> {
    /// Handshake succeeded; runner resets failure backoff and enters `serve`.
    Connected(S),
    /// Hub closed, drained, or signaled shutdown before `serve` started.
    EarlyExit(SessionExit),
}

/// Async session lifecycle driver for [`TokioDaemonRunner::run_driver`].
///
/// Using an explicit trait with `-> impl Future<...> + Send` guarantees `tokio::spawn`
/// compatibility (avoiding higher-ranked `AsyncFnMut` `Send` inference limitations) with zero
/// heap allocation or dynamic dispatch.
pub trait TokioDaemonDriver: Send {
    /// Connected session handle handed from [`Self::connect`] to [`Self::serve`].
    type Session: Send;
    /// Non-retryable daemon-local fatal error type.
    type Error: Send;

    /// Connects and completes post-`hello` initialization using `session_state`.
    fn connect(
        &mut self,
        session_state: &mut DaemonSessionState,
        shutdown: &mut watch::Receiver<bool>,
    ) -> impl Future<Output = Result<ConnectOutcome<Self::Session>, DaemonStepError<Self::Error>>> + Send;

    /// Serves the connected session until shutdown, drain, disconnect, or error, saving updated
    /// state back into `session_state` before returning.
    fn serve(
        &mut self,
        session_state: &mut DaemonSessionState,
        session: Self::Session,
        shutdown: &mut watch::Receiver<bool>,
    ) -> impl Future<Output = Result<SessionExit, DaemonStepError<Self::Error>>> + Send;
}

/// Async reconnect runner for Tokio-based product daemons (`owo-printd`, `owo-osrsd`).
///
/// Mirrors [`crate::ProductDaemonRunner`]: owns [`ReconnectMachine`], persistent
/// [`DaemonSessionState`] (`SyncCursor`, `IdempotencyTable`, `ConfigApplyTracker`), optional
/// `EVFILT_VNODE` async socket-directory wake with `50..=300 ms` wake jitter, `hub.draining`
/// reconnect waits without backoff escalation, clean non-retrying `CONFLICT` exit, and terminal
/// `SecurityHalted` enforcement.
pub struct TokioDaemonRunner {
    machine: ReconnectMachine,
    session_state: DaemonSessionState,
    socket_path: Option<PathBuf>,
    last_error: Option<CtlError>,
    exited_on_conflict: bool,
}

impl TokioDaemonRunner {
    /// Creates an async reconnect runner with explicit backoff config and deterministic PRNG seed.
    #[must_use]
    pub fn new(config: BackoffConfig, seed: u64) -> Self {
        Self {
            machine: ReconnectMachine::new(config, seed),
            session_state: DaemonSessionState::new(),
            socket_path: None,
            last_error: None,
            exited_on_conflict: false,
        }
    }

    /// Configures the `owod.sock` path so backoff waits wake early via macOS `EVFILT_VNODE`.
    #[must_use]
    pub fn with_socket_path(mut self, socket_path: impl Into<PathBuf>) -> Self {
        self.socket_path = Some(socket_path.into());
        self
    }

    /// Returns the underlying [`ReconnectMachine`].
    #[must_use]
    pub const fn machine(&self) -> &ReconnectMachine {
        &self.machine
    }

    /// Returns the persisted [`DaemonSessionState`].
    #[must_use]
    pub const fn session_state(&self) -> &DaemonSessionState {
        &self.session_state
    }

    /// Returns the most recent connect or session [`CtlError`], if any.
    #[must_use]
    pub const fn last_error(&self) -> Option<&CtlError> {
        self.last_error.as_ref()
    }

    /// Takes the most recent connect or session [`CtlError`], if any.
    pub fn take_last_error(&mut self) -> Option<CtlError> {
        self.last_error.take()
    }

    /// Returns `true` when the most recent run exited cleanly on duplicate `ErrorCode::Conflict`.
    #[must_use]
    pub const fn exited_on_conflict(&self) -> bool {
        self.exited_on_conflict
    }

    /// Runs the async connect -> serve -> backoff/drain reconnect loop for `driver` while
    /// persisting runner-owned [`DaemonSessionState`] in place across reconnects and cancellation.
    pub async fn run_driver<D: TokioDaemonDriver>(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
        driver: &mut D,
    ) -> Result<RunnerExit, D::Error> {
        self.exited_on_conflict = false;

        loop {
            if *shutdown.borrow() || self.machine.is_security_halted() {
                return Ok(if self.machine.is_security_halted() {
                    RunnerExit::SecurityHalted
                } else {
                    RunnerExit::Shutdown
                });
            }
            self.machine.on_connect_start();
            let step_exit = match driver.connect(&mut self.session_state, shutdown).await {
                Ok(ConnectOutcome::Connected(session)) => {
                    self.machine.on_handshake_complete();
                    driver
                        .serve(&mut self.session_state, session, shutdown)
                        .await
                }
                Ok(ConnectOutcome::EarlyExit(exit)) => Ok(exit),
                Err(err) => Err(err),
            };

            match step_exit {
                Ok(SessionExit::Shutdown) => return Ok(RunnerExit::Shutdown),
                Ok(SessionExit::Draining { reconnect_after_ms }) => {
                    if *shutdown.borrow() {
                        return Ok(RunnerExit::Shutdown);
                    }
                    let base = Duration::from_millis(clamp_drain_reconnect_ms(reconnect_after_ms));
                    let jitter = self.machine.next_wake_jitter().unwrap_or(Duration::ZERO);
                    if sleep_or_shutdown(base.saturating_add(jitter), shutdown).await {
                        return Ok(RunnerExit::Shutdown);
                    }
                }
                Ok(SessionExit::Disconnected) => {
                    if *shutdown.borrow() {
                        return Ok(RunnerExit::Shutdown);
                    }
                    let delay = self.machine.on_failure();
                    if wait_backoff_or_dir_event_async(
                        &mut self.machine,
                        delay,
                        self.socket_path.as_deref(),
                        shutdown,
                    )
                    .await
                    {
                        return Ok(RunnerExit::Shutdown);
                    }
                }
                Ok(SessionExit::Error(err)) | Err(DaemonStepError::Ctl(err)) => {
                    match classify_async_reconnect_error(&mut self.machine, &err) {
                        AsyncReconnectDisposition::SecurityHalted => {
                            self.last_error = Some(err);
                            return Ok(RunnerExit::SecurityHalted);
                        }
                        AsyncReconnectDisposition::ConflictCleanExit => {
                            self.last_error = Some(err);
                            self.exited_on_conflict = true;
                            return Ok(RunnerExit::Shutdown);
                        }
                        AsyncReconnectDisposition::RetryAfter(delay) => {
                            self.last_error = Some(err);
                            if *shutdown.borrow()
                                || wait_backoff_or_dir_event_async(
                                    &mut self.machine,
                                    delay,
                                    self.socket_path.as_deref(),
                                    shutdown,
                                )
                                .await
                            {
                                return Ok(RunnerExit::Shutdown);
                            }
                        }
                    }
                }
                Err(DaemonStepError::Fatal(err)) => return Err(err),
            }
        }
    }
}

/// Classifies a connect/session [`CtlError`] for an async reconnect loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncReconnectDisposition {
    /// Host-security violation: stop permanently (`SecurityHalted`).
    SecurityHalted,
    /// Duplicate live service registration (`CONFLICT`): exit cleanly with zero retry.
    ConflictCleanExit,
    /// Retryable transport/transient error: sleep the computed backoff delay.
    RetryAfter(Duration),
}

/// Applies `ReconnectMachine` classification consistently for async Tokio daemons.
pub fn classify_async_reconnect_error(
    machine: &mut ReconnectMachine,
    err: &CtlError,
) -> AsyncReconnectDisposition {
    if is_conflict_error(err) {
        return AsyncReconnectDisposition::ConflictCleanExit;
    }
    match machine.on_error(err) {
        Some(delay) => AsyncReconnectDisposition::RetryAfter(delay),
        None => AsyncReconnectDisposition::SecurityHalted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::SyncStep;
    use crate::peer::{CallerOrigin, PeerCodeSigningIdentity};
    use crate::reconnect::BackoffConfig;
    use crate::stream::send_stream_fd;
    use crate::{PROTOCOL_NAME, PROTOCOL_VERSION_STR};
    use serde_json::json;
    use std::os::fd::AsFd;
    use std::time::Instant;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn block_on_test<F: std::future::Future<Output = TestResult>>(fut: F) -> TestResult {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        rt.block_on(fut)
    }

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
            "client_id": "cli-async-1",
            "hub_epoch": hub_epoch
        });
        val.as_object().cloned().unwrap_or_default()
    }

    fn sample_hello() -> HelloParams {
        HelloParams::product("asyncsvc", "2.0.0", &["commands", "state.publish"], &[])
    }

    #[test]
    fn golden_tokio_cold_launchd_reverify_and_security_halted_conflict() -> TestResult {
        block_on_test(async {
            // 1. Cold launchd peer transitions to signed user daemon -> accepted.
            let (client_sock, mut server_sock) = UnixStream::pair()?;
            let server_task = tokio::spawn(async move {
                let mut reader = AsyncFrameReader::new();
                let Some(Envelope::Req { id, .. }) = reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected hello".into()));
                };
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id,
                        result: hello_ok_result(42),
                    },
                    MAX_FRAME_BYTES,
                )
                .await
            });
            let policy = PeerAuthPolicy {
                verify_code_signing: true,
                required_team_id: Some("TEAM123456".to_owned()),
                ..PeerAuthPolicy::default()
            };
            let host = TokioDaemonHost::from_stream_with_reverify(
                client_sock,
                dummy_peer(0, 1, false),
                &policy,
                &sample_hello(),
                SyncCursor::new(),
                Some(Box::new(|_| Ok(dummy_peer(501, 2222, true)))),
            )
            .await?;
            assert_eq!(host.peer().pid, 2222);
            assert_eq!(host.cursor().hub_epoch(), Some(42));
            server_task.await??;

            // 2. Cold launchd peer fails to transition -> SecurityHalted classification.
            let (client_sock2, mut server_sock2) = UnixStream::pair()?;
            let server_task2 = tokio::spawn(async move {
                let mut reader = AsyncFrameReader::new();
                let Some(Envelope::Req { id, .. }) =
                    reader.next_envelope(&mut server_sock2).await?
                else {
                    return Err(CtlError::InvalidFrame("expected hello".into()));
                };
                write_envelope_async(
                    &mut server_sock2,
                    &Envelope::ResOk {
                        id,
                        result: hello_ok_result(42),
                    },
                    MAX_FRAME_BYTES,
                )
                .await
            });
            let err = TokioDaemonHost::from_stream_with_reverify(
                client_sock2,
                dummy_peer(0, 1, false),
                &policy,
                &sample_hello(),
                SyncCursor::new(),
                Some(Box::new(|_| Ok(dummy_peer(0, 1, false)))),
            )
            .await
            .err()
            .ok_or("expected untransitioned launchd peer to fail")?;
            let mut machine = ReconnectMachine::new(BackoffConfig::default(), 1);
            assert_eq!(
                classify_async_reconnect_error(&mut machine, &err),
                AsyncReconnectDisposition::SecurityHalted
            );
            assert!(machine.is_security_halted());
            server_task2.await??;

            // 3. CONFLICT classifies as clean non-retrying exit.
            let mut conflict_machine = ReconnectMachine::new(BackoffConfig::default(), 2);
            let conflict_err =
                CtlError::Remote(ErrorObject::new(ErrorCode::Conflict, "already registered"));
            assert_eq!(
                classify_async_reconnect_error(&mut conflict_machine, &conflict_err),
                AsyncReconnectDisposition::ConflictCleanExit
            );
            Ok(())
        })
    }

    #[test]
    fn golden_tokio_full_duplex_interleaving_epoch_rollover_draining_and_scm_rights() -> TestResult
    {
        block_on_test(async {
            let (client_sock, mut server_sock) = UnixStream::pair()?;
            let server_task = tokio::spawn(async move {
                let mut reader = AsyncFrameReader::new();
                let Some(Envelope::Req { id: h_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected hello".into()));
                };
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: h_id,
                        result: hello_ok_result(50),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                // Client calls `config.get`; interleave Ping, stream.open + SCM_RIGHTS FD,
                // inbound Req, epoch rollover Notify, and finally ResOk.
                let Some(Envelope::Req { id: cfg_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected config.get".into()));
                };
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Ping { ts_ms: 77 },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let pong = reader.next_envelope(&mut server_sock).await?;
                assert_eq!(pong, Some(Envelope::Pong { ts_ms: 77 }));

                let stream_id: u32 = 99;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "stream.open".to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: json!({
                            "stream_id": stream_id,
                            "purpose": "test",
                            "transport": "fd",
                            "fd_kind": "socket"
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let (side_a, _side_b) =
                    std::os::unix::net::UnixStream::pair().map_err(|e| CtlError::io("pair", e))?;
                send_stream_fd(
                    server_sock.as_raw_fd(),
                    &stream_id.to_be_bytes(),
                    side_a.as_fd(),
                )?;

                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Req {
                        id: 2,
                        method: "service.call".to_owned(),
                        params: json!({"service_id": "asyncsvc", "action": "status"})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "state.delta".to_owned(),
                        seq: Some(1),
                        ts_ms: Some(100),
                        params: json!({"hub_epoch": 51})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: cfg_id,
                        result: json!({"ok_aligned": true})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                let reply = reader.next_envelope(&mut server_sock).await?;
                assert!(matches!(reply, Some(Envelope::ResOk { id: 2, .. })));

                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "hub.draining".to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: json!({"reconnect_after_ms": 85})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await
            });

            let mut host = TokioDaemonHost::from_stream(
                client_sock,
                dummy_peer(501, 100, true),
                &PeerAuthPolicy::default(),
                &sample_hello(),
                SyncCursor::new(),
            )
            .await?;

            let cfg = host.call("config.get", Map::new()).await?;
            assert_eq!(cfg.get("ok_aligned").and_then(Value::as_bool), Some(true));

            match host.next_event().await? {
                HostEvent::Request { id, method, .. } => {
                    assert_eq!(id, 2);
                    assert_eq!(method, "service.call");
                    host.reply_ok(id, Map::new()).await?;
                }
                other => return Err(format!("expected Request, got {other:?}").into()),
            }

            match host.next_event().await? {
                HostEvent::Notify { method, sync, .. } => {
                    assert_eq!(method, "state.delta");
                    assert_eq!(sync, SyncStep::ResyncRequired);
                }
                other => {
                    return Err(format!("expected epoch rollover Notify, got {other:?}").into());
                }
            }
            assert_eq!(host.cursor().hub_epoch(), Some(51));

            match host.next_event().await? {
                HostEvent::Exit(SessionExit::Draining { reconnect_after_ms }) => {
                    assert_eq!(reconnect_after_ms, 85);
                }
                other => return Err(format!("expected Draining exit, got {other:?}").into()),
            }

            drop(host);
            server_task.await??;
            Ok(())
        })
    }

    #[test]
    fn golden_tokio_evfilt_vnode_dir_watcher_wakes_early_before_backoff_expires() -> TestResult {
        block_on_test(async {
            let unique = format!(
                "owo-tokio-vnode-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            );
            let dir = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&dir)?;
            let sock = dir.join("owod.sock");

            let mut machine = ReconnectMachine::new(BackoffConfig::default(), 77);
            let _ = machine.on_failure();
            let (_tx, mut rx) = watch::channel(false);

            let sock_writer = sock.clone();
            let creator = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let _ = std::fs::write(&sock_writer, b"");
            });

            let started = Instant::now();
            let stopped = wait_backoff_or_dir_event_async(
                &mut machine,
                Duration::from_secs(5),
                Some(&sock),
                &mut rx,
            )
            .await;
            let elapsed = started.elapsed();

            creator.await?;
            let _ = std::fs::remove_dir_all(&dir);

            assert!(!stopped);
            assert_eq!(machine.state(), crate::ReconnectState::Disconnected);
            assert!(
                elapsed >= Duration::from_millis(crate::WAKE_JITTER_MIN_MS),
                "EVFILT_VNODE wake must enforce >= {}ms wake jitter (took {elapsed:?})",
                crate::WAKE_JITTER_MIN_MS
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "EVFILT_VNODE async dir watcher should wake well before 5s backoff (took {elapsed:?})"
            );

            // Shutdown with socket_path = None must return true without calling on_dir_event().
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let mut m2 = ReconnectMachine::new(BackoffConfig::default(), 7);
            let _ = m2.on_failure();
            let trigger = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = stop_tx.send(true);
            });
            let stopped2 = wait_backoff_or_dir_event_async(
                &mut m2,
                Duration::from_secs(5),
                None,
                &mut stop_rx,
            )
            .await;
            trigger.await?;
            assert!(stopped2);
            assert!(
                matches!(m2.state(), crate::ReconnectState::WaitingBackoff { .. }),
                "shutdown without socket_path must not trigger on_dir_event(), got {:?}",
                m2.state()
            );
            Ok(())
        })
    }

    #[test]
    fn tokio_unified_stream_open_delivers_host_event_in_call_and_next_event_cancel_safely()
    -> TestResult {
        block_on_test(async {
            let (client_sock, mut server_sock) = UnixStream::pair()?;
            let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
            let server_task = tokio::spawn(async move {
                let mut reader = AsyncFrameReader::new();
                let Some(Envelope::Req { id: h_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected hello".into()));
                };
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: h_id,
                        result: hello_ok_result(60),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                // 1. Send `stream.open` JSON BEFORE sending the SCM_RIGHTS FD so the client's
                //    `next_event()` gets cancelled mid-wait and must resume cleanly.
                let sid1: u32 = 101;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "stream.open".to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: json!({
                            "stream_id": sid1,
                            "purpose": "print_camera",
                            "transport": "fd",
                            "fd_kind": "socket"
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let _ = gate_rx.await;
                let (mut s1_a, s1_b) =
                    std::os::unix::net::UnixStream::pair().map_err(|e| CtlError::io("pair1", e))?;
                std::io::Write::write_all(&mut s1_a, b"ok1")
                    .map_err(|e| CtlError::io("write1", e))?;
                send_stream_fd(server_sock.as_raw_fd(), &sid1.to_be_bytes(), s1_b.as_fd())?;

                // 2. Client issues `config.get`; interleave `stream.open` #2 before `ResOk`.
                let Some(Envelope::Req { id: cfg_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected config.get".into()));
                };
                let sid2: u32 = 202;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "stream.open".to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: json!({
                            "stream_id": sid2,
                            "purpose": "print_camera",
                            "transport": "fd",
                            "fd_kind": "socket"
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let (mut s2_a, s2_b) =
                    std::os::unix::net::UnixStream::pair().map_err(|e| CtlError::io("pair2", e))?;
                std::io::Write::write_all(&mut s2_a, b"ok2")
                    .map_err(|e| CtlError::io("write2", e))?;
                send_stream_fd(server_sock.as_raw_fd(), &sid2.to_be_bytes(), s2_b.as_fd())?;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: cfg_id,
                        result: json!({"aligned": true})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let _ = reader.next_envelope(&mut server_sock).await;
                drop((s1_a, s2_a));
                Ok(())
            });

            let mut host = TokioDaemonHost::from_stream(
                client_sock,
                dummy_peer(501, 100, true),
                &PeerAuthPolicy::default(),
                &sample_hello(),
                SyncCursor::new(),
            )
            .await?;
            host.set_drain_unexpected_stream_fds(false);

            // Cancel `next_event()` after the JSON frame arrived but BEFORE the FD is sent.
            let cancelled =
                tokio::time::timeout(Duration::from_millis(40), host.next_event()).await;
            assert!(
                cancelled.is_err(),
                "expected timeout while FD has not yet been sent"
            );
            assert!(host.has_pending(), "pending stream.open FD read must remain armed");
            let _ = gate_tx.send(());

            match host.next_event().await? {
                HostEvent::StreamOpen(PendingStreamOpen { notify, tag, fd }) => {
                    assert_eq!(notify.stream_id, 101);
                    assert_eq!(u32::from_be_bytes(tag), 101);
                    let mut sock = std::os::unix::net::UnixStream::from(fd);
                    let mut buf = [0u8; 3];
                    std::io::Read::read_exact(&mut sock, &mut buf)?;
                    assert_eq!(&buf, b"ok1");
                }
                other => return Err(format!("expected resumed StreamOpen, got {other:?}").into()),
            }

            let cfg = host.call("config.get", Map::new()).await?;
            assert_eq!(cfg.get("aligned").and_then(Value::as_bool), Some(true));
            match host.next_event().await? {
                HostEvent::StreamOpen(PendingStreamOpen { notify, tag, fd }) => {
                    assert_eq!(notify.stream_id, 202);
                    assert_eq!(u32::from_be_bytes(tag), 202);
                    let mut sock = std::os::unix::net::UnixStream::from(fd);
                    let mut buf = [0u8; 3];
                    std::io::Read::read_exact(&mut sock, &mut buf)?;
                    assert_eq!(&buf, b"ok2");
                }
                other => {
                    return Err(format!("expected interleaved StreamOpen, got {other:?}").into());
                }
            }

            drop(host);
            server_task.await??;
            Ok(())
        })
    }

    #[test]
    fn tokio_cursor_resync_config_tracker_and_runner_persist_across_reconnects() -> TestResult {
        block_on_test(async {
            let mut runner = TokioDaemonRunner::new(
                BackoffConfig {
                    initial_ms: 5,
                    max_ms: 50,
                    jitter_pct: 0,
                },
                0x694,
            );
            struct ReconnectTestDriver {
                session_num: usize,
                executions: usize,
            }

            impl TokioDaemonDriver for ReconnectTestDriver {
                type Session = TokioDaemonHost<DuplexStream>;
                type Error = &'static str;

                async fn connect(
                    &mut self,
                    state: &mut DaemonSessionState,
                    _shutdown: &mut watch::Receiver<bool>,
                ) -> Result<ConnectOutcome<Self::Session>, DaemonStepError<Self::Error>> {
                    self.session_num += 1;
                    let current = self.session_num;
                    let (client_stream, mut hub_stream) = tokio::io::duplex(16_384);
                    tokio::spawn(async move {
                        let mut reader = AsyncFrameReader::new();
                        let Ok(Some(Envelope::Req { id: h_id, .. })) =
                            reader.next_envelope(&mut hub_stream).await
                        else {
                            return;
                        };
                        let _ = write_envelope_async(
                            &mut hub_stream,
                            &Envelope::ResOk {
                                id: h_id,
                                result: hello_ok_result(if current == 1 { 70 } else { 71 }),
                            },
                            MAX_FRAME_BYTES,
                        )
                        .await;
                        if current == 1 {
                            if let Ok(Some(Envelope::Req { id, .. })) =
                                reader.next_envelope(&mut hub_stream).await
                            {
                                let _ = write_envelope_async(
                                    &mut hub_stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: json!({
                                            "subscribed": true,
                                            "hub_epoch": 70,
                                            "seq": 5,
                                            "snapshot": []
                                        })
                                        .as_object()
                                        .cloned()
                                        .unwrap_or_default(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .await;
                            }
                            let _ = reader.next_envelope(&mut hub_stream).await;
                            let _ = reader.next_envelope(&mut hub_stream).await;
                        } else {
                            if let Ok(Some(Envelope::Req { id, .. })) =
                                reader.next_envelope(&mut hub_stream).await
                            {
                                let _ = write_envelope_async(
                                    &mut hub_stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: json!({
                                            "subscribed": ["config.changed"],
                                            "hub_epoch": 71,
                                            "seq": 1,
                                            "resync_required": true
                                        })
                                        .as_object()
                                        .cloned()
                                        .unwrap_or_default(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .await;
                            }
                            if let Ok(Some(Envelope::Req { id, method, .. })) =
                                reader.next_envelope(&mut hub_stream).await
                            {
                                assert_eq!(method, "config.get");
                                let _ = write_envelope_async(
                                    &mut hub_stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: json!({
                                            "config_rev": 9,
                                            "config": {}
                                        })
                                        .as_object()
                                        .cloned()
                                        .unwrap_or_default(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .await;
                            }
                            let _ = reader.next_envelope(&mut hub_stream).await;
                        }
                    });
                    let host = TokioDaemonHost::from_stream_with_state(
                        client_stream,
                        dummy_peer(501, 100, true),
                        &PeerAuthPolicy::default(),
                        &sample_hello(),
                        state,
                    )
                    .await
                    .map_err(DaemonStepError::Ctl)?;
                    Ok(ConnectOutcome::Connected(host))
                }

                async fn serve(
                    &mut self,
                    state: &mut DaemonSessionState,
                    mut host: Self::Session,
                    _shutdown: &mut watch::Receiver<bool>,
                ) -> Result<SessionExit, DaemonStepError<Self::Error>> {
                    let mut host = host.state_save_guard(state);
                    let call = ForwardedServiceCall::from_params_map(
                        json!({
                            "service_id": "asyncsvc",
                            "action": "create",
                            "arguments": {"item": "x"},
                            "idempotency_key": "ik-tokio-reconnect"
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    )
                    .map_err(DaemonStepError::Ctl)?;
                    let idem = host.idempotency_handle();
                    let execs = &mut self.executions;
                    let reply = dispatch_service_call_async(&idem, 2, call, |_| async {
                        *execs += 1;
                        Ok(json!({"n": *execs})
                            .as_object()
                            .cloned()
                            .unwrap_or_default())
                    })
                    .await;
                    assert!(
                        matches!(reply, Envelope::ResOk { ref result, .. } if result.get("n") == Some(&json!(1)))
                    );

                    if self.session_num == 1 {
                        let w = host
                            .watch_state_with_cursor(None, None, None)
                            .await
                            .map_err(DaemonStepError::Ctl)?;
                        assert_eq!(w.result.seq, Some(5));
                        host.publish_config_applied("asyncsvc", 4)
                            .await
                            .map_err(DaemonStepError::Ctl)?;
                        host.publish_config_apply_error("asyncsvc", Some(5), "bad")
                            .await
                            .map_err(DaemonStepError::Ctl)?;
                        Ok(SessionExit::Disconnected)
                    } else {
                        // Persisted config error must still block unrelated bumps!
                        assert_eq!(host.config_tracker().applied_config_rev(), Some(4));
                        assert_eq!(host.config_tracker().config_apply_error(), Some("bad"));
                        host.publish_unrelated_config_rev_if_clean("asyncsvc", 6)
                            .await
                            .map_err(DaemonStepError::Ctl)?;
                        assert_eq!(host.config_tracker().applied_config_rev(), Some(4));

                        let sub = host
                            .subscribe_events_with_cursor(vec!["config.changed".into()])
                            .await
                            .map_err(DaemonStepError::Ctl)?;
                        assert!(sub.resync_required);
                        let snap = host
                            .resync_state_and_config(&[])
                            .await
                            .map_err(DaemonStepError::Ctl)?;
                        assert_eq!(snap.config_rev, Some(9));
                        host.publish_config_applied("asyncsvc", 9)
                            .await
                            .map_err(DaemonStepError::Ctl)?;
                        Ok(SessionExit::Shutdown)
                    }
                }
            }

            let (_tx, mut shutdown) = watch::channel(false);
            // Run inside `tokio::spawn` to compile-time verify `Send` compatibility!
            let (exit, runner, driver) = tokio::spawn(async move {
                let mut driver = ReconnectTestDriver {
                    session_num: 0,
                    executions: 0,
                };
                let exit = runner.run_driver(&mut shutdown, &mut driver).await;
                (exit, runner, driver)
            })
            .await?;

            assert_eq!(exit, Ok(RunnerExit::Shutdown));
            assert_eq!(driver.session_num, 2);
            assert_eq!(driver.executions, 1);
            assert_eq!(runner.session_state().cursor.hub_epoch(), Some(71));
            assert_eq!(
                runner.session_state().config_tracker.applied_config_rev(),
                Some(9)
            );
            assert_eq!(
                runner.session_state().config_tracker.config_apply_error(),
                None
            );
            Ok(())
        })
    }

    #[test]
    fn tokio_daemon_runner_handles_evfilt_vnode_conflict_security_halt_and_fatal() -> TestResult {
        block_on_test(async {
            struct StepDriver {
                attempts: usize,
                mode: u8,
            }

            impl TokioDaemonDriver for StepDriver {
                type Session = ();
                type Error = &'static str;

                async fn connect(
                    &mut self,
                    _state: &mut DaemonSessionState,
                    _shutdown: &mut watch::Receiver<bool>,
                ) -> Result<ConnectOutcome<()>, DaemonStepError<&'static str>> {
                    self.attempts += 1;
                    match self.mode {
                        0 => {
                            if self.attempts == 1 {
                                Err(DaemonStepError::Ctl(CtlError::io(
                                    "connect",
                                    io::Error::from(io::ErrorKind::ConnectionRefused),
                                )))
                            } else {
                                Ok(ConnectOutcome::EarlyExit(SessionExit::Shutdown))
                            }
                        }
                        1 => Err(DaemonStepError::Ctl(CtlError::Remote(ErrorObject::new(
                            ErrorCode::Conflict,
                            "already registered",
                        )))),
                        2 => Err(DaemonStepError::Ctl(CtlError::PeerAuth("bad team".into()))),
                        _ => Err(DaemonStepError::Fatal("corrupt")),
                    }
                }

                async fn serve(
                    &mut self,
                    _state: &mut DaemonSessionState,
                    (): (),
                    _shutdown: &mut watch::Receiver<bool>,
                ) -> Result<SessionExit, DaemonStepError<&'static str>> {
                    Ok(SessionExit::Shutdown)
                }
            }

            // 1. EVFILT_VNODE early wake during TokioDaemonRunner backoff.
            let unique = format!(
                "owo-runner-vnode-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            );
            let dir = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&dir)?;
            let sock = dir.join("owod.sock");
            let (_tx, mut shutdown) = watch::channel(false);

            let sock_writer = sock.clone();
            let creator = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let _ = std::fs::write(&sock_writer, b"");
            });

            let mut runner = TokioDaemonRunner::new(
                BackoffConfig {
                    initial_ms: 5_000,
                    max_ms: 10_000,
                    jitter_pct: 0,
                },
                0xABCD,
            )
            .with_socket_path(&sock);
            let mut vnode_driver = StepDriver {
                attempts: 0,
                mode: 0,
            };
            let started = Instant::now();
            let exit = runner
                .run_driver(&mut shutdown, &mut vnode_driver)
                .await
                .map_err(|e| format!("unexpected fatal: {e}"))?;
            let elapsed = started.elapsed();
            creator.await?;
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(exit, RunnerExit::Shutdown);
            assert_eq!(vnode_driver.attempts, 2);
            assert!(
                elapsed >= Duration::from_millis(crate::WAKE_JITTER_MIN_MS),
                "TokioDaemonRunner EVFILT_VNODE must enforce >= {}ms wake jitter (took {elapsed:?})",
                crate::WAKE_JITTER_MIN_MS
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "TokioDaemonRunner EVFILT_VNODE should wake well before 5s backoff (took {elapsed:?})"
            );

            // 2. CONFLICT exits cleanly with zero retry and sets exited_on_conflict.
            let mut conflict_runner = TokioDaemonRunner::new(BackoffConfig::default(), 1);
            let mut conflict_driver = StepDriver {
                attempts: 0,
                mode: 1,
            };
            let c_exit = conflict_runner
                .run_driver(&mut shutdown, &mut conflict_driver)
                .await
                .map_err(|e| format!("unexpected fatal: {e}"))?;
            assert_eq!(c_exit, RunnerExit::Shutdown);
            assert!(conflict_runner.exited_on_conflict());
            assert_eq!(conflict_driver.attempts, 1);

            // 3. Security error halts immediately with zero retry.
            let mut sec_runner = TokioDaemonRunner::new(BackoffConfig::default(), 2);
            let mut sec_driver = StepDriver {
                attempts: 0,
                mode: 2,
            };
            let s_exit = sec_runner
                .run_driver(&mut shutdown, &mut sec_driver)
                .await
                .map_err(|e| format!("unexpected fatal: {e}"))?;
            assert_eq!(s_exit, RunnerExit::SecurityHalted);
            assert_eq!(sec_driver.attempts, 1);

            // 4. Fatal error returns Err immediately.
            let mut fatal_runner = TokioDaemonRunner::new(BackoffConfig::default(), 3);
            let mut fatal_driver = StepDriver {
                attempts: 0,
                mode: 3,
            };
            let f_res = fatal_runner.run_driver(&mut shutdown, &mut fatal_driver).await;
            assert_eq!(f_res, Err("corrupt"));
            assert_eq!(fatal_driver.attempts, 1);
            Ok(())
        })
    }

    #[test]
    fn async_frame_reader_raw_payload_rejects_oversized_crlf_deep_json_and_bad_utf8() -> TestResult
    {
        block_on_test(async {
            // 1. Oversized length header (> MAX_FRAME_BYTES)
            let (mut tx, mut rx) = tokio::io::duplex(64);
            let bad_len = u32::try_from(MAX_FRAME_BYTES + 1)?;
            tx.write_all(&bad_len.to_be_bytes()).await?;
            let mut reader = AsyncFrameReader::new();
            assert!(matches!(
                reader.next_raw_payload(&mut rx).await,
                Err(CtlError::FrameTooLarge { .. })
            ));

            // 2. Trailing newline rejected
            let (mut tx2, mut rx2) = tokio::io::duplex(64);
            let payload = b"{}\n";
            tx2.write_all(&u32::try_from(payload.len())?.to_be_bytes())
                .await?;
            tx2.write_all(payload).await?;
            let mut reader2 = AsyncFrameReader::new();
            assert!(matches!(
                reader2.next_raw_payload(&mut rx2).await,
                Err(CtlError::InvalidFrame(_))
            ));

            // 3. Excessive JSON depth (> MAX_JSON_DEPTH = 64) rejected
            let (mut tx3, mut rx3) = tokio::io::duplex(512);
            let mut deep = Vec::with_capacity((MAX_JSON_DEPTH + 1) * 2);
            deep.resize(MAX_JSON_DEPTH + 1, b'[');
            deep.resize((MAX_JSON_DEPTH + 1) * 2, b']');
            tx3.write_all(&u32::try_from(deep.len())?.to_be_bytes())
                .await?;
            tx3.write_all(&deep).await?;
            let mut reader3 = AsyncFrameReader::new();
            assert!(matches!(
                reader3.next_raw_payload(&mut rx3).await,
                Err(CtlError::JsonDepthExceeded { .. })
            ));

            // 4. Invalid UTF-8 rejected
            let (mut tx4, mut rx4) = tokio::io::duplex(64);
            let bad_utf8: &[u8] = &[0x7B, 0xFF, 0xFE, 0x7D];
            tx4.write_all(&u32::try_from(bad_utf8.len())?.to_be_bytes())
                .await?;
            tx4.write_all(bad_utf8).await?;
            let mut reader4 = AsyncFrameReader::new();
            assert!(matches!(
                reader4.next_raw_payload(&mut rx4).await,
                Err(CtlError::InvalidUtf8(_))
            ));
            Ok(())
        })
    }

    #[test]
    fn tokio_inflight_idempotency_settles_across_reconnect_and_save_guard_survives_cancel()
    -> TestResult {
        block_on_test(async {
            let mut state = DaemonSessionState::new();
            let (c1, mut h1) = tokio::io::duplex(8_192);
            let srv1 = tokio::spawn(async move {
                let mut r = AsyncFrameReader::new();
                if let Ok(Some(Envelope::Req { id, .. })) = r.next_envelope(&mut h1).await {
                    let _ = write_envelope_async(
                        &mut h1,
                        &Envelope::ResOk {
                            id,
                            result: hello_ok_result(10),
                        },
                        MAX_FRAME_BYTES,
                    )
                    .await;
                }
                // Keep socket open while client runs in-flight task, then drain applied_config.
                while let Ok(Some(_)) = r.next_envelope(&mut h1).await {}
            });

            let mut host1 = TokioDaemonHost::from_stream_with_state(
                c1,
                dummy_peer(501, 100, true),
                &PeerAuthPolicy::default(),
                &sample_hello(),
                &mut state,
            )
            .await?;

            // Spawn an in-flight `service.call` task that completes AFTER Session #1 drops.
            let idem1 = host1.idempotency_handle();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
            let inflight_call = ForwardedServiceCall::from_params_map(
                json!({
                    "service_id": "osrs",
                    "action": "launch",
                    "arguments": {"profile": "main"},
                    "idempotency_key": "ik-inflight-drain"
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            )?;
            let bg_task = tokio::spawn(async move {
                dispatch_service_call_async(&idem1, 2, inflight_call, |_| async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok(json!({"launched": true})
                        .as_object()
                        .cloned()
                        .unwrap_or_default())
                })
                .await
            });
            started_rx.await?;

            // Cancel a future holding `SessionStateSaveGuard` mid-await via `tokio::select!`.
            let cancel_fut = async {
                let mut guard = host1.state_save_guard(&mut state);
                let _ = guard.publish_config_applied("osrs", 7).await;
                let _ = guard.next_event().await;
            };
            let _ = tokio::time::timeout(Duration::from_millis(20), cancel_fut).await;
            drop(host1);
            srv1.await?;

            // Verify SessionStateSaveGuard persisted cursor + config_tracker on cancel drop!
            assert_eq!(state.cursor.hub_epoch(), Some(10));
            assert_eq!(state.config_tracker.applied_config_rev(), Some(7));

            // Now let the detached Session #1 task finish AFTER Session #1 disconnected.
            let _ = release_tx.send(());
            let bg_reply = bg_task.await?;
            assert!(matches!(bg_reply, Envelope::ResOk { .. }));

            // Session #2 reconnects with `state`: key MUST replay `ReplayOk` (never wedged InFlight)
            // and mismatched arguments MUST fail closed with `Conflict`!
            let (c2, mut h2) = tokio::io::duplex(8_192);
            let srv2 = tokio::spawn(async move {
                let mut r = AsyncFrameReader::new();
                if let Ok(Some(Envelope::Req { id, .. })) = r.next_envelope(&mut h2).await {
                    let _ = write_envelope_async(
                        &mut h2,
                        &Envelope::ResOk {
                            id,
                            result: hello_ok_result(10),
                        },
                        MAX_FRAME_BYTES,
                    )
                    .await;
                }
            });
            let host2 = TokioDaemonHost::from_stream_with_state(
                c2,
                dummy_peer(501, 100, true),
                &PeerAuthPolicy::default(),
                &sample_hello(),
                &mut state,
            )
            .await?;
            srv2.await?;

            let idem2 = host2.idempotency_handle();
            let replay_call = ForwardedServiceCall::from_params_map(
                json!({
                    "service_id": "osrs",
                    "action": "launch",
                    "arguments": {"profile": "main"},
                    "idempotency_key": "ik-inflight-drain"
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            )?;
            let mut ran = false;
            let reply2 = dispatch_service_call_async(&idem2, 4, replay_call, |_| async {
                ran = true;
                Ok(Map::new())
            })
            .await;
            assert!(!ran, "detached task result must replay without re-executing");
            assert!(
                matches!(reply2, Envelope::ResOk { ref result, .. } if result.get("launched") == Some(&json!(true))),
                "expected ReplayOk, got {reply2:?}"
            );

            let mismatch_call = ForwardedServiceCall::from_params_map(
                json!({
                    "service_id": "osrs",
                    "action": "launch",
                    "arguments": {"profile": "alt"},
                    "idempotency_key": "ik-inflight-drain"
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            )?;
            let reply_conflict =
                dispatch_service_call_async(&idem2, 6, mismatch_call, |_| async { Ok(Map::new()) })
                    .await;
            assert!(
                matches!(reply_conflict, Envelope::ResErr { ref error, .. } if error.code == ErrorCode::Conflict),
                "mismatched args across reconnect must return Conflict, got {reply_conflict:?}"
            );
            Ok(())
        })
    }

    #[test]
    fn tokio_parity_resync_replayed_events_fifo_burst_inband_and_tag_mismatch() -> TestResult {
        block_on_test(async {
            let (client_sock, mut server_sock) = UnixStream::pair()?;
            let srv = tokio::spawn(async move {
                let mut reader = AsyncFrameReader::new();
                let Some(Envelope::Req { id: h_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected hello".into()));
                };
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: h_id,
                        result: hello_ok_result(2),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                // 1. events.subscribe replies resync_required=false + 1 replayed event (seq 9);
                //    host must STILL report resync_required=true due to epoch rollover 1 -> 2.
                let Some(Envelope::Req { id: sub_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected subscribe".into()));
                };
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: sub_id,
                        result: json!({
                            "subscribed": ["config.changed"],
                            "hub_epoch": 2,
                            "seq": 9,
                            "resync_required": false,
                            "replayed_events": [
                                {"topic": "config.changed", "seq": 9, "payload": {"config_rev": 3}}
                            ]
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                // 2. resync_state_and_config with non-empty watch_filters: state.watch + config.get.
                let Some(Envelope::Req {
                    id: rw_id,
                    method: rw_m,
                    ..
                }) = reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected resync state.watch".into()));
                };
                assert_eq!(rw_m, "state.watch");
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: rw_id,
                        result: json!({
                            "subscribed": true,
                            "hub_epoch": 2,
                            "seq": 10,
                            "snapshot": [{
                                "service_id": "hw",
                                "key": "hw.display_active",
                                "payload": {"active": true},
                                "updated_at_unix_ms": 1
                            }]
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let Some(Envelope::Req {
                    id: rc_id,
                    method: rc_m,
                    ..
                }) = reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected resync config.get".into()));
                };
                assert_eq!(rc_m, "config.get");
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: rc_id,
                        result: json!({"config_rev": 3, "config": {"k": "v"}})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                // 3. watch_state_with_cursor auto-resyncs on resync_required=true.
                let Some(Envelope::Req { id: w1_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected watch #1".into()));
                };
                write_envelope_async(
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
                )
                .await?;
                let Some(Envelope::Req {
                    id: w2_id,
                    params: w2_p,
                    ..
                }) = reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected watch #2".into()));
                };
                assert!(!w2_p.contains_key("since_seq"));
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: w2_id,
                        result: json!({
                            "subscribed": true,
                            "hub_epoch": 2,
                            "seq": 15,
                            "snapshot": []
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                // 4. Outbound call interleaved with stale seq (14 -> dropped), 40 fresh Notifies,
                //    Req(id=202), inband stream.open, then SCM_RIGHTS stream.open(id=55).
                let Some(Envelope::Req { id: b_id, .. }) =
                    reader.next_envelope(&mut server_sock).await?
                else {
                    return Err(CtlError::InvalidFrame("expected burst call".into()));
                };
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "event.emit".to_owned(),
                        seq: Some(14),
                        ts_ms: None,
                        params: json!({"topic": "stale", "hub_epoch": 2})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                for idx in 0u64..40 {
                    write_envelope_async(
                        &mut server_sock,
                        &Envelope::Notify {
                            method: "event.emit".to_owned(),
                            seq: Some(16 + idx),
                            ts_ms: None,
                            params: json!({"topic": "burst", "n": idx, "hub_epoch": 2})
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                        },
                        MAX_FRAME_BYTES,
                    )
                    .await?;
                }
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Req {
                        id: 202,
                        method: "service.call".to_owned(),
                        params: Map::new(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "stream.open".to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: json!({"stream_id": 54, "purpose": "inband", "transport": "inband"})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let sid: u32 = 55;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "stream.open".to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: json!({
                            "stream_id": sid,
                            "purpose": "fifo",
                            "transport": "fd",
                            "fd_kind": "socket"
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let (s_a, s_b) =
                    std::os::unix::net::UnixStream::pair().map_err(|e| CtlError::io("p", e))?;
                send_stream_fd(server_sock.as_raw_fd(), &sid.to_be_bytes(), s_b.as_fd())?;
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::ResOk {
                        id: b_id,
                        result: Map::new(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;

                // 5. Send mismatched tag on stream.open -> client must fail closed!
                write_envelope_async(
                    &mut server_sock,
                    &Envelope::Notify {
                        method: "stream.open".to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: json!({
                            "stream_id": 56,
                            "purpose": "bad",
                            "transport": "fd",
                            "fd_kind": "socket"
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    },
                    MAX_FRAME_BYTES,
                )
                .await?;
                let (_b_a, b_b) =
                    std::os::unix::net::UnixStream::pair().map_err(|e| CtlError::io("p2", e))?;
                send_stream_fd(server_sock.as_raw_fd(), &999u32.to_be_bytes(), b_b.as_fd())?;
                let _ = reader.next_envelope(&mut server_sock).await;
                drop(s_a);
                Ok(())
            });

            let mut old_cursor = SyncCursor::new();
            old_cursor.observe_snapshot(Some(1), Some(4));
            let mut host = TokioDaemonHost::from_stream(
                client_sock,
                dummy_peer(501, 100, true),
                &PeerAuthPolicy::default(),
                &sample_hello(),
                old_cursor,
            )
            .await?;
            host.set_drain_unexpected_stream_fds(false);

            let sub = host
                .subscribe_events_with_cursor(vec!["config.changed".into()])
                .await?;
            assert!(sub.resync_required);
            assert!(host.cursor().needs_resync());

            let snap = host
                .resync_state_and_config(&[(Some("hw".into()), Some("hw.display_active".into()))])
                .await?;
            assert_eq!(snap.state_entries.len(), 1);
            assert_eq!(snap.config_rev, Some(3));
            assert!(!host.cursor().needs_resync());

            let watch = host.watch_state_with_cursor(None, None, None).await?;
            assert!(watch.resync_required && watch.did_resync);
            assert_eq!(watch.result.seq, Some(15));

            let _ = host.call("burst.test", Map::new()).await?;
            // First queued replayed event (seq 9) is stale relative to snapshot seq 15 -> dropped!
            // Stale burst event (seq 14) is also dropped -> first delivered event is burst n=0 (seq 16).
            for idx in 0u64..40 {
                match host.next_event().await? {
                    HostEvent::Notify { params, .. } => {
                        assert_eq!(params.get("n").and_then(Value::as_u64), Some(idx));
                    }
                    other => {
                        return Err(format!("expected burst Notify #{idx}, got {other:?}").into());
                    }
                }
            }
            assert!(matches!(
                host.next_event().await?,
                HostEvent::Request { id: 202, .. }
            ));
            assert!(matches!(
                host.next_event().await?,
                HostEvent::Notify { ref method, ref params, .. }
                    if method == "stream.open" && params.get("stream_id") == Some(&json!(54))
            ));
            assert!(matches!(
                host.next_event().await?,
                HostEvent::StreamOpen(PendingStreamOpen { notify, .. }) if notify.stream_id == 55
            ));
            assert!(matches!(
                host.next_event().await,
                Err(CtlError::InvalidFrame(_))
            ));

            drop(host);
            srv.await??;
            Ok(())
        })
    }
}
