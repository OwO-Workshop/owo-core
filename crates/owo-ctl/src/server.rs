//! Synchronous bidirectional `owo-ctl` SemVer 2.0.0 server session primitives, `hello`
//! negotiation (`features[]` intersection + local-only `"scm_rights"` gate), `hub_epoch`/`seq`
//! stamping, idempotent `rpc.cancel`, red-team invariant enforcement, and optional 1-release
//! `legacy_v1` dual-accept bridge.

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::codec::{
    RawEnvelope, RawWireFrame, WireFrame, decode_frame, encode_frame, read_frame,
    read_raw_wire_frame, read_wire_frame, validate_frame_len, write_frame, write_raw_frame,
};
use crate::error::{CtlError, ErrorCode, ErrorObject};
use crate::model::{
    ClientIdentity, Envelope, FEATURE_CALLER_IDENTITY, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, FEATURE_STREAM_CREDIT, HelloParams, HelloResult, HelloSnapshot, PeerRole,
    RESERVED_HOST_LOCAL, RpcCancelParams, RpcCancelResult, ServiceCallParams, StreamOpenParams,
    default_max_frame_bytes, enforce_call_deadline, is_valid_feature_name, validate_call_stack,
    validate_peering_notification, validate_product_write_scope,
    validate_service_namespace_registration,
};
use crate::peer::VerifiedPeer;
use crate::stream::{MAX_OPEN_STREAMS_PER_PEER, StreamTransport, write_inband_frame};
use crate::version::{
    LEGACY_V1_VERSION_STR, ProtocolCompat, ProtocolVersion, UnsupportedVersionData, negotiate,
};
use crate::{
    LIVENESS_TIMEOUT_MS, MAX_FRAME_BYTES, MAX_INFLIGHT_REQUESTS, MIN_PROTOCOL_VERSION,
    PING_INTERVAL_MS, PROTOCOL_NAME, PROTOCOL_VERSION,
};

const MAX_COMPLETED_CANCEL_HISTORY: usize = 256;
const DEFAULT_SERVICE_CALL_TIMEOUT_MS: u64 = 30_000;

/// Server-side `hello` handshake and session invariant configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub daemon_version: String,
    pub protocol_version: ProtocolVersion,
    pub min_protocol_version: ProtocolVersion,
    /// Optional 1-release migration bridge accepting legacy integer `protocol_version: 1` peers.
    /// Defaults to `false` (fail-closed).
    pub allow_legacy_v1: bool,
    pub max_frame_bytes: u32,
    pub ping_interval_ms: u64,
    pub idle_timeout_ms: u64,
    pub capabilities: Vec<String>,
    /// Negotiable v2 wire features advertised by the hub.
    pub features: Vec<String>,
    /// Strictly positive per-boot epoch stamped into `hello` and routed notifications.
    pub hub_epoch: u64,
    /// Whether this connection is a direct local `AF_UNIX` socket (strictly gates `"scm_rights"`).
    pub direct_local_socket: bool,
    /// Optional local `host_id` used for peering loop detection (`origin_host == local_host_id`).
    pub local_host_id: Option<String>,
    /// When `true` (release builds), enforces Developer ID Team-ID matching on `owo` / `owod` / `owo-*`.
    pub enforce_team_id_for_owo: bool,
    /// Expected Developer ID Team ID when `enforce_team_id_for_owo` is enabled.
    pub required_team_id: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            allow_legacy_v1: false,
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            ping_interval_ms: PING_INTERVAL_MS,
            idle_timeout_ms: LIVENESS_TIMEOUT_MS,
            capabilities: vec![
                "registry".into(),
                "state".into(),
                "config.get".into(),
                "config.set".into(),
                "config.fanout".into(),
                "theme.fanout".into(),
                "updates".into(),
                "events".into(),
                "jobs".into(),
                "ui".into(),
                "components".into(),
                "approvals".into(),
            ],
            features: vec![
                FEATURE_SCM_RIGHTS.into(),
                FEATURE_INBAND_STREAMS.into(),
                FEATURE_STREAM_CREDIT.into(),
                FEATURE_RPC_CANCEL.into(),
                FEATURE_CALLER_IDENTITY.into(),
            ],
            hub_epoch: 1,
            direct_local_socket: true,
            local_host_id: None,
            enforce_team_id_for_owo: false,
            required_team_id: None,
        }
    }
}

/// Wire shape sent by legacy integer v1 peers during the 1-release `allow_legacy_v1` bridge.
/// Frozen v1 format retains `deny_unknown_fields` to prevent field smuggling across the bridge.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV1HelloParams {
    protocol: String,
    #[allow(dead_code)]
    protocol_version: u32,
    min_version: u32,
    #[serde(default = "default_max_frame_bytes")]
    max_frame_bytes: u32,
    role: PeerRole,
    client: ClientIdentity,
    #[serde(default)]
    capabilities: Vec<String>,
}

