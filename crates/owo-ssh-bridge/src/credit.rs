//! `stream.credit` backpressure controller and local-FD-to-inband chunk adapter.

use std::collections::{HashMap, VecDeque};
use std::io::Read;

use owo_ctl::{
    validate_peering_notification, CtlError, ErrorCode, InbandFrame, INBAND_STREAM_ID_LEN,
    MAX_FRAME_BYTES, MAX_OPEN_STREAMS_PER_PEER,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::BridgeError;

/// Feature name advertised on `hello` for bridged `stream.credit` backpressure.
pub const FEATURE_STREAM_CREDIT: &str = "stream_credit";

/// Control-plane notification method granting additional inbound bytes on an `inband` stream.
pub const METHOD_STREAM_CREDIT: &str = "stream.credit";

/// Control-plane notification method closing a bridged `inband` stream and releasing credits.
pub const METHOD_STREAM_CLOSE: &str = "stream.close";

/// Default initial bidirectional credit window per bridged stream (`256 KiB`).
pub const DEFAULT_INITIAL_CREDIT_BYTES: u64 = 256 * 1024;

/// Hard upper bound on any single stream's credit window (`4 MiB`).
pub const MAX_CREDIT_WINDOW_BYTES: u64 = 4 * 1024 * 1024;

/// Default maximum buffered outbound bytes per stream while waiting for peer `stream.credit`.
pub const DEFAULT_MAX_QUEUED_BYTES_PER_STREAM: usize = 1024 * 1024;

/// Wire parameters for `Notify { method: "stream.credit", params }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamCreditParams {
    pub stream_id: u32,
    pub grant_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop_count: Option<u8>,
}

impl StreamCreditParams {
    /// Validates `stream.credit` parameters fail-closed.
    pub fn validate(&self) -> Result<(), BridgeError> {
        if self.stream_id == 0 {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(
                "stream.credit stream_id must be >= 1".into(),
            )));
        }
        if self.grant_bytes == 0 || self.grant_bytes > MAX_CREDIT_WINDOW_BYTES {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(format!(
                "stream.credit grant_bytes {} outside 1..={MAX_CREDIT_WINDOW_BYTES}",
                self.grant_bytes
            ))));
        }
        validate_peering_notification(self.origin_host.as_deref(), self.hop_count, None)?;
        Ok(())
    }

    /// Serializes into a JSON object map for an `owo-ctl` `Envelope::Notify`.
    pub fn to_json_map(&self) -> Result<Map<String, Value>, BridgeError> {
        self.validate()?;
        let val = serde_json::to_value(self).map_err(|err| {
            BridgeError::Ctl(CtlError::InvalidFrame(format!(
                "serialize stream.credit params: {err}"
            )))
        })?;
        match val {
            Value::Object(map) => Ok(map),
            _ => Err(BridgeError::Ctl(CtlError::InvalidFrame(
                "stream.credit params did not serialize to object".into(),
            ))),
        }
    }
}

/// Wire parameters for `Notify { method: "stream.close", params }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamCloseParams {
    pub stream_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop_count: Option<u8>,
}

impl StreamCloseParams {
    /// Validates `stream.close` parameters fail-closed.
    pub fn validate(&self) -> Result<(), BridgeError> {
        if self.stream_id == 0 {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(
                "stream.close stream_id must be >= 1".into(),
            )));
        }
        if let Some(ref reason) = self.reason {
            if reason.is_empty()
                || reason.len() > 256
                || reason.bytes().any(|b| b < 0x20 || b == 0x7F)
            {
                return Err(BridgeError::Ctl(CtlError::InvalidParams(
                    "stream.close reason must be 1..=256 printable bytes".into(),
                )));
            }
        }
        validate_peering_notification(self.origin_host.as_deref(), self.hop_count, None)?;
        Ok(())
    }
}

/// Snapshot of credit window and queued bytes for one active bridged `inband` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamCreditSnapshot {
    pub stream_id: u32,
    pub send_credit: u64,
    pub recv_credit: u64,
    pub recv_consumed_since_grant: u64,
    pub pending_outbound_bytes: usize,
}

#[derive(Debug)]
struct StreamCreditState {
    send_credit: u64,
    recv_credit: u64,
    recv_consumed_since_grant: u64,
    pending_outbound: VecDeque<Vec<u8>>,
    pending_outbound_bytes: usize,
}

