// SPDX-License-Identifier: Apache-2.0

//! Leaf async `owo-ctl` v2 transport seam shared downward by `daemon.rs` and `bridge_stdio.rs`.
//!
//! Owns `u32 BE` length-prefixed framing (`RawFrameReader`, `write_raw_frame`, `EnvelopeReader`,
//! `write_envelope`), `MAX_FRAME_BYTES`/`MAX_JSON_DEPTH`/UTF-8 validation, verified `AF_UNIX`
//! connect + build peer-auth policy resolution, cold-`launchd` post-`hello` peer re-verification,
//! and unexpected `stream.open` `SCM_RIGHTS` FD draining. Designed to swap cleanly onto
//! `owo-ctl`'s optional Tokio adapter once `OwO-Workshop/owo-core#587` lands.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::error::CtlError;
use owo_ctl::model::Envelope;
use owo_ctl::peer::{PeerAuthPolicy, VerifiedPeer};
use owo_ctl::stream::{StreamFdKind, StreamTransport};
use owo_ctl::{StreamOpenNotify, is_launchd_socket_activation_peer};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::UnixStream;

use crate::error::DaemonError;

/// `owo-ctl` v2 protocol identifier.
pub const OWO_CTL_PROTOCOL: &str = owo_ctl::PROTOCOL_NAME;

/// `owo-ctl` v2 wire protocol version.
pub const OWO_CTL_VERSION: &str = owo_ctl::PROTOCOL_VERSION_STR;

/// Maximum control-plane frame payload size (`256 KiB`).
pub const MAX_FRAME_BYTES: usize = owo_ctl::MAX_FRAME_BYTES;

/// Maximum JSON nesting depth enforced before invoking `serde_json` (`64`).
pub const MAX_JSON_DEPTH: usize = owo_ctl::MAX_JSON_DEPTH;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_FD_RECV_TIMEOUT: Duration = Duration::from_secs(2);

/// Resolves the `owod.sock` path via `owo_ctl::transport` (fail-closed, zero `/tmp` fallback).
pub fn resolve_socket_path(cli_socket: Option<&Path>) -> Result<PathBuf, DaemonError> {
    if let Some(p) = cli_socket {
        owo_ctl::transport::validate_socket_path(p)?;
        return Ok(p.to_path_buf());
    }
    Ok(owo_ctl::transport::resolve_socket_path()?)
}

/// Resolves the build-appropriate [`PeerAuthPolicy`] via `owo_ctl::resolve_current_build_peer_auth`.
pub fn default_peer_auth_policy() -> Result<PeerAuthPolicy, DaemonError> {
    Ok(owo_ctl::resolve_current_build_peer_auth()?.peer_policy)
}

/// Async wrapper resolving [`default_peer_auth_policy`] off the Tokio executor thread.
pub async fn default_peer_auth_policy_async() -> Result<PeerAuthPolicy, DaemonError> {
    tokio::task::spawn_blocking(default_peer_auth_policy)
        .await
        .map_err(|err| DaemonError::Protocol(format!("peer-auth policy task join error: {err}")))?
}

/// Validates a raw JSON wire frame payload (non-empty, no trailing CR/LF, valid UTF-8,
/// and nesting depth within [`MAX_JSON_DEPTH`]).
pub fn validate_raw_json_payload(payload: &[u8]) -> Result<(), DaemonError> {
    if payload.is_empty() {
        return Err(CtlError::InvalidFrame("zero-length payload is forbidden".into()).into());
    }
    if matches!(payload.last(), Some(b'\n' | b'\r')) {
        return Err(
            CtlError::InvalidFrame("trailing CR/LF is forbidden on wire frames".into()).into(),
        );
    }
    let _ = std::str::from_utf8(payload)
        .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
    owo_ctl::codec::check_json_depth(payload, MAX_JSON_DEPTH)?;
    Ok(())
}

/// Cancel-safe exact-boundary `u32 BE` raw JSON frame reader preserving payload bytes 1:1.
pub struct RawFrameReader {
    header: [u8; 4],
    header_pos: usize,
    body: Vec<u8>,
    body_pos: usize,
}

