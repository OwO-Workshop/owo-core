// SPDX-License-Identifier: Apache-2.0

//! OwO-signed `--bridge-stdio` relay helper (`owo-osrsd --bridge-stdio --socket <path>`):
//! connects outbound-only to `owod.sock` via `owo-ctl` verified peer auth and relays
//! `u32 BE` length-prefixed JSON frames 1:1 over anonymous `stdin`/`stdout` pipes
//! (`MAX_FRAME_BYTES` and `MAX_JSON_DEPTH` enforced, zero side sockets, zero TCP).

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use owo_ctl::MAX_FRAME_BYTES;
use owo_ctl::peer::{PeerAuthPolicy, VerifiedPeer};
use owo_ctl::tokio_host::{
    AsyncFrameReader, connect_verified_async, default_peer_auth_policy_async,
    reverify_post_hello_peer_async, write_raw_frame_async,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::error::DaemonError;

const BRIDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Hook invoked once before forwarding the first server reply frame (the `hello` response)
/// from `owod` to `stdout`, enabling fail-closed cold-`launchd` peer re-verification and
/// deterministic in-process tests.
pub trait PostHelloVerifier<S> {
    fn verify_post_hello(
        &mut self,
        stream: &S,
    ) -> impl Future<Output = Result<(), DaemonError>> + Send;
}

impl<S: Sync> PostHelloVerifier<S> for () {
    async fn verify_post_hello(&mut self, _stream: &S) -> Result<(), DaemonError> {
        Ok(())
    }
}

struct ConnectedPeerVerifier<'a> {
    initial_peer: &'a VerifiedPeer,
    policy: &'a PeerAuthPolicy,
}

impl PostHelloVerifier<UnixStream> for ConnectedPeerVerifier<'_> {
    async fn verify_post_hello(&mut self, stream: &UnixStream) -> Result<(), DaemonError> {
        reverify_post_hello_peer_async(stream, self.initial_peer, self.policy).await?;
        Ok(())
    }
}

/// Relays validated `u32 BE` frames between generic stdio and socket streams.
///
/// The first server reply is held until [`PostHelloVerifier::verify_post_hello`] succeeds.
pub async fn relay_stdio_io<R, W, S, V>(
    mut stdin: R,
    mut stdout: W,
    mut sock: S,
    mut verifier: V,
) -> Result<(), DaemonError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
    V: PostHelloVerifier<S>,
{
    let mut stdin_reader = AsyncFrameReader::new();
    let mut sock_reader = AsyncFrameReader::new();
    let mut reverified_post_hello = false;

    loop {
        tokio::select! {
            biased;
            in_res = stdin_reader.next_raw_payload(&mut stdin) => {
                let Some(payload) = in_res? else {
                    let _ = sock.shutdown().await;
                    return Ok(());
                };
                write_raw_frame_async(&mut sock, &payload, MAX_FRAME_BYTES).await?;
            }
            sock_res = sock_reader.next_raw_payload(&mut sock) => {
                let Some(payload) = sock_res? else {
                    let _ = stdout.flush().await;
                    return Ok(());
                };
                // Hold the first owod reply until post-hello peer re-verification succeeds.
                if !reverified_post_hello {
                    verifier.verify_post_hello(&sock).await?;
                    reverified_post_hello = true;
                }
                write_raw_frame_async(&mut stdout, &payload, MAX_FRAME_BYTES).await?;
            }
        }
    }
}

/// Relays validated `u32 BE` length-prefixed JSON frames 1:1 between `stdin`/`stdout` and a
/// connected `owod` Unix stream until either side closes cleanly or an error occurs.
pub async fn relay_stdio_streams<R, W>(
    stdin: R,
    stdout: W,
    sock: UnixStream,
    peer_ctx: Option<(&VerifiedPeer, &PeerAuthPolicy)>,
) -> Result<(), DaemonError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match peer_ctx {
        Some((initial_peer, policy)) => {
            relay_stdio_io(
                stdin,
                stdout,
                sock,
                ConnectedPeerVerifier {
                    initial_peer,
                    policy,
                },
            )
            .await
        }
        None => relay_stdio_io(stdin, stdout, sock, ()).await,
    }
}