/// Pure `hello` `features[]` intersection with strict local-socket gating for `"scm_rights"`.
///
/// - When `direct_local_socket` is `false`, `"scm_rights"` is excluded from the effective server
///   feature set even if listed in `server_features`.
/// - Every feature in `client_required_features` MUST survive negotiation; requiring `"scm_rights"`
///   over a non-local socket fails closed with [`ErrorCode::UnsupportedTransport`], and any other
///   unsupported required feature fails closed with [`ErrorCode::UnsupportedFeature`].
pub fn negotiate_features(
    client_features: &[String],
    client_required_features: &[String],
    server_features: &[String],
    direct_local_socket: bool,
) -> Result<Vec<String>, CtlError> {
    let mut client_set: HashSet<&str> =
        HashSet::with_capacity(client_features.len() + client_required_features.len());
    for feat in client_features
        .iter()
        .chain(client_required_features.iter())
    {
        if !is_valid_feature_name(feat) {
            return Err(CtlError::InvalidParams(format!(
                "invalid client feature name '{feat}'"
            )));
        }
        client_set.insert(feat.as_str());
    }

    let mut negotiated = Vec::new();
    let mut seen = HashSet::new();
    for feat in server_features {
        if !is_valid_feature_name(feat) {
            return Err(CtlError::InvalidParams(format!(
                "invalid server feature name '{feat}'"
            )));
        }
        if !direct_local_socket && feat == FEATURE_SCM_RIGHTS {
            continue;
        }
        if client_set.contains(feat.as_str()) && seen.insert(feat.as_str()) {
            negotiated.push(feat.clone());
        }
    }

    for req in client_required_features {
        if !direct_local_socket && req == FEATURE_SCM_RIGHTS {
            return Err(CtlError::stream(
                ErrorCode::UnsupportedTransport,
                "required feature 'scm_rights' is restricted to direct local sockets",
            ));
        }
        if !seen.contains(req.as_str()) {
            return Err(CtlError::stream(
                ErrorCode::UnsupportedFeature,
                format!("unsupported required feature '{req}'"),
            ));
        }
    }

    Ok(negotiated)
}

fn ephemeral_client_id_for_session(session_id: &str) -> String {
    if let Some(hex) = session_id.strip_prefix("ses_") {
        format!("cli_{hex}")
    } else {
        format!("cli_{session_id}")
    }
}

/// Pure SemVer 2.0.0 `hello` version, frame-size, and `features[]` negotiation (`SPEC.md` §6.1).
///
/// Fails closed with [`CtlError::UnsupportedVersion`] carrying structured
/// [`UnsupportedVersionData`] on `MAJOR` mismatch or when
/// `min(client, server) < max(client_min, server_min)`, and gates `"scm_rights"` strictly to
/// `config.direct_local_socket == true`.
pub fn negotiate_hello(
    config: &ServerConfig,
    hello: &HelloParams,
    session_id: String,
    snapshot: HelloSnapshot,
) -> Result<HelloResult, CtlError> {
    if config.hub_epoch == 0 {
        return Err(CtlError::InvalidParams(
            "server hub_epoch must be >= 1".into(),
        ));
    }
    hello.validate()?;
    let (negotiated, compat) = negotiate(
        hello.protocol_version,
        hello.min_protocol_version,
        config.protocol_version,
        config.min_protocol_version,
    )
    .map_err(CtlError::UnsupportedVersion)?;

    let features = negotiate_features(
        &hello.features,
        &hello.required_features,
        &config.features,
        config.direct_local_socket,
    )?;

    let negotiated_max = hello
        .max_frame_bytes
        .min(config.max_frame_bytes)
        .min(MAX_FRAME_BYTES as u32);
    let client_id = ephemeral_client_id_for_session(&session_id);
    let res = HelloResult {
        protocol: PROTOCOL_NAME.to_owned(),
        negotiated_protocol_version: negotiated,
        server_protocol_version: config.protocol_version,
        server_min_protocol_version: config.min_protocol_version,
        protocol_compat: Some(compat),
        daemon_version: config.daemon_version.clone(),
        session_id,
        max_frame_bytes: negotiated_max,
        ping_interval_ms: config.ping_interval_ms,
        idle_timeout_ms: config.idle_timeout_ms,
        capabilities: config.capabilities.clone(),
        snapshot,
        features,
        client_id: Some(client_id),
        hub_epoch: Some(config.hub_epoch),
    };
    res.validate()?;
    Ok(res)
}

/// Successful sans-IO frame-#1 `hello` negotiation, including encoded `ResOk` reply bytes.
#[derive(Debug)]
pub struct HelloHandshakeAccepted {
    /// Parsed (or legacy-synthesized) client `hello` parameters.
    pub hello: HelloParams,
    /// Length-prefixed `ResOk` bytes the transport must write before the session is active.
    pub reply_bytes: Vec<u8>,
    /// Fresh in-flight tracker for the negotiated session.
    pub inflight: InflightTracker,
    /// Negotiated maximum JSON frame size in bytes.
    pub max_frame_bytes: usize,
    /// Ephemeral `client_id` assigned during `hello`.
    pub client_id: String,
    /// Negotiated `features[]` intersection.
    pub negotiated_features: Vec<String>,
    /// Peer-advertised protocol version string (`"1.0.0-legacy"` when bridged).
    pub peer_protocol_version: String,
    /// Negotiated protocol version string (`"1.0.0-legacy"` when bridged).
    pub negotiated_protocol_version: String,
    /// Compatibility verdict computed during `hello`.
    pub protocol_compat: ProtocolCompat,
    /// Peer role declared during `hello`.
    pub peer_role: PeerRole,
    /// Optional `service_id` claimed during `hello` (write ownership waits for `service.register`).
    pub peer_service_id: Option<String>,
    /// Hub epoch stamped into the handshake (`>= 1`).
    pub hub_epoch: u64,
}

/// Fail-closed sans-IO frame-#1 `hello` rejection.
#[derive(Debug)]
pub struct HelloHandshakeRejected {
    /// Typed handshake error.
    pub error: CtlError,
    /// Encoded `ResErr` bytes when a reply must be flushed before close; empty when the first
    /// frame was not a `Req` and the connection should drop immediately.
    pub reply_bytes: Vec<u8>,
    /// When `true`, the transport writes `reply_bytes` and then closes.
    pub close_after_flush: bool,
}

