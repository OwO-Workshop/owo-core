//! Synchronous bidirectional `owo-ctl` SemVer 2.0.0 client primitives with v2 `features[]`
//! negotiation, cold `launchd` post-handshake `LOCAL_PEERTOKEN` + code-signing re-verification,
//! `hub_epoch`/`seq` replay tracking, `rpc.cancel`, and multiplexed/raw frame I/O.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::{
    MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use crate::codec::{
    RawEnvelope, RawWireFrame, WireFrame, read_frame, read_raw_wire_frame, read_wire_frame,
    write_frame, write_raw_frame,
};
use crate::error::CtlError;
use crate::model::{
    ClientIdentity, Envelope, HelloParams, HelloResult, PeerRole, RegisterParams, RegisterResult,
    RpcCancelParams, RpcCancelResult,
};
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

/// Validates negotiated protocol version range, frame cap, and feature subset invariants on a
/// `hello` response against the client's [`HelloParams`].
pub(crate) fn validate_hello_negotiation(
    hello: &HelloParams,
    res: &HelloResult,
) -> Result<(), CtlError> {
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
    Ok(())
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
        let result_map = self.call_raw("hello", params, None)?;
        let res: HelloResult = serde_json::from_value(Value::Object(result_map))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid hello result: {err}")))?;
        validate_hello_negotiation(hello, &res)?;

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

    /// Performs a synchronous request-response call after `hello` has completed, discarding
    /// interleaved notifications. Use [`Self::call_buffering`] during startup/subscribe flows to
    /// preserve every inbound notification or forwarded request.
    pub fn call(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        self.call_raw(method, params, None)
    }

    /// Performs a synchronous request-response call after `hello` has completed while buffering
    /// every interleaved inbound [`Envelope::Notify`] and [`Envelope::Req`] frame into
    /// `buffered_frames` instead of dropping or rejecting it.
    pub fn call_buffering(
        &mut self,
        method: &str,
        params: Map<String, Value>,
        buffered_frames: &mut Vec<Envelope>,
    ) -> Result<Map<String, Value>, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        self.call_raw(method, params, Some(buffered_frames))
    }

    fn call_raw(
        &mut self,
        method: &str,
        params: Map<String, Value>,
        mut buffered_frames: Option<&mut Vec<Envelope>>,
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
                env @ Envelope::Notify { .. } if self.handshaken => {
                    if let Some(buf) = buffered_frames.as_deref_mut() {
                        buf.push(env);
                    }
                }
                env @ Envelope::Req { .. } if self.handshaken && buffered_frames.is_some() => {
                    if let Some(buf) = buffered_frames.as_deref_mut() {
                        buf.push(env);
                    }
                }
                other => {
                    return Err(CtlError::InvalidFrame(format!(
                        "unexpected envelope while awaiting response for id {id}: {other:?}"
                    )));
                }
            }
        }
        Err(CtlError::InvalidFrame(format!(
            "exceeded {MAX_INTERLEAVED_ENVELOPES} interleaved envelopes while awaiting response for id {id}"
        )))
    }
}

/// Classification produced by [`SyncCursor`] when evaluating a hub notification or reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStep {
    /// Monotonic sequence accepted on the active `hub_epoch`.
    Accepted,
    /// Duplicate, zero, or out-of-order sequence on the active epoch; safe to ignore.
    Stale,
    /// Hub epoch changed, a `*.lagged` notification arrived, or `resync_required: true` was set;
    /// caller MUST perform a full snapshot resync before relying on incremental deltas.
    ResyncRequired,
}

/// Tracks `(hub_epoch, last_seen_seq)` across notifications and reconnects, detecting `*.lagged`,
/// `resync_required`, and epoch rollovers so product daemons never replay stale cursors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncCursor {
    hub_epoch: Option<u64>,
    last_seen_seq: Option<u64>,
    resync_required: bool,
}

