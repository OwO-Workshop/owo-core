//! Pure sans-IO bridge protocol engine enforcing:
//! - `"scm_rights"` stripping and `Fd`/`Shm` -> `Inband` stream negotiation conversion
//! - `stream.credit` backpressure and automatic credit replenishment
//! - `origin_host` provenance stamping and `hop_count <= 1` loop prevention (`CycleDetected`)

use std::collections::HashMap;

use owo_ctl::{
    validate_peering_notification, CtlError, Envelope, ErrorCode, StreamOpenParams,
    StreamOpenResult, StreamTransport, WireFrame, FEATURE_INBAND_STREAMS, FEATURE_SCM_RIGHTS,
    MAX_INFLIGHT_REQUESTS, MAX_NOTIFICATION_HOP_COUNT, MIN_NEGOTIATED_FRAME_BYTES,
    RESERVED_HOST_LOCAL,
};
use serde_json::{Map, Value};

use crate::credit::{
    CreditFlowController, StreamCloseParams, StreamCreditParams, FEATURE_STREAM_CREDIT,
    METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT,
};
use crate::{BridgeConfig, BridgeError};

const FIELD_ORIGIN_HOST: &str = "origin_host";
const FIELD_HOP_COUNT: &str = "hop_count";
const MAX_HELLO_FEATURES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingMethod {
    Hello { injected_features: Vec<String> },
    StreamOpen,
    Other,
}

/// Output frames produced by a single [`BridgeEngine`] state transition.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BridgeActions {
    /// Frames to write to the local `owod.sock` connection.
    pub to_local: Vec<WireFrame>,
    /// Frames to write to the remote SSH stdio pipe.
    pub to_stdio: Vec<WireFrame>,
}

impl BridgeActions {
    fn to_local_one(frame: WireFrame) -> Self {
        Self {
            to_local: vec![frame],
            to_stdio: Vec::new(),
        }
    }

    fn to_stdio_one(frame: WireFrame) -> Self {
        Self {
            to_local: Vec::new(),
            to_stdio: vec![frame],
        }
    }

    fn reply_local_err(id: u64, err: &BridgeError) -> Self {
        Self::to_local_one(WireFrame::Control(Envelope::ResErr {
            id,
            error: err.to_error_object(),
        }))
    }

    fn reply_stdio_err(id: u64, err: &BridgeError) -> Self {
        Self::to_stdio_one(WireFrame::Control(Envelope::ResErr {
            id,
            error: err.to_error_object(),
        }))
    }
}

/// Diagnostic counters recorded by [`BridgeEngine`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BridgeStats {
    pub local_to_stdio_frames: u64,
    pub stdio_to_local_frames: u64,
    pub scm_rights_stripped: u64,
    pub fd_streams_converted: u64,
    pub credit_grants_sent: u64,
    pub credit_grants_received: u64,
    pub loops_rejected: u64,
}

/// Pure sans-IO protocol engine for one endpoint of `owo-ssh-bridge`.
#[derive(Debug)]
pub struct BridgeEngine {
    config: BridgeConfig,
    credits: CreditFlowController,
    pending_local_requests: HashMap<u64, PendingMethod>,
    pending_stdio_requests: HashMap<u64, PendingMethod>,
    stats: BridgeStats,
}

impl BridgeEngine {
    /// Creates a new validated [`BridgeEngine`].
    pub fn new(config: BridgeConfig) -> Result<Self, BridgeError> {
        config.validate()?;
        let credits = CreditFlowController::new(
            config.initial_credit_bytes,
            config.max_queued_bytes_per_stream,
            config.max_frame_bytes,
        )?;
        Ok(Self {
            config,
            credits,
            pending_local_requests: HashMap::new(),
            pending_stdio_requests: HashMap::new(),
            stats: BridgeStats::default(),
        })
    }

    /// Returns a read-only reference to the `stream.credit` controller.
    #[must_use]
    pub const fn credits(&self) -> &CreditFlowController {
        &self.credits
    }

    /// Returns cumulative bridge statistics.
    #[must_use]
    pub const fn stats(&self) -> BridgeStats {
        self.stats
    }

