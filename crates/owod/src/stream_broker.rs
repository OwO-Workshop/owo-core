//! `stream.open` binary data-plane broker (`CHARTER.md` §§3, 10.2; `v2-master.md` §0a.3, §7.1 #2/#7):
//! - Negotiates strictly `fd` (`SCM_RIGHTS`: `socket` | `shm` | `blob`) or `inband` (zero
//!   `direct_socket_path` / `unix_path`).
//! - Enforces `<= MAX_OPEN_STREAMS_PER_PEER` (`32`) per session, local-only `"scm_rights"` gating,
//!   Team-ID code-signing gating on all `shm` descriptors (both `shm` and `fd` + `fd_kind=shm`),
//!   and `(owner_pid, pidversion)` stream ownership tracking.
//! - Passes exactly 1 POSIX FD via `SCM_RIGHTS`, fails closed on `MSG_CTRUNC` / `0` / `> 1` FDs
//!   without leaking descriptors, and immediately drops the hub's copy so `owod` stays at `0%`
//!   data-plane CPU and live streams survive `hub.draining` restarts.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use owo_ctl::{
    CtlError, ErrorCode, FEATURE_SCM_RIGHTS, MAX_OPEN_STREAMS_PER_PEER, MAX_SHM_BYTES,
    PeerCodeSigningIdentity, RESERVED_HOST_LOCAL, SHM_HEADER_BYTES, ShmRegion, StreamFdKind,
    StreamOpenParams, StreamOpenResult, StreamTransport, recv_stream_fd, send_stream_fd,
    set_fd_cloexec, set_nosigpipe,
};
use serde_json::Map;

use crate::registry::OwnerIdentity;

/// Default shared-memory payload size (`4 KiB`) when `stream.open` negotiates `shm` without
/// specifying `max_bytes`.
pub const DEFAULT_SHM_PAYLOAD_BYTES: usize = 4_096;

/// Peer context required to negotiate a `stream.open` transport fail-closed.
#[derive(Debug, Clone)]
pub struct StreamPeerContext<'a> {
    pub session_id: &'a str,
    pub owner: OwnerIdentity,
    pub direct_local_socket: bool,
    pub negotiated_scm_rights: bool,
    pub local_host_id: Option<&'a str>,
    pub enforce_team_id_for_owo: bool,
    pub required_team_id: Option<&'a str>,
    pub peer_code_signing: Option<&'a PeerCodeSigningIdentity>,
}

/// Tracked metadata for an open brokered stream (zero FDs retained inside the hub).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveStream {
    pub stream_id: u32,
    pub caller_session_id: String,
    pub caller_owner: OwnerIdentity,
    pub target_service_id: String,
    pub target_session_id: Option<String>,
    pub purpose: String,
    pub transport: StreamTransport,
    pub fd_kind: Option<StreamFdKind>,
}

/// Outcome of brokering a `stream.open` request.
#[derive(Debug)]
pub struct BrokeredStream {
    pub result: StreamOpenResult,
    /// When `transport == StreamTransport::Fd` and `fd_kind == Some(StreamFdKind::Socket)`,
    /// holds `(caller_fd, service_fd)` ready for immediate 1-FD `SCM_RIGHTS` handoff + drop.
    pub socketpair: Option<(OwnedFd, OwnedFd)>,
    /// When `shm` is negotiated, holds the unlinked `0600` seqlock FD ready for 1-FD `SCM_RIGHTS`
    /// handoff + drop.
    pub shm_handoff: Option<(ShmRegion, OwnedFd)>,
}

/// Stateless-data-plane broker managing `stream.open` negotiation, per-peer quotas,
/// `(owner_pid, pidversion)` cleanup, and 1-FD `SCM_RIGHTS` handoff.
#[derive(Debug)]
pub struct StreamBroker {
    next_stream_id: AtomicU32,
    streams: HashMap<u32, ActiveStream>,
    session_counts: HashMap<String, usize>,
}