impl SyncCursor {
    /// Creates an empty cursor with no epoch or sequence yet observed.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hub_epoch: None,
            last_seen_seq: None,
            resync_required: false,
        }
    }

    /// Initializes a cursor from the `hub_epoch` advertised in `HelloResult` (ignoring `0`).
    #[must_use]
    pub fn from_hello(hub_epoch: Option<u64>) -> Self {
        Self {
            hub_epoch: hub_epoch.filter(|&e| e > 0),
            last_seen_seq: None,
            resync_required: false,
        }
    }

    /// Returns the active tracked `hub_epoch`, if known.
    #[must_use]
    pub const fn hub_epoch(&self) -> Option<u64> {
        self.hub_epoch
    }

    /// Returns the highest accepted monotonic `seq` for the active `hub_epoch`.
    #[must_use]
    pub const fn last_seen_seq(&self) -> Option<u64> {
        self.last_seen_seq
    }

    /// Returns `true` when the caller must execute a full state/config resync snapshot.
    #[must_use]
    pub const fn needs_resync(&self) -> bool {
        self.resync_required
    }

    /// Clears `resync_required` after the caller completes a full snapshot resync.
    pub fn clear_resync(&mut self) {
        self.resync_required = false;
    }

    /// Records the authoritative `(hub_epoch, seq)` returned by a full snapshot (`state.watch` /
    /// `events.subscribe` with `since_seq: None`), clearing `resync_required` when valid.
    pub fn observe_snapshot(&mut self, hub_epoch: Option<u64>, seq: Option<u64>) {
        if let Some(ep) = hub_epoch.filter(|&e| e > 0)
            && self.hub_epoch != Some(ep)
        {
            self.hub_epoch = Some(ep);
            self.last_seen_seq = None;
        }
        if let Some(s) = seq.filter(|&s| s > 0) {
            self.last_seen_seq = Some(self.last_seen_seq.map_or(s, |prev| prev.max(s)));
        }
        self.resync_required = false;
    }

    /// Marks the cursor as needing a full snapshot resync (e.g. when `state.watch` or
    /// `events.subscribe` reports `resync_required: true`).
    pub fn mark_resync_required(&mut self) {
        self.resync_required = true;
    }

    /// Reconciles the cursor against a new `hello.hub_epoch` after reconnecting.
    ///
    /// Preserves `last_seen_seq` only on a matching non-zero epoch (or when adopting an initial
    /// epoch with no prior sequence); resets `last_seen_seq` and flags [`SyncStep::ResyncRequired`]
    /// on any epoch change, missing epoch, or `(None -> Some)` transition with a prior sequence.
    pub fn on_reconnect(&mut self, new_hub_epoch: Option<u64>) -> SyncStep {
        let valid_new = new_hub_epoch.filter(|&e| e > 0);
        match (self.hub_epoch, valid_new) {
            (Some(prev), Some(next)) if prev == next => {}
            (None, Some(next)) if self.last_seen_seq.is_none() => {
                self.hub_epoch = Some(next);
            }
            (_, next) => {
                self.hub_epoch = next;
                self.last_seen_seq = None;
                self.resync_required = true;
                return SyncStep::ResyncRequired;
            }
        }
        if self.resync_required {
            SyncStep::ResyncRequired
        } else {
            SyncStep::Accepted
        }
    }

    /// Returns `last_seen_seq` suitable for `since_seq` replay ONLY when `!needs_resync()` and
    /// `current_epoch` matches this cursor's non-zero `hub_epoch`.
    #[must_use]
    pub fn since_seq_for_epoch(&self, current_epoch: Option<u64>) -> Option<u64> {
        if self.resync_required {
            return None;
        }
        match (self.hub_epoch, current_epoch.filter(|&e| e > 0)) {
            (Some(mine), Some(cur)) if mine == cur => self.last_seen_seq,
            _ => None,
        }
    }

    /// Evaluates an incoming notification (`method`, `seq`, `params`) against epoch/seq state and
    /// `*.lagged` / `resync_required` indicators. Never advances `last_seen_seq` when returning
    /// [`SyncStep::ResyncRequired`].
    pub fn observe_notify(
        &mut self,
        method: &str,
        seq: Option<u64>,
        params: &Map<String, Value>,
    ) -> SyncStep {
        // `log.record` carries `owo-log.db` SQLite rowids rather than `owod`'s shared bus `seq`;
        // never let it advance or stall `last_seen_seq`.
        if method == "log.record" {
            return SyncStep::Accepted;
        }
        let lagged = method.ends_with(".lagged")
            || params
                .get("resync_required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if lagged {
            self.resync_required = true;
            return SyncStep::ResyncRequired;
        }

        if let Some(ev_epoch) = params.get("hub_epoch").and_then(Value::as_u64) {
            if ev_epoch == 0 {
                return SyncStep::Stale;
            }
            match self.hub_epoch {
                Some(expected) if expected != ev_epoch => {
                    self.hub_epoch = Some(ev_epoch);
                    self.last_seen_seq = None;
                    self.resync_required = true;
                    return SyncStep::ResyncRequired;
                }
                None => {
                    self.hub_epoch = Some(ev_epoch);
                }
                Some(_) => {}
            }
        }

        if self.resync_required {
            return SyncStep::ResyncRequired;
        }

        if let Some(s) = seq {
            if s == 0 {
                return SyncStep::Stale;
            }
            if let Some(last) = self.last_seen_seq
                && s <= last
            {
                return SyncStep::Stale;
            }
            self.last_seen_seq = Some(s);
        }

        SyncStep::Accepted
    }

    /// Convenience wrapper over [`Self::observe_notify`] for a decoded [`Envelope`].
    pub fn observe_envelope(&mut self, env: &Envelope) -> SyncStep {
        match env {
            Envelope::Notify {
                method,
                seq,
                params,
                ..
            } => self.observe_notify(method, *seq, params),
            _ => SyncStep::Accepted,
        }
    }
}