    /// Processes one wire frame received from the local `owod.sock` (egress toward SSH stdio).
    pub fn on_from_local(&mut self, frame: WireFrame) -> Result<BridgeActions, BridgeError> {
        self.stats.local_to_stdio_frames = self.stats.local_to_stdio_frames.saturating_add(1);
        match frame {
            WireFrame::Control(env) => self.handle_local_control(env),
            WireFrame::Inband(inband) => {
                let ready = self
                    .credits
                    .prepare_outbound(inband.stream_id, inband.payload)?;
                Ok(BridgeActions {
                    to_local: Vec::new(),
                    to_stdio: ready.into_iter().map(WireFrame::Inband).collect(),
                })
            }
        }
    }

    /// Processes one wire frame received from the remote SSH stdio pipe (ingress toward `owod.sock`).
    pub fn on_from_stdio(&mut self, frame: WireFrame) -> Result<BridgeActions, BridgeError> {
        self.stats.stdio_to_local_frames = self.stats.stdio_to_local_frames.saturating_add(1);
        match frame {
            WireFrame::Control(env) => self.handle_stdio_control(env),
            WireFrame::Inband(inband) => {
                let stream_id = inband.stream_id;
                let maybe_grant = self
                    .credits
                    .on_inbound_data(stream_id, inband.payload.len())?;
                let mut actions = BridgeActions::to_local_one(WireFrame::Inband(inband));
                if let Some(grant_bytes) = maybe_grant {
                    let credit_params = StreamCreditParams {
                        stream_id,
                        grant_bytes,
                        origin_host: Some(self.config.local_host_id.clone()),
                        hop_count: Some(1),
                    };
                    let map = credit_params.to_json_map()?;
                    actions.to_stdio.push(WireFrame::Control(Envelope::Notify {
                        method: METHOD_STREAM_CREDIT.to_owned(),
                        seq: None,
                        ts_ms: None,
                        params: map,
                    }));
                    self.stats.credit_grants_sent = self.stats.credit_grants_sent.saturating_add(1);
                }
                Ok(actions)
            }
        }
    }

