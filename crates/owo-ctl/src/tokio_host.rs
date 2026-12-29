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
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::sync::watch;

use crate::client::SyncCursor;
use crate::clock::{Clock, UptimeClock};
use crate::codec::{check_json_depth, validate_frame_len};
use crate::error::{CtlError, ErrorCode, ErrorObject};
use crate::host::{
    EventSubscribeSyncOutcome, HostEvent, ResyncSnapshot, StateWatchSyncOutcome,
};
use crate::io_poll::DirWatcher;
use crate::model::{
    Envelope, EventSubscribeParams, EventSubscribeResult, HelloParams, HelloResult, RegisterParams,
    RegisterResult, ServiceCallParams, StateWatchParams, StateWatchResult, StreamOpenNotify,
};
use crate::operate::{ConfigApplyTracker, ForwardedServiceCall, IdempotencyTable};
use crate::peer::{
    PeerAuthPolicy, VerifiedPeer, is_launchd_socket_activation_peer, verify_client_peer_with_policy,
};
use crate::reconnect::{
    ReconnectMachine, SessionExit, is_conflict_error, is_security_error,
    parse_hub_draining_reconnect_ms,
};
use crate::stream::{StreamFdKind, StreamTransport, drain_stream_fd};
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
    let text = std::str::from_utf8(buf)
        .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
    serde_json::from_str(text)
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
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    let len = u32::try_from(bytes.len()).map_err(|_| CtlError::FrameTooLarge {
        len: bytes.len(),
        max: cap,
    })?;
    let _ = validate_frame_len(len, cap)?;
    writer
        .write_all(&len.to_be_bytes())
        .await
        .map_err(|err| CtlError::io("async write frame header", err))?;
    writer
        .write_all(&bytes)
        .await
        .map_err(|err| CtlError::io("async write frame payload", err))?;
    writer
        .flush()
        .await
        .map_err(|err| CtlError::io("async flush frame", err))?;
    Ok(())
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
                    return Err(CtlError::InvalidFrame(
                        "unexpected EOF mid-frame header".into(),
                    ));
                }
                self.header_pos += n;
                if self.header_pos == 4 {
                    let raw_len = u32::from_be_bytes(self.header);
                    let len = validate_frame_len(raw_len, self.max_frame_bytes)?;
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
                    return Err(CtlError::InvalidFrame(
                        "unexpected EOF mid-frame payload".into(),
                    ));
                }
                self.body_pos += n;
                continue;
            }
            let val = decode_json_payload(&self.body)?;
            self.header_pos = 0;
            self.body.clear();
            self.body_pos = 0;
            return Ok(Some(val));
        }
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
                    return Err(CtlError::InvalidFrame(
                        "unexpected EOF mid-frame header".into(),
                    ));
                }
                self.header_pos += n;
                if self.header_pos == 4 {
                    let raw_len = u32::from_be_bytes(self.header);
                    let len = validate_frame_len(raw_len, self.max_frame_bytes)?;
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
                    return Err(CtlError::InvalidFrame(
                        "unexpected EOF mid-frame payload".into(),
                    ));
                }
                self.body_pos += n;
                continue;
            }
            validate_raw_payload_bytes(&self.body)?;
            let payload = std::mem::take(&mut self.body);
            self.header_pos = 0;
            self.body_pos = 0;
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

/// Resolves the expected [`StreamFdKind`] from a [`StreamOpenNotify`], returning `None` for
/// in-band streams that carry no ancillary `SCM_RIGHTS` FD.
#[must_use]
pub fn resolve_stream_fd_kind(notify: &StreamOpenNotify) -> Option<StreamFdKind> {
    if let Some(fd_kind) = notify.fd_kind {
        return Some(fd_kind);
    }
    match notify.transport {
        Some(StreamTransport::Shm) => Some(StreamFdKind::Shm),
        Some(StreamTransport::Fd) => Some(StreamFdKind::Socket),
        _ => None,
    }
}