impl Default for RawFrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl RawFrameReader {
    #[must_use]
    pub fn new() -> Self {
        Self {
            header: [0u8; 4],
            header_pos: 0,
            body: Vec::new(),
            body_pos: 0,
        }
    }

    /// Reads the next validated `u32 BE` JSON frame payload, returning `Ok(None)` on clean EOF.
    pub async fn next_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Vec<u8>>, DaemonError> {
        loop {
            if self.header_pos < 4 {
                let n = reader.read(&mut self.header[self.header_pos..]).await?;
                if n == 0 {
                    if self.header_pos == 0 {
                        return Ok(None);
                    }
                    return Err(DaemonError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated u32 BE frame header at EOF",
                    )));
                }
                self.header_pos += n;
                if self.header_pos < 4 {
                    continue;
                }
                let word = u32::from_be_bytes(self.header);
                let len = match owo_ctl::codec::validate_frame_len(word, MAX_FRAME_BYTES) {
                    Ok(len) => len,
                    Err(err) => {
                        self.header_pos = 0;
                        return Err(err.into());
                    }
                };
                self.body.resize(len, 0);
                self.body_pos = 0;
            }

            let n = reader.read(&mut self.body[self.body_pos..]).await?;
            if n == 0 {
                return Err(DaemonError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated JSON frame body at EOF",
                )));
            }
            self.body_pos += n;
            if self.body_pos == self.body.len() {
                let payload = std::mem::take(&mut self.body);
                self.header_pos = 0;
                self.body_pos = 0;
                validate_raw_json_payload(&payload)?;
                return Ok(Some(payload));
            }
        }
    }
}

