//! Synchronous bidirectional `owo-ctl` SemVer 2.0.0 client primitives with v2 `features[]`
//! negotiation, cold `launchd` post-handshake `LOCAL_PEERTOKEN` + code-signing re-verification,
//! `hub_epoch`/`seq` replay tracking, `rpc.cancel`, and multiplexed/raw frame I/O.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::MAX_FRAME_BYTES;
use crate::codec::{
    RawEnvelope, RawWireFrame, WireFrame, read_frame, read_raw_wire_frame, read_wire_frame,
    write_frame, write_raw_frame,
};
use crate::error::CtlError;
use crate::model::{Envelope, HelloParams, HelloResult, RpcCancelParams, RpcCancelResult};
use crate::peer::{
    PeerAuthPolicy, VerifiedPeer, is_launchd_socket_activation_peer,
    verify_client_peer_with_policy,
};
use crate::stream::write_inband_frame;
use crate::transport::{connect_verified, connect_verified_with_policy};
use crate::version::UnsupportedVersionData;

/// Function signature used to re-verify kernel peer credentials after cold `launchd` activation.
pub type PeerReverifyFn<S> = fn(&S, &PeerAuthPolicy) -> Result<VerifiedPeer, CtlError>;

fn reverify_unix_stream_peer(
    stream: &UnixStream,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, CtlError> {
    verify_client_peer_with_policy(stream.as_raw_fd(), policy)
}

/// Bidirectional `owo-ctl` client using odd request IDs (`1, 3, 5, ...`).
pub struct CtlClient<S> {
    stream: S,
    peer: VerifiedPeer,
    auth_policy: PeerAuthPolicy,
    reverify_fn: Option<PeerReverifyFn<S>>,
    next_id: u64,
    max_frame_bytes: usize,
    handshaken: bool,
    negotiated_features: Vec<String>,
    hub_epoch: Option<u64>,
    client_id: Option<String>,
    last_seen_seq: Option<u64>,
}

impl CtlClient<UnixStream> {
    /// Connects to a verified `0600` `AF_UNIX` socket with default fail-closed peer auth.
    pub fn connect(path: &Path, timeout: Duration) -> Result<Self, CtlError> {
        let (stream, peer) = connect_verified(path, timeout)?;
        Ok(Self::from_stream(stream, peer)
            .with_peer_reverify(PeerAuthPolicy::default(), reverify_unix_stream_peer))
    }

    /// Connects to a verified `0600` `AF_UNIX` socket with an explicit [`PeerAuthPolicy`],
    /// automatically wiring post-handshake `LOCAL_PEERTOKEN` + `verify_code_signing`
    /// re-verification when connecting through cold `launchd` activation (`pid == 1`).
    pub fn connect_with_policy(
        path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
    ) -> Result<Self, CtlError> {
        let (stream, peer) = connect_verified_with_policy(path, timeout, policy)?;
        Ok(Self::from_stream(stream, peer)
            .with_peer_reverify(policy.clone(), reverify_unix_stream_peer))
    }
}

impl<S: Read + Write> CtlClient<S> {
    /// Wraps an already-verified transport stream.
    #[must_use]
    pub fn from_stream(stream: S, peer: VerifiedPeer) -> Self {
        Self {
            stream,
            peer,
            auth_policy: PeerAuthPolicy::default(),
            reverify_fn: None,
            next_id: 1,
            max_frame_bytes: MAX_FRAME_BYTES,
            handshaken: false,
            negotiated_features: Vec::new(),
            hub_epoch: None,
            client_id: None,
            last_seen_seq: None,
        }
    }

    /// Attaches a [`PeerAuthPolicy`] and post-handshake peer re-verification hook for cold
    /// `launchd` socket-activation handoffs.
    #[must_use]
    pub fn with_peer_reverify(
        mut self,
        policy: PeerAuthPolicy,
        reverify: PeerReverifyFn<S>,
    ) -> Self {
        self.auth_policy = policy;
        self.reverify_fn = Some(reverify);
        self
    }

    /// Returns the kernel-verified peer credentials of the remote daemon.
    #[must_use]
    pub fn peer(&self) -> &VerifiedPeer {
        &self.peer
    }

    /// Returns the negotiated maximum frame size in bytes.
    #[must_use]
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    /// Returns whether the mandatory `hello` handshake has completed.
    #[must_use]
    pub const fn is_handshaken(&self) -> bool {
        self.handshaken
    }

    /// Returns the negotiated `features[]` intersection returned by `hello`.
    #[must_use]
    pub fn negotiated_features(&self) -> &[String] {
        &self.negotiated_features
    }

    /// Returns `true` if `feature` was negotiated during `hello`.
    #[must_use]
    pub fn has_feature(&self, feature: &str) -> bool {
        self.negotiated_features.iter().any(|f| f == feature)
    }

    /// Returns the hub's boot `hub_epoch` negotiated during `hello`, if present.
    #[must_use]
    pub const fn hub_epoch(&self) -> Option<u64> {
        self.hub_epoch
    }

    /// Returns the ephemeral `client_id` assigned by the hub during `hello`.
    #[must_use]
    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    /// Returns `true` iff `origin_client_id` matches this session's ephemeral `client_id`
    /// (Red-Team Invariant #3 self-echo suppression on `config.changed` / `state.delta`).
    #[must_use]
    pub fn is_self_echo(&self, origin_client_id: Option<&str>) -> bool {
        matches!(
            (self.client_id.as_deref(), origin_client_id),
            (Some(mine), Some(origin)) if mine == origin
        )
    }

    /// Returns the highest monotonic `seq` accepted on the active `hub_epoch`.
    #[must_use]
    pub const fn last_seen_seq(&self) -> Option<u64> {
        self.last_seen_seq
    }

    /// Validates an incoming `(hub_epoch, seq)` notification stamp against this client's session
    /// epoch and monotonic cursor.
    ///
    /// Returns `true` and advances `last_seen_seq` when `hub_epoch >= 1` matches the session
    /// epoch (latching the first valid epoch if `hello` omitted `hub_epoch`) and `seq` is strictly
    /// newer; returns `false` on zero epoch/seq, stale/duplicate `seq`, or `hub_epoch` mismatch.
    pub fn observe_notify_seq(&mut self, hub_epoch: u64, seq: u64) -> bool {
        if hub_epoch == 0 || seq == 0 {
            return false;
        }
        if let Some(expected_epoch) = self.hub_epoch {
            if expected_epoch != hub_epoch {
                return false;
            }
        } else {
            self.hub_epoch = Some(hub_epoch);
        }
        if let Some(last) = self.last_seen_seq
            && seq <= last
        {
            return false;
        }
        self.last_seen_seq = Some(seq);
        true
    }

    /// Consumes the client and returns the underlying stream (e.g. for `SplitStream::split`).
    #[must_use]
    pub fn into_inner(self) -> S {
        self.stream
    }

    /// Allocates the next odd client request ID (`1, 3, 5, ...`).
    pub fn next_request_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(2);
        id
    }

    /// Executes the mandatory frame #1 `hello` handshake, validates negotiated `features[]`,
    /// re-verifies `LOCAL_PEERTOKEN` + `verify_code_signing` after cold `launchd` activation,
    /// and applies negotiated limits.
    pub fn handshake(&mut self, hello: &HelloParams) -> Result<HelloResult, CtlError> {
        hello.validate()?;
        let params_val = serde_json::to_value(hello)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize hello: {err}")))?;
        let Value::Object(params) = params_val else {
            return Err(CtlError::InvalidFrame(
                "hello params did not serialize to object".into(),
            ));
        };
        let result_map = self.call_raw("hello", params)?;
        let res: HelloResult = serde_json::from_value(Value::Object(result_map))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid hello result: {err}")))?;
        res.validate()?;
        if res.negotiated_protocol_version.major != hello.protocol_version.major
            || res.negotiated_protocol_version < hello.min_protocol_version
            || res.negotiated_protocol_version > hello.protocol_version
        {
            return Err(CtlError::UnsupportedVersion(UnsupportedVersionData::new(
                res.server_protocol_version.to_string(),
                res.server_min_protocol_version.to_string(),
                hello.protocol_version.to_string(),
            )));
        }

        if res.max_frame_bytes > hello.max_frame_bytes {
            return Err(CtlError::InvalidFrame(format!(
                "server raised max_frame_bytes ({}) above client cap ({})",
                res.max_frame_bytes, hello.max_frame_bytes
            )));
        }

        // Verify negotiated features[] is a valid subset of requested features and satisfies
        // all client required_features[].
        for feat in &res.features {
            let requested = hello.features.iter().any(|f| f == feat)
                || hello.required_features.iter().any(|f| f == feat);
            if !requested {
                return Err(CtlError::InvalidFrame(format!(
                    "server negotiated unrequested feature '{feat}'"
                )));
            }
        }
        for req in &hello.required_features {
            if !res.features.iter().any(|f| f == req) {
                return Err(CtlError::InvalidParams(format!(
                    "server omitted required feature '{req}'"
                )));
            }
        }

        // Wave 1 #27 handoff: after cold launchd activation (uid == 0, pid == 1), re-verify
        // LOCAL_PEERTOKEN + verify_code_signing now that the user-UID daemon has accepted hello.
        if is_launchd_socket_activation_peer(self.peer.euid, self.peer.pid) {
            let Some(reverify) = self.reverify_fn else {
                return Err(CtlError::PeerAuth(
                    "cold launchd peer requires post-handshake LOCAL_PEERTOKEN re-verification"
                        .into(),
                ));
            };
            let refreshed = reverify(&self.stream, &self.auth_policy)?;
            if is_launchd_socket_activation_peer(refreshed.euid, refreshed.pid) {
                return Err(CtlError::PeerAuth(
                    "cold launchd peer did not transition to user-UID daemon after hello handshake"
                        .into(),
                ));
            }
            if self.auth_policy.verify_code_signing && refreshed.code_signing.is_none() {
                return Err(CtlError::PeerAuth(
                    "post-handshake re-verification omitted required code-signing identity".into(),
                ));
            }
            self.peer = refreshed;
        }

        self.max_frame_bytes = (res.max_frame_bytes as usize).min(MAX_FRAME_BYTES);
        self.negotiated_features = res.features.clone();
        self.hub_epoch = res.hub_epoch;
        self.client_id = res.client_id.clone();
        self.last_seen_seq = None;
        self.handshaken = true;
        Ok(res)
    }

    /// Sends a raw `req` envelope and returns its allocated odd `id`.
    pub fn send_request(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<u64, CtlError> {
        let id = self.next_request_id();
        let env = Envelope::Req {
            id,
            method: method.to_owned(),
            params,
        };
        write_frame(&mut self.stream, &env, self.max_frame_bytes)?;
        Ok(id)
    }

    /// Sends a zero-parse [`RawEnvelope`] frame without deserializing its JSON payload.
    pub fn send_raw_envelope(&mut self, envelope: &RawEnvelope) -> Result<(), CtlError> {
        write_raw_frame(&mut self.stream, envelope, self.max_frame_bytes)
    }

    /// Sends a `bit 31` multiplexed `inband` binary frame on this connection.
    pub fn send_inband(&mut self, stream_id: u32, payload: &[u8]) -> Result<(), CtlError> {
        write_inband_frame(&mut self.stream, stream_id, payload, self.max_frame_bytes)
    }

    /// Sends a one-way `notify` envelope.
    pub fn send_notify(
        &mut self,
        method: &str,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        params: Map<String, Value>,
    ) -> Result<(), CtlError> {
        let env = Envelope::Notify {
            method: method.to_owned(),
            seq,
            ts_ms,
            params,
        };
        write_frame(&mut self.stream, &env, self.max_frame_bytes)
    }

    /// Sends an idempotent one-way `rpc.cancel` notification targeting an in-flight request ID.
    pub fn send_rpc_cancel(
        &mut self,
        target_id: u64,
        reason: Option<&str>,
    ) -> Result<(), CtlError> {
        let cancel = RpcCancelParams {
            target_id,
            reason: reason.map(str::to_owned),
            extra: Map::new(),
        };
        cancel.validate()?;
        let val = serde_json::to_value(&cancel)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize rpc.cancel: {err}")))?;
        let Value::Object(params) = val else {
            return Err(CtlError::InvalidFrame(
                "rpc.cancel params did not serialize to object".into(),
            ));
        };
        self.send_notify("rpc.cancel", None, None, params)
    }

    /// Sends a synchronous `rpc.cancel` request and validates [`RpcCancelResult`].
    ///
    /// For cancelling an active in-flight request on a single-stream blocking client (where the
    /// server may emit the target's terminal `CANCELLED` response first), prefer the one-way
    /// [`Self::send_rpc_cancel`] notification (`v2-master.md` §0a.4).
    pub fn call_rpc_cancel(
        &mut self,
        params: &RpcCancelParams,
    ) -> Result<RpcCancelResult, CtlError> {
        params.validate()?;
        let val = serde_json::to_value(params)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize rpc.cancel: {err}")))?;
        let Value::Object(map) = val else {
            return Err(CtlError::InvalidFrame(
                "rpc.cancel params did not serialize to object".into(),
            ));
        };
        let res_map = self.call("rpc.cancel", map)?;
        let res: RpcCancelResult = serde_json::from_value(Value::Object(res_map))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid rpc.cancel result: {err}")))?;
        res.validate()?;
        Ok(res)
    }

    /// Sends a `ping` frame.
    pub fn send_ping(&mut self, ts_ms: u64) -> Result<(), CtlError> {
        write_frame(
            &mut self.stream,
            &Envelope::Ping { ts_ms },
            self.max_frame_bytes,
        )
    }

    /// Sends a `pong` frame echoing `ts_ms`.
    pub fn send_pong(&mut self, ts_ms: u64) -> Result<(), CtlError> {
        write_frame(
            &mut self.stream,
            &Envelope::Pong { ts_ms },
            self.max_frame_bytes,
        )
    }

    /// Reads and decodes the next JSON control [`Envelope`] from the stream.
    pub fn recv_envelope(&mut self) -> Result<Envelope, CtlError> {
        read_frame(&mut self.stream, self.max_frame_bytes)
    }

    /// Reads and decodes the next multiplexed [`WireFrame`] (`Control` or `bit 31` `Inband`),
    /// failing closed on reserved `bit 30`.
    pub fn recv_wire_frame(&mut self) -> Result<WireFrame, CtlError> {
        read_wire_frame(&mut self.stream, self.max_frame_bytes)
    }

    /// Reads and decodes the next multiplexed zero-parse [`RawWireFrame`] (`RawEnvelope` or
    /// `bit 31` `Inband`), failing closed on reserved `bit 30`.
    pub fn recv_raw_wire_frame(&mut self) -> Result<RawWireFrame, CtlError> {
        read_raw_wire_frame(&mut self.stream, self.max_frame_bytes)
    }

    /// Performs a synchronous request-response call after `hello` has completed.
    pub fn call(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        self.call_raw(method, params)
    }

    fn call_raw(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        const MAX_INTERLEAVED_ENVELOPES: usize = 1024;
        let id = self.send_request(method, params)?;
        for _ in 0..=MAX_INTERLEAVED_ENVELOPES {
            match self.recv_envelope()? {
                Envelope::ResOk { id: res_id, result } if res_id == id => return Ok(result),
                Envelope::ResErr { id: res_id, error } if res_id == id => {
                    return Err(CtlError::Remote(error));
                }
                Envelope::Ping { ts_ms } => self.send_pong(ts_ms)?,
                Envelope::Notify { .. } if self.handshaken => {}
                other => {
                    return Err(CtlError::InvalidFrame(format!(
                        "unexpected envelope while awaiting response for id {id}: {other:?}"
                    )));
                }
            }
        }
        Err(CtlError::InvalidFrame(format!(
            "exceeded {MAX_INTERLEAVED_ENVELOPES} interleaved notifications while awaiting response for id {id}"
        )))
    }
}