/// Per-stream `stream.credit` flow controller enforcing bounded windows and FIFO backpressure.
#[derive(Debug)]
pub struct CreditFlowController {
    initial_credit_bytes: u64,
    max_queued_bytes_per_stream: usize,
    max_inband_payload_bytes: usize,
    replenish_threshold: u64,
    streams: HashMap<u32, StreamCreditState>,
}

impl CreditFlowController {
    /// Constructs a validated credit controller.
    pub fn new(
        initial_credit_bytes: u64,
        max_queued_bytes_per_stream: usize,
        max_frame_bytes: usize,
    ) -> Result<Self, BridgeError> {
        if initial_credit_bytes == 0 || initial_credit_bytes > MAX_CREDIT_WINDOW_BYTES {
            return Err(BridgeError::InvalidConfig(format!(
                "initial_credit_bytes {initial_credit_bytes} outside 1..={MAX_CREDIT_WINDOW_BYTES}"
            )));
        }
        if max_queued_bytes_per_stream == 0 {
            return Err(BridgeError::InvalidConfig(
                "max_queued_bytes_per_stream must be >= 1".into(),
            ));
        }
        let capped_frame = max_frame_bytes.min(MAX_FRAME_BYTES);
        if capped_frame <= INBAND_STREAM_ID_LEN {
            return Err(BridgeError::InvalidConfig(format!(
                "max_frame_bytes {capped_frame} must exceed 4-byte inband stream_id"
            )));
        }
        let max_inband_payload_bytes = capped_frame - INBAND_STREAM_ID_LEN;
        let replenish_threshold = (initial_credit_bytes / 2).max(1);
        Ok(Self {
            initial_credit_bytes,
            max_queued_bytes_per_stream,
            max_inband_payload_bytes,
            replenish_threshold,
            streams: HashMap::new(),
        })
    }

    /// Clamps the maximum emitted `inband` payload size to a negotiated `max_frame_bytes` limit.
    pub fn clamp_max_frame_bytes(&mut self, max_frame_bytes: usize) {
        let capped = max_frame_bytes.min(MAX_FRAME_BYTES);
        if capped > INBAND_STREAM_ID_LEN {
            self.max_inband_payload_bytes = self
                .max_inband_payload_bytes
                .min(capped - INBAND_STREAM_ID_LEN);
        }
    }

    /// Returns the number of currently active bridged `inband` streams.
    #[must_use]
    pub fn active_streams(&self) -> usize {
        self.streams.len()
    }

    /// Returns the current credit snapshot for `stream_id`, if active.
    #[must_use]
    pub fn snapshot(&self, stream_id: u32) -> Option<StreamCreditSnapshot> {
        self.streams.get(&stream_id).map(|s| StreamCreditSnapshot {
            stream_id,
            send_credit: s.send_credit,
            recv_credit: s.recv_credit,
            recv_consumed_since_grant: s.recv_consumed_since_grant,
            pending_outbound_bytes: s.pending_outbound_bytes,
        })
    }

