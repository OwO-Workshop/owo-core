// SPDX-License-Identifier: Apache-2.0

//! Leaf async `owo-ctl` v2 transport seam shared downward by `daemon.rs` and `bridge_stdio.rs`.
//!
//! Framing, verified connect, cold-`launchd` re-verification, and unexpected `stream.open`
//! draining are owned by `owo_ctl::tokio_host`. This module keeps the product-facing names
//! used by the OSRS daemon and signed stdio bridge.

use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::error::CtlError;
use owo_ctl::model::Envelope;
use owo_ctl::peer::{PeerAuthPolicy, VerifiedPeer};
use owo_ctl::tokio_host::{
    AsyncFrameReader, DEFAULT_STREAM_FD_DRAIN_TIMEOUT,
    connect_verified_async as ctl_connect_verified_async, drain_unexpected_stream_open_async,
    reverify_post_hello_peer as ctl_reverify_post_hello_peer,
    reverify_post_hello_peer_async as ctl_reverify_post_hello_peer_async, write_envelope_async,
    write_raw_frame_async,
};
use serde_json::Map;
use tokio::io::{AsyncRead, AsyncWrite};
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
/// and nesting depth within [`MAX_JSON_DEPTH`]). Full JSON parse stays with envelope readers.
pub fn validate_raw_json_payload(payload: &[u8]) -> Result<(), DaemonError> {
    Ok(owo_ctl::tokio_host::validate_raw_payload_bytes(payload)?)
}

/// Cancel-safe exact-boundary `u32 BE` raw JSON frame reader backed by [`AsyncFrameReader`].
pub struct RawFrameReader {
    inner: AsyncFrameReader,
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
            inner: AsyncFrameReader::new(),
        }
    }

    /// Reads the next validated `u32 BE` JSON frame payload, returning `Ok(None)` on clean EOF.
    pub async fn next_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Vec<u8>>, DaemonError> {
        Ok(self.inner.next_raw_payload(reader).await?)
    }
}

/// Writes a validated `u32 BE` length-prefixed raw JSON frame via `owo_ctl::tokio_host`.
pub async fn write_raw_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), DaemonError> {
    Ok(write_raw_frame_async(writer, payload, MAX_FRAME_BYTES).await?)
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
    Ok(write_envelope_async(writer, envelope, MAX_FRAME_BYTES).await?)
}

/// Re-verifies peer credentials after `hello` via `owo_ctl::tokio_host`.
pub fn reverify_post_hello_peer(
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
    reverify: impl FnOnce(&PeerAuthPolicy) -> Result<VerifiedPeer, CtlError>,
) -> Result<VerifiedPeer, DaemonError> {
    Ok(ctl_reverify_post_hello_peer(
        initial_peer,
        policy,
        reverify,
    )?)
}

/// Async post-`hello` peer re-verification via `owo_ctl::tokio_host`.
pub async fn reverify_post_hello_peer_async(
    stream: &UnixStream,
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, DaemonError> {
    Ok(ctl_reverify_post_hello_peer_async(stream, initial_peer, policy).await?)
}

/// Connects outbound-only to `socket_path` via `owo_ctl::tokio_host`.
pub async fn connect_verified_async(
    socket_path: &Path,
    policy: &PeerAuthPolicy,
) -> Result<(UnixStream, VerifiedPeer), DaemonError> {
    Ok(ctl_connect_verified_async(socket_path, CONNECT_TIMEOUT, policy).await?)
}

/// Validates an unexpected `stream.open` notification and drains any accompanying `SCM_RIGHTS` FD
/// so the control stream stays framed cleanly.
pub async fn drain_unexpected_stream_open(
    stream: &UnixStream,
    params: Map<String, serde_json::Value>,
) -> Result<(), DaemonError> {
    Ok(drain_unexpected_stream_open_async(stream, params, DEFAULT_STREAM_FD_DRAIN_TIMEOUT).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::peer::{CallerOrigin, PeerCodeSigningIdentity};
    use tokio::io::AsyncWriteExt;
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