/// Outcome of [`accept_hello_frame`].
#[derive(Debug)]
pub enum HelloHandshakeOutcome {
    /// Handshake succeeded; apply session metadata and write `reply_bytes`.
    Accepted(Box<HelloHandshakeAccepted>),
    /// Handshake failed closed.
    Rejected(HelloHandshakeRejected),
}

fn encode_hello_ok(
    id: u64,
    result: Map<String, Value>,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, CtlError> {
    encode_frame(&Envelope::ResOk { id, result }, max_frame_bytes)
}

fn encode_hello_err(id: u64, error: ErrorObject, max_frame_bytes: usize) -> Vec<u8> {
    encode_frame(&Envelope::ResErr { id, error }, max_frame_bytes).unwrap_or_default()
}

fn reject_hello(
    error: CtlError,
    req_id: Option<u64>,
    max_frame_bytes: usize,
) -> HelloHandshakeOutcome {
    let reply_bytes = match req_id {
        Some(id) => encode_hello_err(id, error.to_error_object(), max_frame_bytes),
        None => Vec::new(),
    };
    HelloHandshakeOutcome::Rejected(HelloHandshakeRejected {
        close_after_flush: !reply_bytes.is_empty(),
        reply_bytes,
        error,
    })
}

/// Sans-IO frame-#1 `hello` handshake.
///
/// `first_frame` is a complete `u32 BE` length-prefixed JSON control frame. The function performs
/// SemVer 2.0.0 negotiation, the optional legacy-v1 bridge, odd `req.id` enforcement, and `owo-*`
/// Team-ID namespace checks, then returns encoded `ResOk`/`ResErr` bytes without touching `Read`
/// or `Write`.
pub fn accept_hello_frame(
    first_frame: &[u8],
    peer: &VerifiedPeer,
    config: &ServerConfig,
    session_id: String,
    snapshot: HelloSnapshot,
) -> HelloHandshakeOutcome {
    let max_frame_bytes = MAX_FRAME_BYTES;
    let envelope = match decode_frame(first_frame, max_frame_bytes) {
        Ok(env) => env,
        Err(err) => return reject_hello(err, None, max_frame_bytes),
    };

    let (req_id, params) = match envelope {
        Envelope::Req { id, method, params } if method == "hello" => {
            if id.is_multiple_of(2) {
                let err = CtlError::InvalidFrame(format!(
                    "client hello req.id {id} must be odd (1, 3, 5, ...)"
                ));
                return reject_hello(err, Some(id), max_frame_bytes);
            }
            (id, params)
        }
        Envelope::Req { id, .. } => {
            return reject_hello(CtlError::HandshakeRequired, Some(id), max_frame_bytes);
        }
        _ => {
            return reject_hello(CtlError::HandshakeRequired, None, max_frame_bytes);
        }
    };

    if let Some(Value::Number(num)) = params.get("protocol_version") {
        return accept_legacy_v1_hello_frame(
            req_id,
            num.as_u64(),
            params,
            peer,
            config,
            session_id,
            snapshot,
        );
    }

    if params.contains_key("min_version") {
        let err = CtlError::InvalidParams(
            "legacy 'min_version' is forbidden in SemVer 2.0.0 hello; use 'min_protocol_version'"
                .into(),
        );
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    let hello: HelloParams = match serde_json::from_value(Value::Object(params)) {
        Ok(parsed) => parsed,
        Err(parse_err) => {
            let err = CtlError::InvalidParams(format!("invalid hello params: {parse_err}"));
            return reject_hello(err, Some(req_id), max_frame_bytes);
        }
    };

    if let Some(ref sid) = hello.client.service_id
        && let Err(err) = validate_service_namespace_registration(
            sid,
            peer.code_signing.as_ref(),
            config.required_team_id.as_deref(),
            config.enforce_team_id_for_owo,
        )
    {
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    let result = match negotiate_hello(config, &hello, session_id, snapshot) {
        Ok(res) => res,
        Err(err) => return reject_hello(err, Some(req_id), max_frame_bytes),
    };

    let res_val = match serde_json::to_value(&result) {
        Ok(v) => v,
        Err(err) => {
            return reject_hello(
                CtlError::InvalidFrame(format!("serialize hello result: {err}")),
                Some(req_id),
                max_frame_bytes,
            );
        }
    };
    let Value::Object(res_map) = res_val else {
        return reject_hello(
            CtlError::InvalidFrame("hello result did not serialize to object".into()),
            Some(req_id),
            max_frame_bytes,
        );
    };

    let reply_bytes = match encode_hello_ok(req_id, res_map, max_frame_bytes) {
        Ok(bytes) => bytes,
        Err(err) => return reject_hello(err, Some(req_id), max_frame_bytes),
    };
    let negotiated_max = (result.max_frame_bytes as usize).min(MAX_FRAME_BYTES);
    let client_id = result
        .client_id
        .clone()
        .unwrap_or_else(|| ephemeral_client_id_for_session(&result.session_id));
    HelloHandshakeOutcome::Accepted(Box::new(HelloHandshakeAccepted {
        hello: hello.clone(),
        reply_bytes,
        inflight: InflightTracker::new(),
        max_frame_bytes: negotiated_max,
        client_id,
        negotiated_features: result.features,
        peer_protocol_version: hello.protocol_version.to_string(),
        negotiated_protocol_version: result.negotiated_protocol_version.to_string(),
        protocol_compat: result.protocol_compat.unwrap_or(ProtocolCompat::Current),
        peer_role: hello.role,
        peer_service_id: hello.client.service_id.clone(),
        hub_epoch: config.hub_epoch,
    }))
}

fn accept_legacy_v1_hello_frame(
    req_id: u64,
    proto_int: Option<u64>,
    params: Map<String, Value>,
    peer: &VerifiedPeer,
    config: &ServerConfig,
    session_id: String,
    snapshot: HelloSnapshot,
) -> HelloHandshakeOutcome {
    let max_frame_bytes = MAX_FRAME_BYTES;
    if proto_int != Some(1) || params.contains_key("min_protocol_version") {
        let err = CtlError::InvalidParams(
            "protocol_version must be a SemVer MAJOR.MINOR.PATCH string".into(),
        );
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    let legacy: LegacyV1HelloParams = match serde_json::from_value(Value::Object(params)) {
        Ok(parsed) => parsed,
        Err(parse_err) => {
            let err =
                CtlError::InvalidParams(format!("invalid legacy v1 hello params: {parse_err}"));
            return reject_hello(err, Some(req_id), max_frame_bytes);
        }
    };

    if legacy.min_version != 1 {
        let err = CtlError::InvalidParams("invalid legacy v1 min_version".into());
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    let synthesized = HelloParams {
        protocol: legacy.protocol,
        protocol_version: ProtocolVersion::new(1, 0, 0),
        min_protocol_version: ProtocolVersion::new(1, 0, 0),
        spec_version: None,
        max_frame_bytes: legacy.max_frame_bytes,
        role: legacy.role,
        client: legacy.client,
        capabilities: legacy.capabilities,
        features: Vec::new(),
        required_features: Vec::new(),
    };
    if let Err(err) = synthesized.validate() {
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    if !config.allow_legacy_v1 {
        let err = CtlError::UnsupportedVersion(UnsupportedVersionData::new(
            config.protocol_version.to_string(),
            config.min_protocol_version.to_string(),
            LEGACY_V1_VERSION_STR,
        ));
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    if config.hub_epoch == 0 {
        let err = CtlError::InvalidParams("server hub_epoch must be >= 1".into());
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    if let Some(ref sid) = synthesized.client.service_id
        && let Err(err) = validate_service_namespace_registration(
            sid,
            peer.code_signing.as_ref(),
            config.required_team_id.as_deref(),
            config.enforce_team_id_for_owo,
        )
    {
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    let negotiated_max = synthesized
        .max_frame_bytes
        .min(config.max_frame_bytes)
        .min(MAX_FRAME_BYTES as u32);
    let client_id = ephemeral_client_id_for_session(&session_id);
    let check_res = HelloResult {
        protocol: PROTOCOL_NAME.to_owned(),
        negotiated_protocol_version: config.protocol_version,
        server_protocol_version: config.protocol_version,
        server_min_protocol_version: config.min_protocol_version,
        protocol_compat: Some(ProtocolCompat::LegacyV1),
        daemon_version: config.daemon_version.clone(),
        session_id: session_id.clone(),
        max_frame_bytes: negotiated_max,
        ping_interval_ms: config.ping_interval_ms,
        idle_timeout_ms: config.idle_timeout_ms,
        capabilities: config.capabilities.clone(),
        snapshot: snapshot.clone(),
        features: Vec::new(),
        client_id: Some(client_id.clone()),
        hub_epoch: Some(config.hub_epoch),
    };
    if let Err(err) = check_res.validate() {
        return reject_hello(err, Some(req_id), max_frame_bytes);
    }

    let res_val = serde_json::json!({
        "protocol": PROTOCOL_NAME,
        "negotiated_version": 1u32,
        "daemon_version": config.daemon_version,
        "session_id": session_id,
        "max_frame_bytes": negotiated_max,
        "ping_interval_ms": config.ping_interval_ms,
        "idle_timeout_ms": config.idle_timeout_ms,
        "capabilities": config.capabilities,
        "snapshot": snapshot,
    });
    let Value::Object(res_map) = res_val else {
        return reject_hello(
            CtlError::InvalidFrame("legacy hello result did not serialize to object".into()),
            Some(req_id),
            max_frame_bytes,
        );
    };

    let reply_bytes = match encode_hello_ok(req_id, res_map, max_frame_bytes) {
        Ok(bytes) => bytes,
        Err(err) => return reject_hello(err, Some(req_id), max_frame_bytes),
    };
    HelloHandshakeOutcome::Accepted(Box::new(HelloHandshakeAccepted {
        hello: synthesized.clone(),
        reply_bytes,
        inflight: InflightTracker::new(),
        max_frame_bytes: (negotiated_max as usize).min(MAX_FRAME_BYTES),
        client_id,
        negotiated_features: Vec::new(),
        peer_protocol_version: LEGACY_V1_VERSION_STR.to_owned(),
        negotiated_protocol_version: LEGACY_V1_VERSION_STR.to_owned(),
        protocol_compat: ProtocolCompat::LegacyV1,
        peer_role: synthesized.role,
        peer_service_id: synthesized.client.service_id.clone(),
        hub_epoch: config.hub_epoch,
    }))
}

fn read_framed_json_bytes<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, CtlError> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .map_err(|err| CtlError::io("read hello frame header", err))?;
    let word = u32::from_be_bytes(header);
    let payload_len = validate_frame_len(word, max_frame_bytes)?;
    let mut frame = vec![0u8; 4usize.saturating_add(payload_len)];
    frame[..4].copy_from_slice(&header);
    reader
        .read_exact(&mut frame[4..])
        .map_err(|err| CtlError::io("read hello frame payload", err))?;
    Ok(frame)
}

/// Per-session tracker enforcing odd client request parity, duplicate-ID rejection,
/// `MAX_INFLIGHT_REQUESTS` limits, single terminal response emission, and idempotent `rpc.cancel`.
#[derive(Debug, Clone, Default)]
pub struct InflightTracker {
    active: HashSet<u64>,
    completed: HashSet<u64>,
    completed_order: VecDeque<u64>,
}

impl InflightTracker {
    /// Creates an empty [`InflightTracker`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of currently active in-flight client requests.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Returns `true` when `id` is currently active in-flight.
    #[must_use]
    pub fn is_active(&self, id: u64) -> bool {
        self.active.contains(&id)
    }

    fn record_completed(&mut self, id: u64) {
        if self.completed.insert(id) {
            self.completed_order.push_back(id);
            while self.completed_order.len() > MAX_COMPLETED_CANCEL_HISTORY {
                if let Some(oldest) = self.completed_order.pop_front() {
                    self.completed.remove(&oldest);
                }
            }
        }
    }

    /// Registers an incoming client request ID, enforcing odd parity, duplicate-ID rejection
    /// (`INVALID_FRAME`), and `MAX_INFLIGHT_REQUESTS` (`TOO_MANY_INFLIGHT`).
    pub fn track_incoming(&mut self, id: u64) -> Result<(), CtlError> {
        if id == 0 {
            return Err(CtlError::InvalidParams("req.id must be >= 1".into()));
        }
        if id.is_multiple_of(2) {
            return Err(CtlError::InvalidFrame(format!(
                "client req.id {id} must be odd (1, 3, 5, ...)"
            )));
        }
        if self.active.contains(&id) {
            return Err(CtlError::InvalidFrame(format!(
                "duplicate in-flight req.id {id}"
            )));
        }
        if self.active.len() >= MAX_INFLIGHT_REQUESTS {
            return Err(CtlError::stream(
                ErrorCode::TooManyInflight,
                format!("in-flight request limit ({MAX_INFLIGHT_REQUESTS}) exceeded"),
            ));
        }
        self.active.insert(id);
        Ok(())
    }

    /// Marks `id` completed, returning `true` only if `id` was active (enforcing single terminal
    /// response emission).
    pub fn complete(&mut self, id: u64) -> bool {
        if self.active.remove(&id) {
            self.record_completed(id);
            true
        } else {
            false
        }
    }

    /// Idempotently cancels `target_id`. Returns `(result, should_emit_cancelled_response)`.
    pub fn cancel(
        &mut self,
        target_id: u64,
        reason: Option<&str>,
    ) -> Result<(RpcCancelResult, bool), CtlError> {
        let check = RpcCancelParams {
            target_id,
            reason: reason.map(str::to_owned),
            extra: Map::new(),
        };
        check.validate()?;
        if self.active.remove(&target_id) {
            self.record_completed(target_id);
            Ok((
                RpcCancelResult {
                    target_id,
                    cancelled: true,
                    already_completed: false,
                    extra: Map::new(),
                },
                true,
            ))
        } else if self.completed.contains(&target_id) {
            Ok((
                RpcCancelResult {
                    target_id,
                    cancelled: false,
                    already_completed: true,
                    extra: Map::new(),
                },
                false,
            ))
        } else {
            Ok((
                RpcCancelResult {
                    target_id,
                    cancelled: false,
                    already_completed: false,
                    extra: Map::new(),
                },
                false,
            ))
        }
    }
}

/// Bidirectional `owo-ctl` server-side session using even request IDs (`2, 4, 6, ...`).
pub struct CtlServerSession<S> {
    stream: S,
    peer: VerifiedPeer,
    next_id: u64,
    max_frame_bytes: usize,
    handshaken: bool,
    peer_protocol_version: Option<String>,
    negotiated_protocol_version: Option<String>,
    protocol_compat: ProtocolCompat,
    negotiated_features: Vec<String>,
    client_id: Option<String>,
    peer_role: Option<PeerRole>,
    peer_service_id: Option<String>,
    hub_epoch: u64,
    next_seq: u64,
    shared_seq: Option<Arc<AtomicU64>>,
    direct_local_socket: bool,
    local_host_id: Option<String>,
    enforce_team_id_for_owo: bool,
    required_team_id: Option<String>,
    open_streams: usize,
    inflight: InflightTracker,
}

impl<S: Read + Write> CtlServerSession<S> {
    /// Wraps an accepted and kernel-verified transport stream.
    #[must_use]
    pub fn new(stream: S, peer: VerifiedPeer) -> Self {
        Self {
            stream,
            peer,
            next_id: 2,
            max_frame_bytes: MAX_FRAME_BYTES,
            handshaken: false,
            peer_protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: ProtocolCompat::Unknown,
            negotiated_features: Vec::new(),
            client_id: None,
            peer_role: None,
            peer_service_id: None,
            hub_epoch: 1,
            next_seq: 1,
            shared_seq: None,
            direct_local_socket: true,
            local_host_id: None,
            enforce_team_id_for_owo: false,
            required_team_id: None,
            open_streams: 0,
            inflight: InflightTracker::default(),
        }
    }

    /// Attaches a hub-wide atomic sequence counter (initialized `>= 1`) shared across sessions.
    #[must_use]
    pub fn with_shared_seq(mut self, seq: Arc<AtomicU64>) -> Self {
        self.shared_seq = Some(seq);
        self
    }

    /// Returns the kernel-verified peer credentials bound to this session.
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

    /// Returns the peer's advertised protocol version string (or `"1.0.0-legacy"` if bridged).
    #[must_use]
    pub fn peer_protocol_version(&self) -> Option<&str> {
        self.peer_protocol_version.as_deref()
    }

    /// Returns the negotiated protocol version string (or `"1.0.0-legacy"` if bridged).
    #[must_use]
    pub fn negotiated_protocol_version(&self) -> Option<&str> {
        self.negotiated_protocol_version.as_deref()
    }

    /// Returns the [`ProtocolCompat`] verdict computed during `hello`.
    #[must_use]
    pub const fn protocol_compat(&self) -> ProtocolCompat {
        self.protocol_compat
    }

    /// Returns the negotiated `features[]` intersection active on this session.
    #[must_use]
    pub fn negotiated_features(&self) -> &[String] {
        &self.negotiated_features
    }

    /// Returns `true` if `feature` was negotiated during `hello`.
    #[must_use]
    pub fn has_feature(&self, feature: &str) -> bool {
        self.negotiated_features.iter().any(|f| f == feature)
    }

    /// Returns the ephemeral `client_id` assigned during `hello` (distinct from `service_id`).
    #[must_use]
    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    /// Returns the peer role declared during `hello`.
    #[must_use]
    pub const fn peer_role(&self) -> Option<PeerRole> {
        self.peer_role
    }

    /// Returns the `service_id` declared during `hello`, if any.
    #[must_use]
    pub fn peer_service_id(&self) -> Option<&str> {
        self.peer_service_id.as_deref()
    }

    /// Returns the active `hub_epoch` (`>= 1`) stamped on outbound notifications.
    #[must_use]
    pub const fn hub_epoch(&self) -> u64 {
        self.hub_epoch
    }

    /// Returns the current number of open streams tracked for this peer.
    #[must_use]
    pub const fn open_streams(&self) -> usize {
        self.open_streams
    }

    /// Consumes the session and returns the underlying stream.
    #[must_use]
    pub fn into_inner(self) -> S {
        self.stream
    }

    /// Consumes the session and returns `(stream, inflight_tracker)` so a split live loop can
    /// preserve odd/duplicate/`MAX_INFLIGHT_REQUESTS` enforcement and idempotent `rpc.cancel`.
    #[must_use]
    pub fn into_parts(self) -> (S, InflightTracker) {
        (self.stream, self.inflight)
    }

    /// Allocates the next even daemon-initiated request ID (`2, 4, 6, ...`).
    pub fn next_request_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(2);
        id
    }

    /// Allocates the next strictly monotonic 1-based sequence number (`1, 2, 3, ...`).
    pub fn next_seq(&mut self) -> u64 {
        if let Some(ref shared) = self.shared_seq {
            let prev = shared.fetch_add(1, Ordering::AcqRel);
            if prev == 0 {
                shared.fetch_add(1, Ordering::AcqRel)
            } else {
                prev
            }
        } else {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            seq
        }
    }

    /// Enforces mandatory frame #1 `hello` handshake, replying with `ResOk` or fail-closed `ResErr`.
    ///
    /// Thin I/O wrapper over [`accept_hello_frame`]: reads one framed payload, runs the sans-IO
    /// handshake, writes the encoded reply, and applies negotiated session metadata.
    pub fn accept_hello(
        &mut self,
        config: &ServerConfig,
        session_id: String,
        snapshot: HelloSnapshot,
    ) -> Result<HelloParams, CtlError> {
        let first_frame = read_framed_json_bytes(&mut self.stream, self.max_frame_bytes)?;
        match accept_hello_frame(&first_frame, &self.peer, config, session_id, snapshot) {
            HelloHandshakeOutcome::Accepted(ok) => {
                self.stream
                    .write_all(&ok.reply_bytes)
                    .map_err(|err| CtlError::io("write hello ResOk", err))?;
                self.apply_hello_accepted(&ok, config);
                Ok(ok.hello)
            }
            HelloHandshakeOutcome::Rejected(err) => {
                if !err.reply_bytes.is_empty() {
                    let _ = self.stream.write_all(&err.reply_bytes);
                }
                Err(err.error)
            }
        }
    }

    fn apply_hello_accepted(&mut self, ok: &HelloHandshakeAccepted, config: &ServerConfig) {
        self.max_frame_bytes = ok.max_frame_bytes;
        self.peer_protocol_version = Some(ok.peer_protocol_version.clone());
        self.negotiated_protocol_version = Some(ok.negotiated_protocol_version.clone());
        self.protocol_compat = ok.protocol_compat;
        self.negotiated_features = ok.negotiated_features.clone();
        self.client_id = Some(ok.client_id.clone());
        self.peer_role = Some(ok.peer_role);
        self.peer_service_id = ok.peer_service_id.clone();
        self.hub_epoch = ok.hub_epoch;
        self.direct_local_socket = config.direct_local_socket;
        self.local_host_id = config.local_host_id.clone();
        self.enforce_team_id_for_owo = config.enforce_team_id_for_owo;
        self.required_team_id = config.required_team_id.clone();
        self.inflight = ok.inflight.clone();
        self.handshaken = true;
    }

    /// Registers an incoming client request ID, enforcing odd parity, duplicate-ID rejection
    /// (`INVALID_FRAME`), and `MAX_INFLIGHT_REQUESTS` (`TOO_MANY_INFLIGHT`).
    pub fn track_incoming_request(&mut self, id: u64) -> Result<(), CtlError> {
        self.inflight.track_incoming(id)
    }

    /// Idempotently handles an `rpc.cancel` targeting `target_id`.
    ///
    /// If `target_id` is currently active, removes it from the in-flight map and emits the single
    /// terminal `ResErr(ErrorCode::Cancelled)` response so late worker completions never double-send.
    /// Duplicate, late, and unknown cancellations succeed idempotently without emitting extra frames.
    pub fn cancel_and_respond(
        &mut self,
        target_id: u64,
        reason: Option<&str>,
    ) -> Result<RpcCancelResult, CtlError> {
        let (res, should_emit) = self.inflight.cancel(target_id, reason)?;
        if should_emit {
            let msg = match reason {
                Some(r) => format!("request {target_id} cancelled: {r}"),
                None => format!("request {target_id} cancelled"),
            };
            self.send_response_err(target_id, ErrorObject::new(ErrorCode::Cancelled, msg))?;
        }
        Ok(res)
    }

    /// Completes an active in-flight request with `ResOk`, returning `Ok(true)` if the terminal
    /// response was emitted or `Ok(false)` if the request was already terminated (e.g. cancelled).
    pub fn finish_request_ok(
        &mut self,
        id: u64,
        result: Map<String, Value>,
    ) -> Result<bool, CtlError> {
        if !self.inflight.complete(id) {
            return Ok(false);
        }
        self.send_response_ok(id, result)?;
        Ok(true)
    }

    /// Completes an active in-flight request with `ResErr`, returning `Ok(true)` if the terminal
    /// response was emitted or `Ok(false)` if the request was already terminated (e.g. cancelled).
    pub fn finish_request_err(&mut self, id: u64, error: ErrorObject) -> Result<bool, CtlError> {
        if !self.inflight.complete(id) {
            return Ok(false);
        }
        self.send_response_err(id, error)?;
        Ok(true)
    }

    /// Validates a v2 `service.call` against Red-Team Invariants #1, #4, and #6:
    /// `call_stack` cycle/depth guard (including direct self-call `A -> A` -> `CycleDetected`),
    /// `deadline_unix_ms` expiration (`Timeout`), nested timeout clamping, `idempotency_key`,
    /// and concrete `target_host`.
    ///
    /// Returns `(next_call_stack, effective_timeout_ms, clamped_deadline_unix_ms)`.
    pub fn validate_service_call(
        &self,
        call: &ServiceCallParams,
        now_unix_ms: u64,
    ) -> Result<(Vec<String>, u64, u64), CtlError> {
        call.validate()?;
        if let Some(ref caller_svc) = self.peer_service_id
            && caller_svc == &call.service_id
        {
            return Err(CtlError::CycleDetected(format!(
                "direct self-call cycle detected for service_id '{caller_svc}'"
            )));
        }
        let next_stack = validate_call_stack(&call.call_stack, &call.service_id)?;
        let requested_timeout = call.timeout_ms.unwrap_or(DEFAULT_SERVICE_CALL_TIMEOUT_MS);
        let (eff_timeout, clamped_deadline) =
            enforce_call_deadline(call.deadline_unix_ms, requested_timeout, now_unix_ms)?;
        Ok((next_stack, eff_timeout, clamped_deadline))
    }

    /// Validates an incoming notification against handshake state, peering loop guards
    /// (`origin_host`, `hop_count <= 1`), and Functional State Ownership on `state.publish`
    /// (only the owning `role="product"` service may publish to its namespace).
    pub fn validate_incoming_notify(
        &self,
        method: &str,
        params: &Map<String, Value>,
    ) -> Result<(), CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        validate_peering_map(params, self.local_host_id.as_deref())?;
        if method == "state.publish" {
            let Some(target_svc) = params.get("service_id").and_then(Value::as_str) else {
                return Err(CtlError::InvalidParams(
                    "state.publish requires string field 'service_id'".into(),
                ));
            };
            let role = self.peer_role.ok_or(CtlError::HandshakeRequired)?;
            if role != PeerRole::Product {
                return Err(CtlError::stream(
                    ErrorCode::Forbidden,
                    format!(
                        "role '{role:?}' is read-only and cannot publish state for '{target_svc}'"
                    ),
                ));
            }
            validate_product_write_scope(
                role,
                self.peer_service_id.as_deref(),
                Some(target_svc),
                None,
            )?;
        }
        Ok(())
    }

    /// Negotiates a `stream.open` transport under Red-Team Invariants #2, #6, and #7:
    /// requires a completed handshake, enforces `<= MAX_OPEN_STREAMS_PER_PEER` (`32`), strictly
    /// gates `fd`/`shm` on negotiated `"scm_rights"` over a direct local socket targeting the
    /// local host (plus Team-ID code signing for `shm` when enforced), and falls back to `inband`.
    pub fn negotiate_stream_open(
        &mut self,
        params: &StreamOpenParams,
    ) -> Result<StreamTransport, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        params.validate()?;
        if self.open_streams >= MAX_OPEN_STREAMS_PER_PEER {
            return Err(CtlError::stream(
                ErrorCode::ResourceExhausted,
                format!("open stream quota ({MAX_OPEN_STREAMS_PER_PEER}) exhausted for peer"),
            ));
        }
        let is_local_target = params
            .host_id
            .as_deref()
            .is_none_or(|h| h == RESERVED_HOST_LOCAL || self.local_host_id.as_deref() == Some(h));
        let allow_scm =
            self.direct_local_socket && is_local_target && self.has_feature(FEATURE_SCM_RIGHTS);
        let allow_shm = allow_scm
            && (!self.enforce_team_id_for_owo
                || self.peer.code_signing.as_ref().is_some_and(|sig| {
                    sig.is_valid
                        && !sig.is_adhoc
                        && self.required_team_id.as_deref().is_some_and(|req| {
                            !req.is_empty() && sig.team_identifier.as_deref() == Some(req)
                        })
                }));
        let selected = params
            .transports
            .iter()
            .find(|t| match t {
                StreamTransport::Fd => allow_scm,
                StreamTransport::Shm => allow_shm,
                StreamTransport::Inband => true,
                StreamTransport::ShmRing
                | StreamTransport::MachPort
                | StreamTransport::Unknown(_) => false,
            })
            .cloned();
        let Some(transport) = selected else {
            return Err(CtlError::stream(
                ErrorCode::UnsupportedTransport,
                "requested stream transport requires negotiated 'scm_rights' on a direct local socket",
            ));
        };
        self.open_streams = self.open_streams.saturating_add(1);
        Ok(transport)
    }

    /// Releases one previously opened stream slot for this peer.
    pub fn release_stream(&mut self) {
        self.open_streams = self.open_streams.saturating_sub(1);
    }

    /// Reads the next JSON control envelope (rejecting calls before `accept_hello` succeeds).
    pub fn recv_envelope(&mut self) -> Result<Envelope, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        read_frame(&mut self.stream, self.max_frame_bytes)
    }

    /// Reads the next multiplexed wire frame (`Control` or `bit 31` `Inband`), rejecting calls
    /// before `accept_hello` succeeds and failing closed on reserved `bit 30`.
    pub fn recv_wire_frame(&mut self) -> Result<WireFrame, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        read_wire_frame(&mut self.stream, self.max_frame_bytes)
    }

    /// Reads the next multiplexed zero-parse wire frame (`RawEnvelope` or `bit 31` `Inband`).
    pub fn recv_raw_wire_frame(&mut self) -> Result<RawWireFrame, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        read_raw_wire_frame(&mut self.stream, self.max_frame_bytes)
    }

    /// Sends a daemon-initiated request using the next even `id`.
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

    /// Sends a `bit 31` multiplexed `inband` binary frame on this session.
    pub fn send_inband(&mut self, stream_id: u32, payload: &[u8]) -> Result<(), CtlError> {
        write_inband_frame(&mut self.stream, stream_id, payload, self.max_frame_bytes)
    }

    /// Sends a successful response (`"ok": true`) correlated by `id` (and clears any tracked
    /// in-flight entry for `id` so a late `rpc.cancel` cannot emit a duplicate terminal frame).
    pub fn send_response_ok(
        &mut self,
        id: u64,
        result: Map<String, Value>,
    ) -> Result<(), CtlError> {
        let _ = self.inflight.complete(id);
        write_frame(
            &mut self.stream,
            &Envelope::ResOk { id, result },
            self.max_frame_bytes,
        )
    }

    /// Sends a failed response (`"ok": false`) correlated by `id` (and clears any tracked
    /// in-flight entry for `id` so a late `rpc.cancel` cannot emit a duplicate terminal frame).
    pub fn send_response_err(&mut self, id: u64, error: ErrorObject) -> Result<(), CtlError> {
        let _ = self.inflight.complete(id);
        write_frame(
            &mut self.stream,
            &Envelope::ResErr { id, error },
            self.max_frame_bytes,
        )
    }

    /// Sends a one-way `notify` push frame.
    pub fn send_notify(
        &mut self,
        method: &str,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        params: Map<String, Value>,
    ) -> Result<(), CtlError> {
        write_frame(
            &mut self.stream,
            &Envelope::Notify {
                method: method.to_owned(),
                seq,
                ts_ms,
                params,
            },
            self.max_frame_bytes,
        )
    }

    /// Sends a one-way `notify` frame stamped with authoritative `hub_epoch`, strictly monotonic
    /// `seq >= 1`, and peering validation (`origin_host`, `hop_count <= 1`).
    ///
    /// Callers relaying client-originated `config.changed` / `state.delta` mutations place the
    /// *originating* writer's `origin_client_id` in `params` (never the recipient's `client_id`).
    pub fn send_stamped_notify(
        &mut self,
        method: &str,
        ts_ms: Option<u64>,
        mut params: Map<String, Value>,
    ) -> Result<u64, CtlError> {
        if !self.handshaken {
            return Err(CtlError::HandshakeRequired);
        }
        validate_peering_map(&params, self.local_host_id.as_deref())?;
        let seq = self.next_seq();
        params.insert("hub_epoch".into(), Value::from(self.hub_epoch));
        params.insert("seq".into(), Value::from(seq));
        self.send_notify(method, Some(seq), ts_ms, params)?;
        Ok(seq)
    }

    /// Sends a `ping` frame.
    pub fn send_ping(&mut self, ts_ms: u64) -> Result<(), CtlError> {
        write_frame(
            &mut self.stream,
            &Envelope::Ping { ts_ms },
            self.max_frame_bytes,
        )
    }

    /// Sends a `pong` frame.
    pub fn send_pong(&mut self, ts_ms: u64) -> Result<(), CtlError> {
        write_frame(
            &mut self.stream,
            &Envelope::Pong { ts_ms },
            self.max_frame_bytes,
        )
    }
}

fn validate_peering_map(
    params: &Map<String, Value>,
    local_host_id: Option<&str>,
) -> Result<(), CtlError> {
    let origin_host = match params.get("origin_host") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(CtlError::InvalidParams(
                "origin_host must be a host_id string".into(),
            ));
        }
    };
    let hop_count = match params.get("hop_count") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let v = n.as_u64().ok_or_else(|| {
                CtlError::InvalidParams("hop_count must be a non-negative integer".into())
            })?;
            let clamped = u8::try_from(v).unwrap_or(u8::MAX);
            Some(clamped)
        }
        Some(_) => {
            return Err(CtlError::InvalidParams(
                "hop_count must be an integer".into(),
            ));
        }
    };
    validate_peering_notification(origin_host, hop_count, local_host_id)?;
    Ok(())
}