impl Default for StreamBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamBroker {
    /// Creates a new [`StreamBroker`] with `stream_id` starting at `1`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_stream_id: AtomicU32::new(1),
            streams: HashMap::new(),
            session_counts: HashMap::new(),
        }
    }

    /// Returns the number of currently active streams for `session_id`.
    #[must_use]
    pub fn active_count_for_session(&self, session_id: &str) -> usize {
        self.session_counts.get(session_id).copied().unwrap_or(0)
    }

    /// Negotiates a `stream.open` transport under Red-Team Invariants #2, #6, and #7,
    /// allocates a `stream_id >= 1`, and creates any ephemeral OS descriptor pair/file ready
    /// for immediate 1-FD handoff.
    pub fn open_stream(
        &mut self,
        ctx: &StreamPeerContext<'_>,
        params: &StreamOpenParams,
        shm_dir: Option<&Path>,
        target_session_id: Option<String>,
    ) -> Result<BrokeredStream, CtlError> {
        params.validate()?;

        let open_for_session = self.active_count_for_session(ctx.session_id);
        if open_for_session >= MAX_OPEN_STREAMS_PER_PEER {
            return Err(CtlError::stream(
                ErrorCode::ResourceExhausted,
                format!("open stream quota ({MAX_OPEN_STREAMS_PER_PEER}) exhausted for peer"),
            ));
        }

        let is_local_target = params.host_id.as_deref().is_none_or(|h| {
            h == RESERVED_HOST_LOCAL || ctx.local_host_id == Some(h)
        });
        let allow_scm = ctx.direct_local_socket && is_local_target && ctx.negotiated_scm_rights;
        let allow_shm = allow_scm
            && (!ctx.enforce_team_id_for_owo
                || match ctx.required_team_id {
                    Some(req) => ctx.peer_code_signing.as_ref().is_some_and(|sig| {
                        sig.is_valid
                            && !sig.is_adhoc
                            && !req.is_empty()
                            && sig.team_identifier.as_deref() == Some(req)
                    }),
                    // Local ad-hoc release builds have no configured Team ID: permit same-UID
                    // peers unless code-signing verification reported an invalid signature.
                    None => ctx.peer_code_signing.as_ref().is_none_or(|sig| sig.is_valid),
                });

        // Enforce `allow_shm` on BOTH `transport: "shm"` and `transport: "fd", fd_kind: "shm"`
        // so unsigned/ad-hoc peers can never bypass Team-ID SHM gating.
        let selected = params
            .transports
            .iter()
            .find(|t| match t {
                StreamTransport::Fd => {
                    if params.fd_kind == Some(StreamFdKind::Shm) {
                        allow_shm
                    } else {
                        allow_scm
                    }
                }
                StreamTransport::Shm => allow_shm,
                StreamTransport::Inband => true,
                _ => false,
            })
            .cloned();
        let Some(transport) = selected else {
            return Err(CtlError::stream(
                ErrorCode::UnsupportedTransport,
                format!(
                    "requested stream transport requires negotiated '{FEATURE_SCM_RIGHTS}' on a direct local socket (and Team-ID signing for shm)"
                ),
            ));
        };

        let (fd_kind, shm_bytes, socketpair, shm_handoff) = match &transport {
            StreamTransport::Inband => (None, None, None, None),
            StreamTransport::Fd => {
                let kind = params.fd_kind.unwrap_or(StreamFdKind::Socket);
                match kind {
                    StreamFdKind::Socket => {
                        let pair = create_socketpair()?;
                        (Some(StreamFdKind::Socket), None, Some(pair), None)
                    }
                    StreamFdKind::Shm => {
                        let (region, fd, total_bytes) =
                            create_broker_shm(shm_dir, params.max_bytes)?;
                        (
                            Some(StreamFdKind::Shm),
                            Some(total_bytes),
                            None,
                            Some((region, fd)),
                        )
                    }
                    StreamFdKind::Blob => (Some(StreamFdKind::Blob), None, None, None),
                }
            }
            StreamTransport::Shm => {
                let (region, fd, total_bytes) = create_broker_shm(shm_dir, params.max_bytes)?;
                (
                    Some(StreamFdKind::Shm),
                    Some(total_bytes),
                    None,
                    Some((region, fd)),
                )
            }
            other => {
                return Err(CtlError::stream(
                    ErrorCode::UnsupportedTransport,
                    format!("unsupported stream transport '{}'", other.as_str()),
                ));
            }
        };

        let stream_id = self.allocate_stream_id();
        let result = StreamOpenResult {
            stream_id,
            transport: transport.clone(),
            fd_kind,
            shm_bytes,
            extra: Map::new(),
        };
        result.validate()?;

        self.streams.insert(
            stream_id,
            ActiveStream {
                stream_id,
                caller_session_id: ctx.session_id.to_owned(),
                caller_owner: ctx.owner,
                target_service_id: params.service_id.clone(),
                target_session_id,
                purpose: params.purpose.clone(),
                transport,
                fd_kind,
            },
        );
        *self
            .session_counts
            .entry(ctx.session_id.to_owned())
            .or_insert(0) += 1;

        Ok(BrokeredStream {
            result,
            socketpair,
            shm_handoff,
        })
    }

    /// Verifies that `stream_id` is an active `inband` stream accessible to `sender_session_id`
    /// (either caller or target).
    pub fn authorize_inband_stream(
        &self,
        stream_id: u32,
        sender_session_id: &str,
    ) -> Result<&ActiveStream, CtlError> {
        if stream_id == 0 {
            return Err(CtlError::InvalidParams("stream_id must be >= 1".into()));
        }
        let Some(stream) = self.streams.get(&stream_id) else {
            return Err(CtlError::InvalidParams(format!(
                "unknown stream_id {stream_id}"
            )));
        };
        if stream.transport != StreamTransport::Inband {
            return Err(CtlError::stream(
                ErrorCode::UnsupportedTransport,
                format!(
                    "stream {stream_id} uses '{}' transport, not 'inband'",
                    stream.transport.as_str()
                ),
            ));
        }
        let is_caller = stream.caller_session_id == sender_session_id;
        let is_target = stream.target_session_id.as_deref() == Some(sender_session_id);
        if !is_caller && !is_target {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!("session '{sender_session_id}' is not an endpoint of stream {stream_id}"),
            ));
        }
        Ok(stream)
    }

    /// Resolves the opposite peer's `session_id` for bidirectional `inband` / `stream.credit`
    /// routing, failing closed on unknown, non-inband, unauthorized, or unbound streams.
    pub fn resolve_inband_peer(
        &self,
        stream_id: u32,
        sender_session_id: &str,
    ) -> Result<&str, CtlError> {
        let stream = self.authorize_inband_stream(stream_id, sender_session_id)?;
        if stream.caller_session_id == sender_session_id {
            stream.target_session_id.as_deref().ok_or_else(|| {
                CtlError::stream(
                    ErrorCode::Unavailable,
                    format!("stream {stream_id} has no bound target peer session"),
                )
            })
        } else {
            Ok(stream.caller_session_id.as_str())
        }
    }

    /// Authorizes and closes `stream_id` on behalf of either endpoint (`caller_session_id` or
    /// `target_session_id`), releasing the caller's quota slot and returning the opposite peer's
    /// `session_id` (if bound) so `stream.close` can be forwarded.
    pub fn close_stream_for_session(
        &mut self,
        stream_id: u32,
        sender_session_id: &str,
    ) -> Result<Option<String>, CtlError> {
        if stream_id == 0 {
            return Err(CtlError::InvalidParams("stream_id must be >= 1".into()));
        }
        let peer_session = {
            let Some(stream) = self.streams.get(&stream_id) else {
                return Err(CtlError::InvalidParams(format!(
                    "unknown stream_id {stream_id}"
                )));
            };
            if stream.caller_session_id == sender_session_id {
                stream.target_session_id.clone()
            } else if stream.target_session_id.as_deref() == Some(sender_session_id) {
                Some(stream.caller_session_id.clone())
            } else {
                return Err(CtlError::stream(
                    ErrorCode::Forbidden,
                    format!("session '{sender_session_id}' cannot close stream {stream_id}"),
                ));
            }
        };
        let _ = self.close_stream(stream_id);
        Ok(peer_session)
    }

    /// Closes/releases one active stream slot by `stream_id`.
    pub fn close_stream(&mut self, stream_id: u32) -> Option<ActiveStream> {
        let removed = self.streams.remove(&stream_id)?;
        decrement_session_count(&mut self.session_counts, &removed.caller_session_id);
        Some(removed)
    }

    /// Releases all stream slots owned by `session_id` (plus any `inband` streams whose target
    /// session disconnected).
    pub fn cleanup_session(&mut self, session_id: &str) -> usize {
        let ids: Vec<u32> = self
            .streams
            .iter()
            .filter_map(|(&id, s)| {
                let owns_slot = s.caller_session_id == session_id;
                let target_inband = s.transport == StreamTransport::Inband
                    && s.target_session_id.as_deref() == Some(session_id);
                (owns_slot || target_inband).then_some(id)
            })
            .collect();
        for &id in &ids {
            if let Some(removed) = self.streams.remove(&id) {
                decrement_session_count(&mut self.session_counts, &removed.caller_session_id);
            }
        }
        ids.len()
    }

    /// Releases all stream slots stamped with exact `(owner.pid, owner.pidversion)`.
    pub fn cleanup_owner(&mut self, owner: OwnerIdentity) -> usize {
        let ids: Vec<u32> = self
            .streams
            .iter()
            .filter_map(|(&id, s)| (s.caller_owner == owner).then_some(id))
            .collect();
        for &id in &ids {
            if let Some(removed) = self.streams.remove(&id) {
                decrement_session_count(&mut self.session_counts, &removed.caller_session_id);
            }
        }
        ids.len()
    }

    fn allocate_stream_id(&self) -> u32 {
        loop {
            let id = self.next_stream_id.fetch_add(1, Ordering::AcqRel);
            if id != 0 && !self.streams.contains_key(&id) {
                return id;
            }
        }
    }
}