    fn handle_local_control(&mut self, env: Envelope) -> Result<BridgeActions, BridgeError> {
        match env {
            Envelope::Req {
                id,
                method,
                mut params,
            } => {
                if self.pending_local_requests.contains_key(&id) {
                    let err = BridgeError::Ctl(CtlError::InvalidParams(format!(
                        "duplicate in-flight local req.id {id}"
                    )));
                    return Ok(BridgeActions::reply_local_err(id, &err));
                }

                if method == "hello" {
                    let injected_features = match self.sanitize_hello_request(&mut params) {
                        Ok(injected) => injected,
                        Err(err) => return Ok(BridgeActions::reply_local_err(id, &err)),
                    };
                    track_pending(
                        &mut self.pending_local_requests,
                        id,
                        PendingMethod::Hello { injected_features },
                    )?;
                    return Ok(BridgeActions::to_stdio_one(WireFrame::Control(
                        Envelope::Req { id, method, params },
                    )));
                }

                if let Err(err) = self.stamp_egress_provenance(&mut params) {
                    if matches!(err, BridgeError::CycleDetected(_)) {
                        self.stats.loops_rejected = self.stats.loops_rejected.saturating_add(1);
                    }
                    return Ok(BridgeActions::reply_local_err(id, &err));
                }
                if method == "service.call" {
                    // Never forward local kernel-verified caller metadata across hosts; the remote
                    // hub stamps verified caller identity on its side.
                    params.remove("caller_pid");
                    params.remove("caller_role");
                    params.remove("caller_service_id");
                }

                let pending_kind = if method == "stream.open" {
                    // `StreamOpenParams::validate` forbids `origin_host`/`hop_count` in `extra`;
                    // temporarily pop the freshly stamped bridge provenance around rewrite.
                    let origin = params.remove(FIELD_ORIGIN_HOST);
                    let hop = params.remove(FIELD_HOP_COUNT);
                    if let Err(err) = self.rewrite_stream_open_to_inband(&mut params) {
                        return Ok(BridgeActions::reply_local_err(id, &err));
                    }
                    if let Some(origin) = origin {
                        params.insert(FIELD_ORIGIN_HOST.to_owned(), origin);
                    }
                    if let Some(hop) = hop {
                        params.insert(FIELD_HOP_COUNT.to_owned(), hop);
                    }
                    PendingMethod::StreamOpen
                } else {
                    PendingMethod::Other
                };
                track_pending(&mut self.pending_local_requests, id, pending_kind)?;

                Ok(BridgeActions::to_stdio_one(WireFrame::Control(
                    Envelope::Req { id, method, params },
                )))
            }
            Envelope::ResOk { id, mut result } => {
                match self.pending_stdio_requests.remove(&id) {
                    Some(PendingMethod::Hello { injected_features }) => {
                        self.sanitize_hello_result(&mut result, &injected_features);
                    }
                    Some(PendingMethod::StreamOpen) => {
                        if let Err(err) = self.validate_and_register_stream_open_result(&result) {
                            return Ok(BridgeActions::reply_stdio_err(id, &err));
                        }
                    }
                    Some(PendingMethod::Other) | None => {}
                }
                Ok(BridgeActions::to_stdio_one(WireFrame::Control(
                    Envelope::ResOk { id, result },
                )))
            }
            Envelope::ResErr { id, error } => {
                self.pending_stdio_requests.remove(&id);
                Ok(BridgeActions::to_stdio_one(WireFrame::Control(
                    Envelope::ResErr { id, error },
                )))
            }
            Envelope::Notify {
                method,
                seq,
                ts_ms,
                mut params,
            } => {
                // Validate and stamp provenance BEFORE mutating any stream/credit state so a
                // rejected cycle can never tear down an active stream or desync counters.
                if let Err(err) = self.stamp_egress_provenance(&mut params) {
                    if matches!(err, BridgeError::CycleDetected(_)) {
                        self.stats.loops_rejected = self.stats.loops_rejected.saturating_add(1);
                    }
                    return Err(err);
                }

                if method == METHOD_STREAM_CREDIT {
                    let parsed: StreamCreditParams =
                        serde_json::from_value(Value::Object(params.clone())).map_err(|err| {
                            BridgeError::Ctl(CtlError::InvalidParams(format!(
                                "invalid stream.credit params: {err}"
                            )))
                        })?;
                    parsed.validate()?;
                    self.credits
                        .on_local_credit_grant(parsed.stream_id, parsed.grant_bytes)?;
                    self.stats.credit_grants_sent = self.stats.credit_grants_sent.saturating_add(1);
                } else if method == METHOD_STREAM_CLOSE {
                    let parsed: StreamCloseParams =
                        serde_json::from_value(Value::Object(params.clone())).map_err(|err| {
                            BridgeError::Ctl(CtlError::InvalidParams(format!(
                                "invalid stream.close params: {err}"
                            )))
                        })?;
                    parsed.validate()?;
                    self.credits.close_stream(parsed.stream_id);
                }

                Ok(BridgeActions::to_stdio_one(WireFrame::Control(
                    Envelope::Notify {
                        method,
                        seq,
                        ts_ms,
                        params,
                    },
                )))
            }
            Envelope::Ping { ts_ms } => Ok(BridgeActions::to_stdio_one(WireFrame::Control(
                Envelope::Ping { ts_ms },
            ))),
            Envelope::Pong { ts_ms } => Ok(BridgeActions::to_stdio_one(WireFrame::Control(
                Envelope::Pong { ts_ms },
            ))),
            _ => Err(BridgeError::Ctl(CtlError::InvalidFrame(
                "unsupported envelope variant".into(),
            ))),
        }
    }