/// Connected, handshaken product daemon session carrying its owned [`SyncCursor`], optional
/// [`RegisterResult`], and any inbound frames buffered during startup RPCs.
///
/// Daemons with pre-register subscriptions (`config.get`, `state.watch`, `events.subscribe`)
/// should use [`Self::connect`] -> [`Self::call_buffering`] -> [`Self::register`], then reclaim
/// the updated cursor via [`Self::into_cursor`] on disconnect. Daemons with no pre-register RPCs
/// may use [`Self::connect_and_register`].
pub struct DaemonSession<S = UnixStream> {
    pub client: CtlClient<S>,
    pub hello: HelloResult,
    pub register: Option<RegisterResult>,
    pub cursor: SyncCursor,
    pub buffered_frames: Vec<Envelope>,
}

impl DaemonSession<UnixStream> {
    /// Connects to `socket_path` with `policy`, executes `hello`, and reconciles `cursor` against
    /// the hub's advertised `hub_epoch`. Caller may run startup RPCs via [`Self::call_buffering`]
    /// before calling [`Self::register`].
    pub fn connect(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        let client = CtlClient::connect_with_policy(socket_path, timeout, policy)?;
        Self::handshake(client, hello, cursor)
    }

    /// Convenience helper for daemons with no pre-register RPCs: connects, performs `hello`, and
    /// immediately calls `service.register` while buffering any interleaved inbound frames.
    pub fn connect_and_register(
        socket_path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
        hello: &HelloParams,
        register: &RegisterParams,
    ) -> Result<Self, CtlError> {
        register.validate()?;
        let mut session =
            Self::connect(socket_path, timeout, policy, hello, SyncCursor::new())?;
        let _ = session.register(register)?;
        Ok(session)
    }
}

impl<S: Read + Write> DaemonSession<S> {
    /// Performs `hello` on an already-connected [`CtlClient`] and reconciles `cursor`.
    pub fn handshake(
        mut client: CtlClient<S>,
        hello: &HelloParams,
        mut cursor: SyncCursor,
    ) -> Result<Self, CtlError> {
        let hello_res = client.handshake(hello)?;
        let _ = cursor.on_reconnect(hello_res.hub_epoch);
        Ok(Self {
            client,
            hello: hello_res,
            register: None,
            cursor,
            buffered_frames: Vec::new(),
        })
    }

    /// Runs a synchronous startup RPC while buffering any interleaved inbound notifications or
    /// forwarded requests into [`Self::buffered_frames`].
    pub fn call_buffering(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        self.client
            .call_buffering(method, params, &mut self.buffered_frames)
    }