    /// Registers a newly negotiated `inband` stream with initial bidirectional credit windows.
    pub fn open_stream(&mut self, stream_id: u32) -> Result<(), BridgeError> {
        if stream_id == 0 {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(
                "inband stream_id must be >= 1".into(),
            )));
        }
        if self.streams.contains_key(&stream_id) {
            return Err(BridgeError::Ctl(CtlError::InvalidFrame(format!(
                "duplicate active inband stream_id {stream_id}"
            ))));
        }
        if self.streams.len() >= MAX_OPEN_STREAMS_PER_PEER {
            return Err(BridgeError::Ctl(CtlError::stream(
                ErrorCode::TooManyInflight,
                format!("bridged open stream quota ({MAX_OPEN_STREAMS_PER_PEER}) exhausted"),
            )));
        }
        self.streams.insert(
            stream_id,
            StreamCreditState {
                send_credit: self.initial_credit_bytes,
                recv_credit: self.initial_credit_bytes,
                recv_consumed_since_grant: 0,
                pending_outbound: VecDeque::new(),
                pending_outbound_bytes: 0,
            },
        );
        Ok(())
    }

    /// Closes an active stream and drops any queued outbound payloads.
    pub fn close_stream(&mut self, stream_id: u32) -> bool {
        self.streams.remove(&stream_id).is_some()
    }

    /// Submits an outbound `inband` payload for `stream_id`, returning ready frames permitted by
    /// `send_credit` and queuing excess bytes up to `max_queued_bytes_per_stream`.
    ///
    /// Evaluates the queue cap against post-drain remaining bytes so chunked payloads that fit
    /// within available `send_credit` never trigger spurious `SlowConsumer` errors.
    pub fn prepare_outbound(
        &mut self,
        stream_id: u32,
        payload: Vec<u8>,
    ) -> Result<Vec<InbandFrame>, BridgeError> {
        let state = self
            .streams
            .get_mut(&stream_id)
            .ok_or(BridgeError::UnknownStream(stream_id))?;

        if payload.is_empty() {
            return Ok(Vec::new());
        }

        let payload_len = payload.len();
        if state.pending_outbound.is_empty()
            && payload_len <= self.max_inband_payload_bytes
            && (payload_len as u64) <= state.send_credit
        {
            state.send_credit -= payload_len as u64;
            return Ok(vec![InbandFrame { stream_id, payload }]);
        }

        let total_with_new = state.pending_outbound_bytes.saturating_add(payload_len);
        let immediate_drain = usize::try_from(state.send_credit).unwrap_or(usize::MAX);
        let projected_remaining = total_with_new.saturating_sub(immediate_drain);
        if projected_remaining > self.max_queued_bytes_per_stream {
            return Err(BridgeError::SlowConsumer(format!(
                "stream {stream_id} outbound backpressure buffer exceeded ({projected_remaining} > {} B)",
                self.max_queued_bytes_per_stream
            )));
        }
        state.pending_outbound.push_back(payload);
        state.pending_outbound_bytes = total_with_new;

        Ok(drain_outbound_with_credit(
            stream_id,
            state,
            self.max_inband_payload_bytes,
        ))
    }

    /// Applies an incoming `stream.credit` grant from the remote peer and drains queued outbound
    /// `inband` frames in FIFO order as credit allows.
    pub fn on_credit_grant(
        &mut self,
        stream_id: u32,
        grant_bytes: u64,
    ) -> Result<Vec<InbandFrame>, BridgeError> {
        if grant_bytes == 0 || grant_bytes > MAX_CREDIT_WINDOW_BYTES {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(format!(
                "stream.credit grant_bytes {grant_bytes} outside 1..={MAX_CREDIT_WINDOW_BYTES}"
            ))));
        }
        let state = self
            .streams
            .get_mut(&stream_id)
            .ok_or(BridgeError::UnknownStream(stream_id))?;

        let updated = state.send_credit.checked_add(grant_bytes).ok_or_else(|| {
            BridgeError::Ctl(CtlError::InvalidParams(format!(
                "stream {stream_id} credit grant overflowed u64"
            )))
        })?;
        if updated > MAX_CREDIT_WINDOW_BYTES {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(format!(
                "stream {stream_id} send_credit {updated} exceeds MAX_CREDIT_WINDOW_BYTES ({MAX_CREDIT_WINDOW_BYTES})"
            ))));
        }
        state.send_credit = updated;

        Ok(drain_outbound_with_credit(
            stream_id,
            state,
            self.max_inband_payload_bytes,
        ))
    }

    /// Reconciles an explicit locally-originated `stream.credit` grant against local `recv_credit`
    /// before forwarding it to the remote peer, keeping both sides' windows synchronized.
    pub fn on_local_credit_grant(
        &mut self,
        stream_id: u32,
        grant_bytes: u64,
    ) -> Result<(), BridgeError> {
        if grant_bytes == 0 || grant_bytes > MAX_CREDIT_WINDOW_BYTES {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(format!(
                "stream.credit grant_bytes {grant_bytes} outside 1..={MAX_CREDIT_WINDOW_BYTES}"
            ))));
        }
        let state = self
            .streams
            .get_mut(&stream_id)
            .ok_or(BridgeError::UnknownStream(stream_id))?;

        let updated = state.recv_credit.checked_add(grant_bytes).ok_or_else(|| {
            BridgeError::Ctl(CtlError::InvalidParams(format!(
                "stream {stream_id} recv_credit overflowed u64"
            )))
        })?;
        if updated > MAX_CREDIT_WINDOW_BYTES {
            return Err(BridgeError::Ctl(CtlError::InvalidParams(format!(
                "stream {stream_id} recv_credit {updated} exceeds MAX_CREDIT_WINDOW_BYTES ({MAX_CREDIT_WINDOW_BYTES})"
            ))));
        }
        state.recv_credit = updated;
        state.recv_consumed_since_grant =
            state.recv_consumed_since_grant.saturating_sub(grant_bytes);
        Ok(())
    }

    /// Accounts for an incoming `inband` payload from the remote peer.
    ///
    /// Fails closed with [`BridgeError::SlowConsumer`] if the peer exceeded its advertised
    /// receive credit window. Returns `Ok(Some(grant_bytes))` when consumed bytes reach the
    /// replenishment threshold so the caller emits a `stream.credit` notification.
    pub fn on_inbound_data(
        &mut self,
        stream_id: u32,
        payload_len: usize,
    ) -> Result<Option<u64>, BridgeError> {
        let state = self
            .streams
            .get_mut(&stream_id)
            .ok_or(BridgeError::UnknownStream(stream_id))?;

        let len_u64 = payload_len as u64;
        if len_u64 > state.recv_credit {
            return Err(BridgeError::SlowConsumer(format!(
                "stream {stream_id} peer violated credit window (sent {len_u64} B with {} B credit)",
                state.recv_credit
            )));
        }
        state.recv_credit -= len_u64;
        state.recv_consumed_since_grant = state.recv_consumed_since_grant.saturating_add(len_u64);

        if state.recv_consumed_since_grant >= self.replenish_threshold {
            let max_addable = MAX_CREDIT_WINDOW_BYTES.saturating_sub(state.recv_credit);
            let grant = state.recv_consumed_since_grant.min(max_addable);
            if grant == 0 {
                return Ok(None);
            }
            state.recv_consumed_since_grant = state.recv_consumed_since_grant.saturating_sub(grant);
            state.recv_credit = state.recv_credit.saturating_add(grant);
            Ok(Some(grant))
        } else {
            Ok(None)
        }
    }
}