    fn handle_stdio_control(&mut self, env: Envelope) -> Result<BridgeActions, BridgeError> {
        match env {
            Envelope::Req {
                id,
                method,
                mut params,
            } => {
                if self.pending_stdio_requests.contains_key(&id) {
                    let err = BridgeError::Ctl(CtlError::InvalidParams(format!(
                        "duplicate in-flight stdio req.id {id}"
                    )));
                    return Ok(BridgeActions::reply_stdio_err(id, &err));
                }

                if method == "hello" {
                    let injected_features = match self.sanitize_hello_request(&mut params) {
                        Ok(injected) => injected,
                        Err(err) => return Ok(BridgeActions::reply_stdio_err(id, &err)),
                    };
                    track_pending(
                        &mut self.pending_stdio_requests,
                        id,
                        PendingMethod::Hello { injected_features },
                    )?;
                    return Ok(BridgeActions::to_local_one(WireFrame::Control(
                        Envelope::Req { id, method, params },
                    )));
                }

                let preserves_peering_fields =
                    matches!(method.as_str(), "events.emit" | "event.emit");
                if let Err(err) =
                    self.validate_ingress_provenance(&mut params, preserves_peering_fields)
                {
                    if matches!(err, BridgeError::CycleDetected(_)) {
                        self.stats.loops_rejected = self.stats.loops_rejected.saturating_add(1);
                    }
                    return Ok(BridgeActions::reply_stdio_err(id, &err));
                }

                // Preserve `origin_host`/`hop_count` on peering-aware requests (`events.emit` /
                // `event.emit`) so `owod` retains hop provenance on re-broadcast; strip bridge
                // metadata on strict `#[serde(deny_unknown_fields)]` RPC DTOs (`service.call`).
                if !preserves_peering_fields {
                    params.remove(FIELD_ORIGIN_HOST);
                    params.remove(FIELD_HOP_COUNT);
                    params.remove("caller_pid");
                    params.remove("caller_role");
                    params.remove("caller_service_id");
                }

                let pending_kind = if method == "stream.open" {
                    if let Err(err) = self.rewrite_stream_open_to_inband(&mut params) {
                        return Ok(BridgeActions::reply_stdio_err(id, &err));
                    }
                    PendingMethod::StreamOpen
                } else {
                    PendingMethod::Other
                };
                track_pending(&mut self.pending_stdio_requests, id, pending_kind)?;

                Ok(BridgeActions::to_local_one(WireFrame::Control(
                    Envelope::Req { id, method, params },
                )))
            }
            Envelope::ResOk { id, mut result } => {
                match self.pending_local_requests.remove(&id) {
                    Some(PendingMethod::Hello { injected_features }) => {
                        self.sanitize_hello_result(&mut result, &injected_features);
                    }
                    Some(PendingMethod::StreamOpen) => {
                        if let Err(err) = self.validate_and_register_stream_open_result(&result) {
                            return Ok(BridgeActions::reply_local_err(id, &err));
                        }
                    }
                    Some(PendingMethod::Other) | None => {}
                }
                Ok(BridgeActions::to_local_one(WireFrame::Control(
                    Envelope::ResOk { id, result },
                )))
            }
            Envelope::ResErr { id, error } => {
                self.pending_local_requests.remove(&id);
                Ok(BridgeActions::to_local_one(WireFrame::Control(
                    Envelope::ResErr { id, error },
                )))
            }
            Envelope::Notify {
                method,
                seq,
                ts_ms,
                mut params,
            } => {
                if let Err(err) = self.validate_ingress_provenance(&mut params, true) {
                    if matches!(err, BridgeError::CycleDetected(_)) {
                        self.stats.loops_rejected = self.stats.loops_rejected.saturating_add(1);
                    }
                    return Err(err);
                }

                if method == METHOD_STREAM_CREDIT {
                    let parsed: StreamCreditParams = serde_json::from_value(Value::Object(params))
                        .map_err(|err| {
                            BridgeError::Ctl(CtlError::InvalidParams(format!(
                                "invalid stream.credit params: {err}"
                            )))
                        })?;
                    parsed.validate()?;
                    let drained = self
                        .credits
                        .on_credit_grant(parsed.stream_id, parsed.grant_bytes)?;
                    self.stats.credit_grants_received =
                        self.stats.credit_grants_received.saturating_add(1);
                    return Ok(BridgeActions {
                        to_local: Vec::new(),
                        to_stdio: drained.into_iter().map(WireFrame::Inband).collect(),
                    });
                }

                if method == METHOD_STREAM_CLOSE {
                    let parsed: StreamCloseParams =
                        serde_json::from_value(Value::Object(params.clone())).map_err(|err| {
                            BridgeError::Ctl(CtlError::InvalidParams(format!(
                                "invalid stream.close params: {err}"
                            )))
                        })?;
                    parsed.validate()?;
                    self.credits.close_stream(parsed.stream_id);
                    return Ok(BridgeActions::to_local_one(WireFrame::Control(
                        Envelope::Notify {
                            method,
                            seq,
                            ts_ms,
                            params,
                        },
                    )));
                }

                Ok(BridgeActions::to_local_one(WireFrame::Control(
                    Envelope::Notify {
                        method,
                        seq,
                        ts_ms,
                        params,
                    },
                )))
            }
            Envelope::Ping { ts_ms } => Ok(BridgeActions::to_local_one(WireFrame::Control(
                Envelope::Ping { ts_ms },
            ))),
            Envelope::Pong { ts_ms } => Ok(BridgeActions::to_local_one(WireFrame::Control(
                Envelope::Pong { ts_ms },
            ))),
            _ => Err(BridgeError::Ctl(CtlError::InvalidFrame(
                "unsupported envelope variant".into(),
            ))),
        }
    }