/// Runs `owo-osrsd --bridge-stdio` connecting outbound-only to `socket_path` with the
/// build-appropriate `owo-ctl` peer-auth policy.
pub async fn run_bridge_stdio(socket_path: &Path) -> Result<(), DaemonError> {
    let policy = default_peer_auth_policy_async().await?;
    run_bridge_stdio_with_policy(socket_path, policy).await
}

/// Runs `owo-osrsd --bridge-stdio` with an explicit [`PeerAuthPolicy`].
pub async fn run_bridge_stdio_with_policy(
    socket_path: &Path,
    policy: PeerAuthPolicy,
) -> Result<(), DaemonError> {
    owo_ctl::transport::validate_socket_path(socket_path)?;
    let (sock, peer) = connect_verified_async(socket_path, BRIDGE_CONNECT_TIMEOUT, &policy).await?;
    relay_stdio_streams(
        tokio::io::stdin(),
        tokio::io::stdout(),
        sock,
        Some((&peer, &policy)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::MAX_JSON_DEPTH;
    use owo_ctl::error::CtlError;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    struct FailingPeerAuthVerifier;

    impl<S: Sync> PostHelloVerifier<S> for FailingPeerAuthVerifier {
        async fn verify_post_hello(&mut self, _stream: &S) -> Result<(), DaemonError> {
            Err(CtlError::PeerAuth(
                "cold launchd peer failed post-hello Team ID re-verification".into(),
            )
            .into())
        }
    }

    #[tokio::test]
    async fn relay_forwards_u32_be_json_frames_bidirectionally_and_exits_on_eof()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut fake_stdin_tx, fake_stdin_rx) = duplex(8192);
        let (fake_stdout_tx, mut fake_stdout_rx) = duplex(8192);
        let (sock_bridge, mut sock_server) = UnixStream::pair()?;

        let relay = tokio::spawn(async move {
            relay_stdio_streams(fake_stdin_rx, fake_stdout_tx, sock_bridge, None).await
        });

        // Bridge -> owod
        let req_bytes = br#"{"type":"req","id":1,"method":"hello","params":{}}"#;
        write_raw_frame_async(&mut fake_stdin_tx, req_bytes, MAX_FRAME_BYTES).await?;

        let mut server_reader = AsyncFrameReader::new();
        let received = server_reader
            .next_raw_payload(&mut sock_server)
            .await?
            .ok_or("expected frame on server socket")?;
        assert_eq!(received, req_bytes);

        // owod -> Bridge
        let resp_bytes = br#"{"type":"res","id":1,"ok":true,"result":{"protocol":"owo-ctl"}}"#;
        write_raw_frame_async(&mut sock_server, resp_bytes, MAX_FRAME_BYTES).await?;

        let mut stdout_reader = AsyncFrameReader::new();
        let echoed = stdout_reader
            .next_raw_payload(&mut fake_stdout_rx)
            .await?
            .ok_or("expected frame on stdout")?;
        assert_eq!(echoed, resp_bytes);

        // Closing stdin cleanly finishes the relay with Ok(()).
        drop(fake_stdin_tx);
        relay.await??;
        Ok(())
    }

    #[tokio::test]
    async fn relay_post_hello_peer_auth_failure_halts_before_forwarding_to_stdout()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut fake_stdin_tx, fake_stdin_rx) = duplex(8192);
        let (fake_stdout_tx, mut fake_stdout_rx) = duplex(8192);
        let (sock_bridge, mut sock_server) = duplex(8192);

        let relay = tokio::spawn(async move {
            relay_stdio_io(
                fake_stdin_rx,
                fake_stdout_tx,
                sock_bridge,
                FailingPeerAuthVerifier,
            )
            .await
        });

        // Bridge sends hello request to owod.
        let req_bytes = br#"{"type":"req","id":1,"method":"hello","params":{}}"#;
        write_raw_frame_async(&mut fake_stdin_tx, req_bytes, MAX_FRAME_BYTES).await?;

        let mut server_reader = AsyncFrameReader::new();
        let received = server_reader
            .next_raw_payload(&mut sock_server)
            .await?
            .ok_or("expected hello frame on mock server")?;
        assert_eq!(received, req_bytes);

        // Mock server sends hello reply; post-hello hook fails closed with PeerAuth.
        let resp_bytes = br#"{"type":"res","id":1,"ok":true,"result":{"protocol":"owo-ctl"}}"#;
        write_raw_frame_async(&mut sock_server, resp_bytes, MAX_FRAME_BYTES).await?;

        let err = relay.await?;
        assert!(
            matches!(err, Err(DaemonError::SecurityHalted(CtlError::PeerAuth(_)))),
            "expected SecurityHalted(PeerAuth), got {err:?}"
        );

        // Crucial invariant: zero bytes were forwarded to stdout before the security halt.
        let mut leaked = Vec::new();
        let n = fake_stdout_rx.read_to_end(&mut leaked).await?;
        assert_eq!(
            n, 0,
            "hello reply must not leak to stdout before post-hello re-verification"
        );
        Ok(())
    }

    #[tokio::test]
    async fn relay_rejects_excessive_json_depth_and_invalid_utf8_without_forwarding()
    -> Result<(), Box<dyn std::error::Error>> {
        // Case 1: JSON depth > MAX_JSON_DEPTH (64) must fail closed without forwarding bytes.
        {
            let (mut fake_stdin_tx, fake_stdin_rx) = duplex(8192);
            let (fake_stdout_tx, _fake_stdout_rx) = duplex(8192);
            let (sock_bridge, mut sock_server) = duplex(8192);

            let relay = tokio::spawn(async move {
                relay_stdio_io(fake_stdin_rx, fake_stdout_tx, sock_bridge, ()).await
            });

            let mut deep = Vec::with_capacity((MAX_JSON_DEPTH + 1) * 2);
            deep.resize(MAX_JSON_DEPTH + 1, b'[');
            deep.resize((MAX_JSON_DEPTH + 1) * 2, b']');
            fake_stdin_tx
                .write_all(&u32::try_from(deep.len())?.to_be_bytes())
                .await?;
            fake_stdin_tx.write_all(&deep).await?;
            fake_stdin_tx.flush().await?;

            let res = relay.await?;
            assert!(
                matches!(res, Err(DaemonError::Ctl(CtlError::JsonDepthExceeded { .. }))),
                "expected JsonDepthExceeded, got {res:?}"
            );

            let mut forwarded = Vec::new();
            let n = sock_server.read_to_end(&mut forwarded).await?;
            assert_eq!(n, 0, "deep JSON frame must not be forwarded to owod");
        }

        // Case 2: Invalid UTF-8 payload must fail closed without forwarding bytes.
        {
            let (mut fake_stdin_tx, fake_stdin_rx) = duplex(8192);
            let (fake_stdout_tx, _fake_stdout_rx) = duplex(8192);
            let (sock_bridge, mut sock_server) = duplex(8192);

            let relay = tokio::spawn(async move {
                relay_stdio_io(fake_stdin_rx, fake_stdout_tx, sock_bridge, ()).await
            });

            let bad_utf8: &[u8] = &[0x7B, 0xFF, 0xFE, 0x7D];
            fake_stdin_tx
                .write_all(&u32::try_from(bad_utf8.len())?.to_be_bytes())
                .await?;
            fake_stdin_tx.write_all(bad_utf8).await?;
            fake_stdin_tx.flush().await?;

            let res = relay.await?;
            assert!(
                matches!(res, Err(DaemonError::Ctl(CtlError::InvalidUtf8(_)))),
                "expected InvalidUtf8, got {res:?}"
            );

            let mut forwarded = Vec::new();
            let n = sock_server.read_to_end(&mut forwarded).await?;
            assert_eq!(n, 0, "invalid UTF-8 frame must not be forwarded to owod");
        }
        Ok(())
    }
}