fn decrement_session_count(counts: &mut HashMap<String, usize>, session_id: &str) {
    if let Some(cnt) = counts.get_mut(session_id) {
        *cnt = cnt.saturating_sub(1);
        if *cnt == 0 {
            counts.remove(session_id);
        }
    }
}

fn create_broker_shm(
    shm_dir: Option<&Path>,
    max_bytes: Option<u64>,
) -> Result<(ShmRegion, OwnedFd, u64), CtlError> {
    let Some(dir) = shm_dir else {
        return Err(CtlError::stream(
            ErrorCode::UnsupportedTransport,
            "shm transport unavailable: hub shm directory is not configured",
        ));
    };
    let payload_bytes = match max_bytes {
        Some(requested) => {
            let cap = usize::try_from(requested).map_err(|_| {
                CtlError::InvalidParams(format!("shm max_bytes {requested} exceeds platform usize"))
            })?;
            let max_payload = MAX_SHM_BYTES.saturating_sub(SHM_HEADER_BYTES);
            if cap == 0 || cap > max_payload {
                return Err(CtlError::InvalidParams(format!(
                    "shm payload bytes {cap} outside 1..={max_payload}"
                )));
            }
            cap
        }
        None => DEFAULT_SHM_PAYLOAD_BYTES,
    };
    let (region, fd) = ShmRegion::create_unlinked(dir, payload_bytes)?;
    let total_bytes = (SHM_HEADER_BYTES + payload_bytes) as u64;
    Ok((region, fd, total_bytes))
}