    /// Registers this daemon with `owod` (`service.register`), buffering any interleaved inbound
    /// frames into [`Self::buffered_frames`].
    pub fn register(&mut self, register: &RegisterParams) -> Result<&RegisterResult, CtlError> {
        register.validate()?;
        let reg_val = serde_json::to_value(register)
            .map_err(|err| CtlError::InvalidFrame(format!("serialize register: {err}")))?;
        let Value::Object(reg_map) = reg_val else {
            return Err(CtlError::InvalidFrame(
                "register params did not serialize to object".into(),
            ));
        };
        let reg_res_map = self.call_buffering("service.register", reg_map)?;
        let reg_res: RegisterResult = serde_json::from_value(Value::Object(reg_res_map))
            .map_err(|err| CtlError::InvalidFrame(format!("invalid register result: {err}")))?;
        Ok(self.register.insert(reg_res))
    }

    /// Consumes the session and returns its up-to-date [`SyncCursor`] for the next reconnect.
    #[must_use]
    pub fn into_cursor(self) -> SyncCursor {
        self.cursor
    }
}

impl HelloParams {
    /// Builds canonical `PeerRole::Product` `hello` handshake parameters for an OwO product
    /// daemon, populating protocol constants, `max_frame_bytes`, current `pid`, and a default
    /// `instance_id` (`"<service_id>-<pid>"`).
    #[must_use]
    pub fn product(
        service_id: impl Into<String>,
        version: impl Into<String>,
        capabilities: &[&str],
        features: &[&str],
    ) -> Self {
        let service_id = service_id.into();
        let pid = std::process::id().max(1);
        let instance_id = format!("{service_id}-{pid}");
        let mut feature_list: Vec<String> = features.iter().map(|&s| s.to_owned()).collect();
        if !feature_list
            .iter()
            .any(|f| f == crate::model::FEATURE_CALLER_IDENTITY)
        {
            feature_list.push(crate::model::FEATURE_CALLER_IDENTITY.to_owned());
        }
        Self {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                service_id: Some(service_id),
                version: version.into(),
                pid,
                instance_id,
            },
            capabilities: capabilities.iter().map(|&s| s.to_owned()).collect(),
            features: feature_list,
            required_features: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS};

    #[test]
    fn hello_params_product_populates_valid_defaults() -> Result<(), CtlError> {
        let hello = HelloParams::product(
            "stats",
            "2.0.0",
            &["commands", "state.publish"],
            &[FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS],
        );
        hello.validate()?;
        assert_eq!(hello.protocol, PROTOCOL_NAME);
        assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
        assert_eq!(hello.min_protocol_version, MIN_PROTOCOL_VERSION);
        assert_eq!(hello.spec_version.as_deref(), Some(PROTOCOL_VERSION_STR));
        assert_eq!(hello.max_frame_bytes, MAX_FRAME_BYTES as u32);
        assert_eq!(hello.role, PeerRole::Product);
        assert_eq!(hello.client.service_id.as_deref(), Some("stats"));
        assert_eq!(hello.client.version, "2.0.0");
        let expected_pid = std::process::id().max(1);
        assert_eq!(hello.client.pid, expected_pid);
        assert_eq!(hello.client.instance_id, format!("stats-{expected_pid}"));
        assert_eq!(hello.capabilities, vec!["commands", "state.publish"]);
        assert_eq!(
            hello.features,
            vec![
                FEATURE_RPC_CANCEL,
                FEATURE_SCM_RIGHTS,
                crate::model::FEATURE_CALLER_IDENTITY
            ]
        );
        assert!(hello.required_features.is_empty());

        // Empty slices require zero type annotations; invalid service_id still fails validate()
        let empty = HelloParams::product("pty", "2.0.0", &["state"], &[]);
        empty.validate()?;
        assert_eq!(empty.features, vec![crate::model::FEATURE_CALLER_IDENTITY]);
        assert!(HelloParams::product("", "2.0.0", &[], &[]).validate().is_err());
        Ok(())
    }
}