    fn sanitize_hello_request(
        &mut self,
        params: &mut Map<String, Value>,
    ) -> Result<Vec<String>, BridgeError> {
        if let Some(Value::Array(req_feats)) = params.get("required_features") {
            if req_feats
                .iter()
                .any(|v| v.as_str() == Some(FEATURE_SCM_RIGHTS))
            {
                return Err(BridgeError::UnsupportedTransport(
                    "required feature 'scm_rights' is forbidden across stdio bridge".into(),
                ));
            }
        }

        // Clamp `max_frame_bytes` down to the bridge's configured cap so the hub never emits
        // frames larger than this bridge accepts.
        if let Some(requested_max) = params.get("max_frame_bytes").and_then(Value::as_u64) {
            let cap_u64 = self.config.max_frame_bytes as u64;
            if requested_max > cap_u64 {
                params.insert("max_frame_bytes".to_owned(), Value::from(cap_u64));
            }
        }

        let mut features = match params.get("features") {
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len() + 2);
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(BridgeError::Ctl(CtlError::InvalidParams(
                            "hello.features entries must be strings".into(),
                        )));
                    };
                    if s == FEATURE_SCM_RIGHTS {
                        self.stats.scm_rights_stripped =
                            self.stats.scm_rights_stripped.saturating_add(1);
                        continue;
                    }
                    if !out.iter().any(|existing: &String| existing == s) {
                        out.push(s.to_owned());
                    }
                }
                out
            }
            Some(_) => {
                return Err(BridgeError::Ctl(CtlError::InvalidParams(
                    "hello.features must be an array".into(),
                )));
            }
            None => Vec::new(),
        };

        let mut injected = Vec::new();
        for synthetic in [FEATURE_INBAND_STREAMS, FEATURE_STREAM_CREDIT] {
            if !features.iter().any(|f| f == synthetic) && features.len() < MAX_HELLO_FEATURES {
                features.push(synthetic.to_owned());
                injected.push(synthetic.to_owned());
            }
        }
        params.insert(
            "features".to_owned(),
            Value::Array(features.into_iter().map(Value::String).collect()),
        );
        Ok(injected)
    }

    fn sanitize_hello_result(
        &mut self,
        result: &mut Map<String, Value>,
        injected_features: &[String],
    ) {
        if let Some(negotiated_max) = result.get("max_frame_bytes").and_then(Value::as_u64) {
            if negotiated_max >= u64::from(MIN_NEGOTIATED_FRAME_BYTES) {
                if let Ok(cap) = usize::try_from(negotiated_max) {
                    self.credits.clamp_max_frame_bytes(cap);
                }
            }
        }
        if let Some(Value::Array(arr)) = result.get_mut("features") {
            let before_scm = arr.len();
            arr.retain(|v| v.as_str() != Some(FEATURE_SCM_RIGHTS));
            let removed_scm = before_scm.saturating_sub(arr.len());
            if removed_scm > 0 {
                self.stats.scm_rights_stripped = self
                    .stats
                    .scm_rights_stripped
                    .saturating_add(removed_scm as u64);
            }
            // Strip any bridge-synthesized features the requester did not originally advertise so
            // `CtlClient::handshake`'s strict subset check stays intact.
            if !injected_features.is_empty() {
                arr.retain(|v| {
                    v.as_str()
                        .is_none_or(|s| !injected_features.iter().any(|inj| inj == s))
                });
            }
        }
    }

    fn rewrite_stream_open_to_inband(
        &mut self,
        params: &mut Map<String, Value>,
    ) -> Result<(), BridgeError> {
        let mut parsed: StreamOpenParams = serde_json::from_value(Value::Object(params.clone()))
            .map_err(|err| {
                BridgeError::Ctl(CtlError::InvalidParams(format!(
                    "invalid stream.open params: {err}"
                )))
            })?;
        parsed.validate()?;

        let had_fd_or_shm = parsed
            .transports
            .iter()
            .any(|t| matches!(t, StreamTransport::Fd | StreamTransport::Shm));
        if had_fd_or_shm || parsed.fd_kind.is_some() {
            parsed.transports = vec![StreamTransport::Inband];
            parsed.fd_kind = None;
            self.stats.fd_streams_converted = self.stats.fd_streams_converted.saturating_add(1);
        }
        parsed.validate()?;

        let Value::Object(rewritten) = serde_json::to_value(&parsed).map_err(|err| {
            BridgeError::Ctl(CtlError::InvalidFrame(format!(
                "serialize rewritten stream.open params: {err}"
            )))
        })?
        else {
            return Err(BridgeError::Ctl(CtlError::InvalidFrame(
                "stream.open params did not serialize to object".into(),
            )));
        };
        *params = rewritten;
        Ok(())
    }

    fn validate_and_register_stream_open_result(
        &mut self,
        result: &Map<String, Value>,
    ) -> Result<(), BridgeError> {
        let parsed: StreamOpenResult = serde_json::from_value(Value::Object(result.clone()))
            .map_err(|err| {
                BridgeError::Ctl(CtlError::InvalidParams(format!(
                    "invalid stream.open result: {err}"
                )))
            })?;
        parsed.validate()?;
        if parsed.transport != StreamTransport::Inband {
            return Err(BridgeError::UnsupportedTransport(format!(
                "bridged stream.open result negotiated '{}' (only 'inband' is permitted across stdio bridge)",
                parsed.transport.as_str()
            )));
        }
        self.credits.open_stream(parsed.stream_id)?;
        Ok(())
    }

    /// Stamps `origin_host` and increments `hop_count` (`0 -> 1`) on frames leaving the local host.
    ///
    /// Rejects any frame that has already crossed a bridge (`hop_count >= 1`) or whose
    /// `origin_host` already matches `peer_host_id` with [`BridgeError::CycleDetected`].
    fn stamp_egress_provenance(&self, params: &mut Map<String, Value>) -> Result<(), BridgeError> {
        let existing_origin = parse_optional_origin(params)?;
        let existing_hops = parse_optional_hop_count(params)?;
        let current_hops = existing_hops.unwrap_or(0);

        if current_hops >= MAX_NOTIFICATION_HOP_COUNT {
            return Err(BridgeError::CycleDetected(format!(
                "refusing multi-hop bridge forward (existing hop_count={current_hops}, next={} > {MAX_NOTIFICATION_HOP_COUNT})",
                current_hops.saturating_add(1)
            )));
        }

        let origin = match existing_origin {
            None | Some(RESERVED_HOST_LOCAL) => self.config.local_host_id.clone(),
            Some(explicit) => explicit.to_owned(),
        };

        if self.config.peer_host_id.as_deref() == Some(origin.as_str()) {
            return Err(BridgeError::CycleDetected(format!(
                "refusing to reflect message back to peer origin_host '{origin}'"
            )));
        }

        let next_hops = current_hops.saturating_add(1);
        validate_peering_notification(
            Some(origin.as_str()),
            Some(next_hops),
            self.config.peer_host_id.as_deref(),
        )?;

        params.insert(FIELD_ORIGIN_HOST.to_owned(), Value::String(origin));
        params.insert(FIELD_HOP_COUNT.to_owned(), Value::from(next_hops));
        Ok(())
    }

    /// Validates provenance on frames arriving from remote stdio into the local host.
    ///
    /// Always fails closed with [`BridgeError::CycleDetected`] when `hop_count > 1` or when
    /// `origin_host == local_host_id`. On notifications and `events.emit` requests
    /// (`require_provenance == true`), enforces concrete remote `origin_host` and `hop_count == 1`.
    fn validate_ingress_provenance(
        &self,
        params: &mut Map<String, Value>,
        require_provenance: bool,
    ) -> Result<(), BridgeError> {
        let existing_origin = parse_optional_origin(params)?.map(str::to_owned);
        let existing_hops = parse_optional_hop_count(params)?;

        if let Some(hops) = existing_hops {
            if hops > MAX_NOTIFICATION_HOP_COUNT {
                return Err(BridgeError::CycleDetected(format!(
                    "bridged message hop_count {hops} exceeds peering limit {MAX_NOTIFICATION_HOP_COUNT}"
                )));
            }
        }

        if let Some(ref origin) = existing_origin {
            if origin == &self.config.local_host_id {
                return Err(BridgeError::CycleDetected(format!(
                    "bridged message looped back to origin_host '{origin}'"
                )));
            }
        }

        match (existing_origin.as_deref(), existing_hops) {
            (origin, Some(hops @ 1..)) => {
                validate_peering_notification(
                    origin,
                    Some(hops),
                    Some(self.config.local_host_id.as_str()),
                )?;
                Ok(())
            }
            (Some(origin), None | Some(0)) => {
                if origin == RESERVED_HOST_LOCAL {
                    return Err(BridgeError::Ctl(CtlError::InvalidParams(
                        "bridged message origin_host cannot be reserved 'local'".into(),
                    )));
                }
                validate_peering_notification(
                    Some(origin),
                    Some(1),
                    Some(self.config.local_host_id.as_str()),
                )?;
                params.insert(FIELD_HOP_COUNT.to_owned(), Value::from(1u8));
                Ok(())
            }
            (None, None | Some(0)) => {
                if !require_provenance {
                    return Ok(());
                }
                if let Some(ref peer_host) = self.config.peer_host_id {
                    validate_peering_notification(
                        Some(peer_host.as_str()),
                        Some(1),
                        Some(self.config.local_host_id.as_str()),
                    )?;
                    params.insert(
                        FIELD_ORIGIN_HOST.to_owned(),
                        Value::String(peer_host.clone()),
                    );
                    params.insert(FIELD_HOP_COUNT.to_owned(), Value::from(1u8));
                    Ok(())
                } else {
                    Err(BridgeError::Ctl(CtlError::InvalidParams(
                        "bridged notification requires non-local origin_host".into(),
                    )))
                }
            }
        }
    }
}