/// Duplicates `fd` atomically with `FD_CLOEXEC` set (`F_DUPFD_CLOEXEC`).
pub fn dup_fd_cloexec(fd: RawFd) -> Result<OwnedFd, CtlError> {
    // SAFETY: `F_DUPFD_CLOEXEC` takes a single `c_int` minimum fd argument (0).
    let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(CtlError::io(
            "fcntl(F_DUPFD_CLOEXEC)",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: `raw` is a fresh non-negative descriptor returned by `F_DUPFD_CLOEXEC`.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Creates a connected `AF_UNIX` `SOCK_STREAM` socket pair with `FD_CLOEXEC`, `SO_NOSIGPIPE`,
/// and best-effort full-MTU `SO_SNDBUF`/`SO_RCVBUF` applied immediately on both ends
/// (zero leaked descriptors on any error path).
pub fn create_socketpair() -> Result<(OwnedFd, OwnedFd), CtlError> {
    let mut fds = [-1 as RawFd; 2];
    // SAFETY: `fds` is a valid writable 2-element `c_int` array for `socketpair(2)`.
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(CtlError::io(
            "socketpair(AF_UNIX, SOCK_STREAM)",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: Both descriptors are freshly opened by `socketpair(2)` when `rc == 0`.
    let fd_a = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: Distinct second descriptor opened by `socketpair(2)`.
    let fd_b = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_fd_cloexec(fd_a.as_raw_fd())?;
    set_fd_cloexec(fd_b.as_raw_fd())?;
    set_nosigpipe(fd_a.as_raw_fd())?;
    set_nosigpipe(fd_b.as_raw_fd())?;
    owo_ctl::transport::tune_af_unix_buffers(fd_a.as_raw_fd())?;
    owo_ctl::transport::tune_af_unix_buffers(fd_b.as_raw_fd())?;
    Ok((fd_a, fd_b))
}

/// Sends `payload` (`>= 1` B) and exactly 1 FD over `sock_fd` via `SCM_RIGHTS`, then immediately
/// closes the hub's [`OwnedFd`] copy so `owod` exits the data path (`0%` hub CPU).
pub fn handoff_one_fd(sock_fd: RawFd, payload: &[u8], fd: OwnedFd) -> Result<usize, CtlError> {
    let sent = send_stream_fd(sock_fd, payload, fd.as_fd())?;
    drop(fd);
    Ok(sent)
}

/// Relays exactly 1 `SCM_RIGHTS` FD from `from_sock` to `to_sock`, enforcing `MSG_CTRUNC`,
/// `FD_CLOEXEC`, and `fstat(2)` `expected_kind` verification, then immediately closing the hub's
/// copy of the FD.
pub fn relay_one_fd(
    from_sock: RawFd,
    to_sock: RawFd,
    expected_kind: StreamFdKind,
    buf: &mut [u8],
) -> Result<usize, CtlError> {
    let (n, fd) = recv_stream_fd(from_sock, buf, expected_kind)?;
    handoff_one_fd(to_sock, &buf[..n], fd)
}