/// Drains an unexpected `stream.open` notification's trailing 4-byte `stream_id` tag and
/// `SCM_RIGHTS` FD on an async `UnixStream` so subsequent `u32 BE` JSON framing stays aligned.
pub async fn drain_unexpected_stream_open_async(
    stream: &UnixStream,
    params: Map<String, Value>,
    timeout: Duration,
) -> Result<(), CtlError> {
    let notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))
        .map_err(|err| CtlError::InvalidParams(format!("malformed stream.open notify: {err}")))?;
    notify.validate()?;
    if let Some(expected_kind) = resolve_stream_fd_kind(&notify) {
        let _ = tokio::time::timeout(
            timeout,
            try_ctl_read_async(stream, |fd| drain_stream_fd(fd, expected_kind)),
        )
        .await
        .map_err(|_| {
            CtlError::Timeout("timed out draining unexpected stream.open SCM_RIGHTS FD".into())
        })??;
    }
    Ok(())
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
    .map_err(|err| CtlError::InvalidFrame(format!("peer re-verification task join error: {err}")))?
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
                    return Poll::Ready(WaitOutcome::TimedOut);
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
            WaitOutcome::TimedOut => false,
            WaitOutcome::DirChanged => true,
        }
    } else {
        sleep_or_shutdown(delay, shutdown).await
    };

    #[cfg(not(target_os = "macos"))]
    let woken_by_dir = {
        let _ = socket_path;
        sleep_or_shutdown(delay, shutdown).await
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

/// Full-duplex async `owod.sock` control-plane session host powered by Tokio.
pub struct TokioDaemonHost {
    stream: UnixStream,
    reader: AsyncFrameReader,
    peer: VerifiedPeer,
    hello: HelloResult,
    register: Option<RegisterResult>,
    cursor: SyncCursor,
    max_frame_bytes: usize,
    next_odd_id: u64,
    pending_inbound: VecDeque<Envelope>,
    pending_exit: Option<SessionExit>,
    drain_unexpected_stream_fds: bool,
    idempotency: IdempotencyTable,
    config_tracker: ConfigApplyTracker,
    clock: UptimeClock,
}

impl TokioDaemonHost {
    /// Connects to `socket_path` with `policy`, executes `hello` (enforcing cold `launchd`
    /// post-`hello` `LOCAL_PEERTOKEN` re-verification), and reconciles `cursor`.
    pub async fn connect(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        let (stream, peer) = connect_verified_async(socket_path, timeout, policy).await?;
        Self::from_stream(stream, peer, policy, hello, cursor).await
    }

    /// Performs `hello` + cold `launchd` re-verification on an already-connected Tokio
    /// [`UnixStream`] (enabling Tier 1 conformance tests over `UnixStream::pair()`).
    pub async fn from_stream(
        stream: UnixStream,
        peer: VerifiedPeer,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        Self::from_stream_with_reverify(stream, peer, policy, hello, cursor, None).await
    }

    /// Performs `hello` on `stream` using an optional custom cold-`launchd` re-verifier (test seam).
    pub async fn from_stream_with_reverify(
        mut stream: UnixStream,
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
        hello_res.validate()?;

        let verified_peer = match custom_reverify {
            Some(reverify_fn) => reverify_post_hello_peer(&initial_peer, policy, reverify_fn)?,
            None => reverify_post_hello_peer_async(&stream, &initial_peer, policy).await?,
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
            max_frame_bytes,
            next_odd_id: 3,
            pending_inbound: VecDeque::new(),
            pending_exit: None,
            drain_unexpected_stream_fds: true,
            idempotency: IdempotencyTable::default(),
            config_tracker: ConfigApplyTracker::new(),
            clock: UptimeClock,
        })
    }

    /// Configures whether unexpected `SCM_RIGHTS` `stream.open` FDs are automatically drained.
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

    /// Borrows the embedded owner-side [`IdempotencyTable`].
    #[must_use]
    pub const fn idempotency(&self) -> &IdempotencyTable {
        &self.idempotency
    }

    /// Mutably borrows the embedded owner-side [`IdempotencyTable`].
    pub fn idempotency_mut(&mut self) -> &mut IdempotencyTable {
        &mut self.idempotency
    }

    /// Borrows the embedded [`ConfigApplyTracker`].
    #[must_use]
    pub const fn config_tracker(&self) -> &ConfigApplyTracker {
        &self.config_tracker
    }

    /// Mutably borrows the embedded [`ConfigApplyTracker`].
    pub fn config_tracker_mut(&mut self) -> &mut ConfigApplyTracker {
        &mut self.config_tracker
    }

    /// Parses an inbound `service.call` and dispatches it synchronously through the embedded
    /// [`IdempotencyTable`].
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
        let now_ms = self.clock.now_ms();
        self.idempotency.run_call(&call, now_ms, handler)
    }

    /// Issues an outbound `service.call`, auto-generating a fresh `idempotency_key` when `None`.
    pub async fn call_service_with_idempotency(
        &mut self,
        params: ServiceCallParams,
        key_prefix: &str,
    ) -> Result<Map<String, Value>, CtlError> {
        let keyed = params.with_auto_idempotency_key(key_prefix);
        keyed.validate()?;
        let val = serde_json::to_value(&keyed)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize service.call: {err}")))?;
        let Value::Object(map) = val else {
            return Err(CtlError::InvalidFrame(
                "service.call params did not serialize to object".into(),
            ));
        };
        self.call("service.call", map).await
    }

    /// Publishes `<service_id>.applied_config` AFTER successfully applying config revision `rev`.
    pub async fn publish_config_applied(
        &mut self,
        service_id: &str,
        rev: u64,
    ) -> Result<(), CtlError> {
        let _ = self.config_tracker.record_applied(rev);
        let pub_params = self.config_tracker.state_publish_params(service_id)?;
        let val = serde_json::to_value(&pub_params)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize state.publish: {err}")))?;
        let Value::Object(map) = val else {
            return Err(CtlError::InvalidFrame(
                "state.publish params did not serialize to object".into(),
            ));
        };
        self.send_notify("state.publish", map).await
    }

    /// Publishes `<service_id>.applied_config` with `config_apply_error` while retaining the prior
    /// `applied_config_rev` unchanged.
    pub async fn publish_config_apply_error(
        &mut self,
        service_id: &str,
        attempted_rev: Option<u64>,
        error_msg: &str,
    ) -> Result<(), CtlError> {
        let _ = self
            .config_tracker
            .record_apply_error(attempted_rev, error_msg);
        let pub_params = self.config_tracker.state_publish_params(service_id)?;
        let val = serde_json::to_value(&pub_params)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize state.publish: {err}")))?;
        let Value::Object(map) = val else {
            return Err(CtlError::InvalidFrame(
                "state.publish params did not serialize to object".into(),
            ));
        };
        self.send_notify("state.publish", map).await
    }

    /// Executes `state.watch` carrying `(hub_epoch, since_seq)` from [`Self::cursor`], automatically
    /// performing a full snapshot watch (`since_seq: None`) when `resync_required: true` is returned.
    pub async fn watch_state_with_cursor(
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
        let raw = self.call("state.watch", map).await?;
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

    /// Executes `events.subscribe` carrying `(hub_epoch, since_seq)` from [`Self::cursor`].
    pub async fn subscribe_events_with_cursor(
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
        let raw = self.call("events.subscribe", map).await?;
        let resync_required = raw
            .get("resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parsed: EventSubscribeResult = serde_json::from_value(Value::Object(raw))
            .map_err(|err| {
                CtlError::InvalidFrame(format!("invalid events.subscribe result: {err}"))
            })?;
        if resync_required {
            self.cursor.mark_resync_required();
        } else {
            self.cursor
                .observe_snapshot(parsed.hub_epoch.or(active_epoch), parsed.seq);
        }
        Ok(EventSubscribeSyncOutcome {
            result: parsed,
            resync_required,
        })
    }

    /// Performs full transition-gap recovery (`state.watch` with `since_seq: None` + `config.get`)
    /// and clears `cursor.resync_required`.
    pub async fn resync_state_and_config(
        &mut self,
        watch_filters: &[(Option<String>, Option<String>)],
    ) -> Result<ResyncSnapshot, CtlError> {
        let active_epoch = self.cursor.hub_epoch().or(self.hello.hub_epoch);
        let mut state_entries = Vec::new();
        let mut latest_epoch = active_epoch;
        let mut latest_seq = self.cursor.last_seen_seq();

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
            let raw = self.call("state.watch", map).await?;
            let parsed: StateWatchResult = serde_json::from_value(Value::Object(raw))
                .map_err(|err| {
                    CtlError::InvalidFrame(format!("invalid state.watch resync result: {err}"))
                })?;
            if let Some(ep) = parsed.hub_epoch.filter(|&e| e > 0) {
                latest_epoch = Some(ep);
            }
            if let Some(seq) = parsed.seq.filter(|&s| s > 0) {
                latest_seq = Some(latest_seq.map_or(seq, |prev| prev.max(seq)));
            }
            state_entries.extend(parsed.snapshot);
        }

        let (config, config_rev) = match self.call("config.get", Map::new()).await {
            Ok(cfg_res) => {
                let rev = cfg_res
                    .get("config_rev")
                    .and_then(Value::as_u64)
                    .or_else(|| cfg_res.get("generation").and_then(Value::as_u64));
                let cfg_map = cfg_res
                    .get("config")
                    .and_then(Value::as_object)
                    .cloned();
                (cfg_map, rev)
            }
            Err(CtlError::Remote(_)) => (None, None),
            Err(err) => return Err(err),
        };

        self.cursor.observe_snapshot(latest_epoch, latest_seq);
        Ok(ResyncSnapshot {
            state_entries,
            config,
            config_rev,
        })
    }

    /// Consumes the host and returns its updated [`SyncCursor`] for reconnect continuity.
    #[must_use]
    pub fn into_cursor(self) -> SyncCursor {
        self.cursor
    }

    /// Borrows the underlying Tokio [`UnixStream`].
    #[must_use]
    pub const fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// Consumes the host and returns its underlying Tokio [`UnixStream`] and [`AsyncFrameReader`].
    #[must_use]
    pub fn into_parts(self) -> (UnixStream, AsyncFrameReader, SyncCursor, usize) {
        (self.stream, self.reader, self.cursor, self.max_frame_bytes)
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

    /// Replies to an inbound request with `ResOk`.
    pub async fn reply_ok(&mut self, id: u64, result: Map<String, Value>) -> Result<(), CtlError> {
        self.send_envelope(&Envelope::ResOk { id, result }).await
    }

    /// Replies to an inbound request with `ResErr`.
    pub async fn reply_err(&mut self, id: u64, error: ErrorObject) -> Result<(), CtlError> {
        self.send_envelope(&Envelope::ResErr { id, error }).await
    }

    /// Executes a full-duplex async RPC over the persistent session, preserving interleaved
    /// inbound `Req`/`Notify`/`Res` frames and draining unexpected `stream.open` FDs.
    pub async fn call(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        let req_id = self.allocate_odd_id()?;
        self.send_envelope(&Envelope::Req {
            id: req_id,
            method: method.to_owned(),
            params,
        })
        .await?;

        loop {
            let Some(env) = self.reader.next_envelope(&mut self.stream).await? else {
                self.pending_exit = Some(SessionExit::Disconnected);
                return Err(CtlError::io(
                    format!("await '{method}' response"),
                    io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("EOF waiting for '{method}' response"),
                    ),
                ));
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
                    if self.drain_unexpected_stream_fds {
                        drain_unexpected_stream_open_async(
                            &self.stream,
                            params,
                            DEFAULT_STREAM_FD_DRAIN_TIMEOUT,
                        )
                        .await?;
                    } else {
                        self.pending_inbound.push_back(Envelope::Notify {
                            method,
                            seq,
                            ts_ms,
                            params,
                        });
                    }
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
                        )
                        .await?;
                    }
                }
                other => self.pending_inbound.push_back(other),
            }
        }
    }

    /// Receives the next buffered or wire [`HostEvent`] (cancel-safe in `tokio::select!`).
    pub async fn next_event(&mut self) -> Result<HostEvent, CtlError> {
        loop {
            let env = if let Some(queued) = self.pending_inbound.pop_front() {
                queued
            } else if let Some(exit) = self.pending_exit.take() {
                return Ok(HostEvent::Exit(exit));
            } else {
                match self.reader.next_envelope(&mut self.stream).await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return Ok(HostEvent::Exit(SessionExit::Disconnected)),
                    Err(err) if err.is_peer_closed() => {
                        return Ok(HostEvent::Exit(SessionExit::Disconnected));
                    }
                    Err(err) => return Err(err),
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
                    if method == "stream.open" && self.drain_unexpected_stream_fds {
                        drain_unexpected_stream_open_async(
                            &self.stream,
                            params,
                            DEFAULT_STREAM_FD_DRAIN_TIMEOUT,
                        )
                        .await?;
                        continue;
                    }
                    let sync = self.cursor.observe_notify(&method, seq, &params);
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
    if is_security_error(err) {
        machine.on_security_halt();
        return AsyncReconnectDisposition::SecurityHalted;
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
            assert!(
                elapsed < Duration::from_secs(2),
                "EVFILT_VNODE async dir watcher should wake well before 5s backoff (took {elapsed:?})"
            );
            Ok(())
        })
    }
}