fn drain_outbound_with_credit(
    stream_id: u32,
    state: &mut StreamCreditState,
    max_chunk_bytes: usize,
) -> Vec<InbandFrame> {
    let mut ready = Vec::new();
    while state.send_credit > 0 {
        let Some(mut front) = state.pending_outbound.pop_front() else {
            break;
        };
        let allowed = usize::try_from(state.send_credit)
            .unwrap_or(usize::MAX)
            .min(max_chunk_bytes);
        if allowed == 0 {
            state.pending_outbound.push_front(front);
            break;
        }
        if front.len() <= allowed {
            let len = front.len();
            state.send_credit -= len as u64;
            state.pending_outbound_bytes = state.pending_outbound_bytes.saturating_sub(len);
            ready.push(InbandFrame {
                stream_id,
                payload: front,
            });
        } else {
            let remainder = front.split_off(allowed);
            let sent_len = front.len();
            state.send_credit -= sent_len as u64;
            state.pending_outbound_bytes = state.pending_outbound_bytes.saturating_sub(sent_len);
            state.pending_outbound.push_front(remainder);
            ready.push(InbandFrame {
                stream_id,
                payload: front,
            });
        }
    }
    ready
}

/// Reads up to `max_chunk_bytes` raw stream bytes from a local byte stream (such as one end of a
/// local `socketpair` whose `SCM_RIGHTS` FD stays strictly local) and converts them into
/// credit-governed `inband` frames.
///
/// Returns `(ready_frames, reached_eof)`. Any ancillary control messages are never accepted on
/// plain `Read`, guaranteeing zero FD leakage across the bridge.
pub fn pump_fd_stream_to_inband<R: Read>(
    reader: &mut R,
    stream_id: u32,
    max_chunk_bytes: usize,
    credits: &mut CreditFlowController,
) -> Result<(Vec<InbandFrame>, bool), BridgeError> {
    if max_chunk_bytes == 0 {
        return Err(BridgeError::InvalidConfig(
            "max_chunk_bytes must be >= 1".into(),
        ));
    }
    let capped = max_chunk_bytes.min(MAX_FRAME_BYTES - INBAND_STREAM_ID_LEN);
    let mut buf = vec![0u8; capped];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok((Vec::new(), true)),
            Ok(n) => {
                buf.truncate(n);
                let frames = credits.prepare_outbound(stream_id, buf)?;
                return Ok((frames, false));
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(BridgeError::Ctl(CtlError::io(
                    "read local FD stream for inband conversion",
                    err,
                )));
            }
        }
    }
}