/// Writes a validated `u32 BE` length-prefixed raw JSON frame and flushes immediately.
pub async fn write_raw_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), DaemonError> {
    let len = u32::try_from(payload.len()).map_err(|_| CtlError::FrameTooLarge {
        len: payload.len(),
        max: MAX_FRAME_BYTES,
    })?;
    let _ = owo_ctl::codec::validate_frame_len(len, MAX_FRAME_BYTES)?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Typed `owo_ctl::model::Envelope` reader layered over [`RawFrameReader`].
pub struct EnvelopeReader {
    raw: RawFrameReader,
}

impl Default for EnvelopeReader {
    fn default() -> Self {
        Self::new()
    }
}

impl EnvelopeReader {
    #[must_use]
    pub fn new() -> Self {
        Self {
            raw: RawFrameReader::new(),
        }
    }

    /// Reads and validates the next typed [`Envelope`], returning `Ok(None)` on clean EOF.
    pub async fn next_envelope<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Envelope>, DaemonError> {
        let Some(bytes) = self.raw.next_frame(reader).await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
}

/// Validates, encodes, and writes a typed [`Envelope`] as a `u32 BE` length-prefixed JSON frame.
pub async fn write_envelope<W: AsyncWrite + Unpin>(
    writer: &mut W,
    envelope: &Envelope,
) -> Result<(), DaemonError> {
    envelope.validate()?;
    let bytes = serde_json::to_vec(envelope)?;
    write_raw_frame(writer, &bytes).await
}

/// Re-verifies peer credentials after `hello` completes when the initial connect landed on a cold
/// macOS `launchd` socket-activation stub (`uid == 0, pid == 1`).
pub fn reverify_post_hello_peer(
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
    reverify: impl FnOnce(&PeerAuthPolicy) -> Result<VerifiedPeer, CtlError>,
) -> Result<VerifiedPeer, DaemonError> {
    if !is_launchd_socket_activation_peer(initial_peer.euid, initial_peer.pid) {
        return Ok(initial_peer.clone());
    }
    let refreshed = reverify(policy)?;
    if is_launchd_socket_activation_peer(refreshed.euid, refreshed.pid) {
        return Err(CtlError::PeerAuth(
            "cold launchd peer did not transition to user-UID daemon after hello handshake".into(),
        )
        .into());
    }
    if policy.verify_code_signing && refreshed.code_signing.is_none() {
        return Err(CtlError::PeerAuth(
            "post-handshake re-verification omitted required code-signing identity".into(),
        )
        .into());
    }
    Ok(refreshed)
}

/// Async post-`hello` peer re-verification for a connected [`UnixStream`].
pub async fn reverify_post_hello_peer_async(
    stream: &UnixStream,
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, DaemonError> {
    if !is_launchd_socket_activation_peer(initial_peer.euid, initial_peer.pid) {
        return Ok(initial_peer.clone());
    }
    // SAFETY: `F_DUPFD_CLOEXEC` atomically duplicates a live socket descriptor with `FD_CLOEXEC`.
    let dup_raw = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw < 0 {
        return Err(DaemonError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `dup_raw` is a fresh descriptor returned by `fcntl`.
    let dup_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };
    let peer_clone = initial_peer.clone();
    let policy_clone = policy.clone();
    tokio::task::spawn_blocking(move || {
        reverify_post_hello_peer(&peer_clone, &policy_clone, |p| {
            owo_ctl::verify_client_peer_with_policy(dup_fd.as_raw_fd(), p)
        })
    })
    .await
    .map_err(|err| DaemonError::Protocol(format!("peer re-verification task join error: {err}")))?
}

/// Connects outbound-only to `socket_path` via `owo_ctl::transport::connect_verified_with_policy`
/// and converts the verified socket into a non-blocking Tokio [`UnixStream`].
pub async fn connect_verified_async(
    socket_path: &Path,
    policy: &PeerAuthPolicy,
) -> Result<(UnixStream, VerifiedPeer), DaemonError> {
    let path = socket_path.to_path_buf();
    let policy = policy.clone();
    let (std_stream, peer) = tokio::task::spawn_blocking(move || {
        let (stream, peer) =
            owo_ctl::transport::connect_verified_with_policy(&path, CONNECT_TIMEOUT, &policy)?;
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
    .map_err(|err| DaemonError::Protocol(format!("connect task join error: {err}")))??;

    let stream = UnixStream::from_std(std_stream)?;
    Ok((stream, peer))
}

async fn try_ctl_read_async<T>(
    stream: &UnixStream,
    mut op: impl FnMut(RawFd) -> Result<T, CtlError>,
) -> Result<T, DaemonError> {
    loop {
        stream.readable().await?;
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
                    return Err(ctl.into());
                }
                return Err(DaemonError::Io(err));
            }
        }
    }
}

fn resolve_stream_fd_kind(notify: &StreamOpenNotify) -> Option<StreamFdKind> {
    if let Some(fd_kind) = notify.fd_kind {
        return Some(fd_kind);
    }
    match notify.transport {
        Some(StreamTransport::Shm) => Some(StreamFdKind::Shm),
        Some(StreamTransport::Fd) => Some(StreamFdKind::Socket),
        _ => None,
    }
}

/// Validates an unexpected `stream.open` notification and drains any accompanying `SCM_RIGHTS` FD
/// so the control stream stays framed cleanly.
pub async fn drain_unexpected_stream_open(
    stream: &UnixStream,
    params: Map<String, Value>,
) -> Result<(), DaemonError> {
    let notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))
        .map_err(|err| CtlError::InvalidParams(format!("malformed stream.open notify: {err}")))?;
    notify.validate()?;
    if let Some(expected_kind) = resolve_stream_fd_kind(&notify) {
        let _ = tokio::time::timeout(
            STREAM_FD_RECV_TIMEOUT,
            try_ctl_read_async(stream, |fd| {
                owo_ctl::stream::drain_stream_fd(fd, expected_kind)
            }),
        )
        .await
        .map_err(|_| {
            DaemonError::Protocol("timed out draining unexpected stream.open SCM_RIGHTS FD".into())
        })??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::peer::{CallerOrigin, PeerCodeSigningIdentity};
    use tokio::io::duplex;

    #[test]
    fn cold_launchd_post_hello_reverification_fails_closed() -> Result<(), DaemonError> {
        let launchd_peer = VerifiedPeer {
            euid: 0,
            egid: 0,
            pid: 1,
            pidversion: 1,
            audit_token: [0, 0, 0, 0, 0, 1, 0, 1],
            code_signing: None,
            origin: CallerOrigin::LocalCli,
        };
        let signed_user_peer = VerifiedPeer {
            euid: 501,
            egid: 20,
            pid: 9999,
            pidversion: 1,
            audit_token: [0, 501, 20, 0, 0, 9999, 0, 1],
            code_signing: Some(PeerCodeSigningIdentity {
                signing_identifier: Some("dev.owo.owod".into()),
                team_identifier: Some("TEAM123456".into()),
                is_adhoc: false,
                is_valid: true,
            }),
            origin: CallerOrigin::LocalCli,
        };
        let strict_policy = PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: Some("TEAM123456".into()),
            ..PeerAuthPolicy::default()
        };

        assert!(matches!(
            reverify_post_hello_peer(&launchd_peer, &strict_policy, |_| Ok(launchd_peer.clone())),
            Err(DaemonError::SecurityHalted(_))
        ));
        assert!(matches!(
            reverify_post_hello_peer(&launchd_peer, &strict_policy, |_| Err(CtlError::PeerAuth(
                "team mismatch".into()
            ))),
            Err(DaemonError::SecurityHalted(_))
        ));
        let ok = reverify_post_hello_peer(&launchd_peer, &strict_policy, |_| {
            Ok(signed_user_peer.clone())
        })?;
        assert_eq!(ok.pid, 9999);
        Ok(())
    }

    #[tokio::test]
    async fn raw_frame_reader_rejects_oversized_trailing_newline_deep_json_and_invalid_utf8()
    -> Result<(), Box<dyn std::error::Error>> {
        // Oversized length header (> MAX_FRAME_BYTES)
        let (mut tx, mut rx) = duplex(64);
        let bad_len = u32::try_from(MAX_FRAME_BYTES + 1)?;
        tx.write_all(&bad_len.to_be_bytes()).await?;
        let mut reader = RawFrameReader::new();
        assert!(matches!(
            reader.next_frame(&mut rx).await,
            Err(DaemonError::Ctl(CtlError::FrameTooLarge { .. }))
        ));

        // Trailing newline rejected
        let (mut tx2, mut rx2) = duplex(64);
        let payload = b"{}\n";
        tx2.write_all(&u32::try_from(payload.len())?.to_be_bytes())
            .await?;
        tx2.write_all(payload).await?;
        let mut reader2 = RawFrameReader::new();
        assert!(matches!(
            reader2.next_frame(&mut rx2).await,
            Err(DaemonError::Ctl(CtlError::InvalidFrame(_)))
        ));

        // Excessive JSON depth (> MAX_JSON_DEPTH = 64) rejected
        let (mut tx3, mut rx3) = duplex(512);
        let mut deep = Vec::with_capacity((MAX_JSON_DEPTH + 1) * 2);
        deep.resize(MAX_JSON_DEPTH + 1, b'[');
        deep.resize((MAX_JSON_DEPTH + 1) * 2, b']');
        tx3.write_all(&u32::try_from(deep.len())?.to_be_bytes())
            .await?;
        tx3.write_all(&deep).await?;
        let mut reader3 = RawFrameReader::new();
        assert!(matches!(
            reader3.next_frame(&mut rx3).await,
            Err(DaemonError::Ctl(CtlError::JsonDepthExceeded { .. }))
        ));

        // Invalid UTF-8 rejected
        let (mut tx4, mut rx4) = duplex(64);
        let bad_utf8: &[u8] = &[0x7B, 0xFF, 0xFE, 0x7D];
        tx4.write_all(&u32::try_from(bad_utf8.len())?.to_be_bytes())
            .await?;
        tx4.write_all(bad_utf8).await?;
        let mut reader4 = RawFrameReader::new();
        assert!(matches!(
            reader4.next_frame(&mut rx4).await,
            Err(DaemonError::Ctl(CtlError::InvalidUtf8(_)))
        ));
        Ok(())
    }
}