fn track_pending(
    pending: &mut HashMap<u64, PendingMethod>,
    id: u64,
    method: PendingMethod,
) -> Result<(), BridgeError> {
    if pending.len() >= MAX_INFLIGHT_REQUESTS {
        return Err(BridgeError::Ctl(CtlError::stream(
            ErrorCode::TooManyInflight,
            format!("pending bridged control requests exceeded limit ({MAX_INFLIGHT_REQUESTS})"),
        )));
    }
    pending.insert(id, method);
    Ok(())
}

fn parse_optional_origin(params: &Map<String, Value>) -> Result<Option<&str>, BridgeError> {
    match params.get(FIELD_ORIGIN_HOST) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(BridgeError::Ctl(CtlError::InvalidParams(
            "origin_host must be a host_id string".into(),
        ))),
    }
}

fn parse_optional_hop_count(params: &Map<String, Value>) -> Result<Option<u8>, BridgeError> {
    match params.get(FIELD_HOP_COUNT) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let raw = n.as_u64().ok_or_else(|| {
                BridgeError::Ctl(CtlError::InvalidParams(
                    "hop_count must be a non-negative integer".into(),
                ))
            })?;
            Ok(Some(u8::try_from(raw).unwrap_or(u8::MAX)))
        }
        Some(_) => Err(BridgeError::Ctl(CtlError::InvalidParams(
            "hop_count must be an integer".into(),
        ))),
    }
}
