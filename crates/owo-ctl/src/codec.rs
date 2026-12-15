//! Sans-IO `u32 BE` length-prefixed UTF-8 JSON & multiplexed MSB `inband` framing codec for
//! `owo-ctl` v2 (`&RawValue` / `Box<RawValue>` zero-parse forwarding, `bit 31` inband dispatch,
//! and fail-closed `bit 30` CBOR reservation).

use std::borrow::Cow;
use std::fmt;
use std::io::{Read, Write};

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::error::CtlError;
use crate::model::{Envelope, is_valid_method_name};
use crate::stream::{
    CBOR_RESERVED_BIT, FRAME_LEN_MASK, FrameHeaderKind, INBAND_FRAME_BIT, INBAND_STREAM_ID_LEN,
    InbandFrame, encode_inband_frame, parse_wire_header,
};
use crate::{MAX_FRAME_BYTES, MAX_JSON_DEPTH};

/// Length of the big-endian `u32` frame header in bytes.
pub const FRAME_HEADER_LEN: usize = 4;

/// Returns `true` iff a validated JSON `RawValue` slice represents a JSON object (`{ ... }`).
#[must_use]
fn is_json_object_raw(raw: &RawValue) -> bool {
    let trimmed = raw.get().trim();
    trimmed.starts_with('{') && trimmed.ends_with('}')
}

/// Zero-allocation string deserializer borrowing unescaped JSON strings as `Cow::Borrowed`
/// and falling back to `Cow::Owned` only when JSON escape decoding is required.
struct BorrowedCowStr<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for BorrowedCowStr<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;

        impl<'de> Visitor<'de> for StrVisitor {
            type Value = BorrowedCowStr<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON string")
            }

            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(BorrowedCowStr(Cow::Borrowed(v)))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BorrowedCowStr(Cow::Owned(v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BorrowedCowStr(Cow::Owned(v)))
            }
        }

        deserializer.deserialize_str(StrVisitor)
    }
}

/// Zero-copy borrowed control-plane envelope using `&'a RawValue` for zero-parse forwarding.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum BorrowedRawEnvelope<'a> {
    Req {
        id: u64,
        method: Cow<'a, str>,
        params: &'a RawValue,
    },
    ResOk {
        id: u64,
        result: &'a RawValue,
    },
    ResErr {
        id: u64,
        error: &'a RawValue,
    },
    Notify {
        method: Cow<'a, str>,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        params: &'a RawValue,
    },
    Ping {
        ts_ms: u64,
    },
    Pong {
        ts_ms: u64,
    },
}

impl<'a> BorrowedRawEnvelope<'a> {
    /// Validates envelope structural invariants (`id >= 1`, valid method, JSON-object payloads).
    pub fn validate(&self) -> Result<(), CtlError> {
        match self {
            Self::Req { id, method, params } => {
                if *id == 0 {
                    return Err(CtlError::InvalidParams("req.id must be >= 1".into()));
                }
                if !is_valid_method_name(method) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid req.method '{method}'"
                    )));
                }
                if !is_json_object_raw(params) {
                    return Err(CtlError::InvalidFrame(
                        "req.params must be a JSON object".into(),
                    ));
                }
                Ok(())
            }
            Self::ResOk { id, result } => {
                if *id == 0 {
                    return Err(CtlError::InvalidParams("res.id must be >= 1".into()));
                }
                if !is_json_object_raw(result) {
                    return Err(CtlError::InvalidFrame(
                        "res.result must be a JSON object".into(),
                    ));
                }
                Ok(())
            }
            Self::ResErr { id, error } => {
                if *id == 0 {
                    return Err(CtlError::InvalidParams("res.id must be >= 1".into()));
                }
                if !is_json_object_raw(error) {
                    return Err(CtlError::InvalidFrame(
                        "res.error must be a JSON object".into(),
                    ));
                }
                Ok(())
            }
            Self::Notify { method, params, .. } => {
                if !is_valid_method_name(method) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid notify.method '{method}'"
                    )));
                }
                if !is_json_object_raw(params) {
                    return Err(CtlError::InvalidFrame(
                        "notify.params must be a JSON object".into(),
                    ));
                }
                Ok(())
            }
            Self::Ping { .. } | Self::Pong { .. } => Ok(()),
        }
    }

    /// Clones this borrowed raw envelope into an owned [`RawEnvelope`] backed by `Box<RawValue>`.
    #[must_use]
    pub fn to_owned_raw(&self) -> RawEnvelope {
        match self {
            Self::Req { id, method, params } => RawEnvelope::Req {
                id: *id,
                method: method.as_ref().to_owned(),
                params: (*params).to_owned(),
            },
            Self::ResOk { id, result } => RawEnvelope::ResOk {
                id: *id,
                result: (*result).to_owned(),
            },
            Self::ResErr { id, error } => RawEnvelope::ResErr {
                id: *id,
                error: (*error).to_owned(),
            },
            Self::Notify {
                method,
                seq,
                ts_ms,
                params,
            } => RawEnvelope::Notify {
                method: method.as_ref().to_owned(),
                seq: *seq,
                ts_ms: *ts_ms,
                params: (*params).to_owned(),
            },
            Self::Ping { ts_ms } => RawEnvelope::Ping { ts_ms: *ts_ms },
            Self::Pong { ts_ms } => RawEnvelope::Pong { ts_ms: *ts_ms },
        }
    }
}

impl Serialize for BorrowedRawEnvelope<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Req { id, method, params } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "req")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("method", method.as_ref())?;
                map.serialize_entry("params", *params)?;
                map.end()
            }
            Self::ResOk { id, result } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "res")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("ok", &true)?;
                map.serialize_entry("result", *result)?;
                map.end()
            }
            Self::ResErr { id, error } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "res")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("ok", &false)?;
                map.serialize_entry("error", *error)?;
                map.end()
            }
            Self::Notify {
                method,
                seq,
                ts_ms,
                params,
            } => {
                let count = 3 + usize::from(seq.is_some()) + usize::from(ts_ms.is_some());
                let mut map = serializer.serialize_map(Some(count))?;
                map.serialize_entry("type", "notify")?;
                map.serialize_entry("method", method.as_ref())?;
                if let Some(seq_val) = seq {
                    map.serialize_entry("seq", seq_val)?;
                }
                if let Some(ts_val) = ts_ms {
                    map.serialize_entry("ts_ms", ts_val)?;
                }
                map.serialize_entry("params", *params)?;
                map.end()
            }
            Self::Ping { ts_ms } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "ping")?;
                map.serialize_entry("ts_ms", ts_ms)?;
                map.end()
            }
            Self::Pong { ts_ms } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "pong")?;
                map.serialize_entry("ts_ms", ts_ms)?;
                map.end()
            }
        }
    }
}

struct BorrowedRawEnvelopeVisitor;

impl<'de> Visitor<'de> for BorrowedRawEnvelopeVisitor {
    type Value = BorrowedRawEnvelope<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a valid owo-ctl wire envelope JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut kind: Option<Cow<'de, str>> = None;
        let mut id: Option<u64> = None;
        let mut ok: Option<bool> = None;
        let mut method: Option<Cow<'de, str>> = None;
        let mut seq: Option<Option<u64>> = None;
        let mut ts_ms: Option<Option<u64>> = None;
        let mut params: Option<&'de RawValue> = None;
        let mut result: Option<&'de RawValue> = None;
        let mut error: Option<&'de RawValue> = None;

        while let Some(BorrowedCowStr(key)) = map.next_key::<BorrowedCowStr<'de>>()? {
            match key.as_ref() {
                "type" => {
                    if kind.is_some() {
                        return Err(de::Error::duplicate_field("type"));
                    }
                    kind = Some(map.next_value::<BorrowedCowStr<'de>>()?.0);
                }
                "id" => {
                    if id.is_some() {
                        return Err(de::Error::duplicate_field("id"));
                    }
                    id = Some(map.next_value()?);
                }
                "ok" => {
                    if ok.is_some() {
                        return Err(de::Error::duplicate_field("ok"));
                    }
                    ok = Some(map.next_value()?);
                }
                "method" => {
                    if method.is_some() {
                        return Err(de::Error::duplicate_field("method"));
                    }
                    method = Some(map.next_value::<BorrowedCowStr<'de>>()?.0);
                }
                "seq" => {
                    if seq.is_some() {
                        return Err(de::Error::duplicate_field("seq"));
                    }
                    seq = Some(map.next_value()?);
                }
                "ts_ms" => {
                    if ts_ms.is_some() {
                        return Err(de::Error::duplicate_field("ts_ms"));
                    }
                    ts_ms = Some(map.next_value()?);
                }
                "params" => {
                    if params.is_some() {
                        return Err(de::Error::duplicate_field("params"));
                    }
                    params = Some(map.next_value()?);
                }
                "result" => {
                    if result.is_some() {
                        return Err(de::Error::duplicate_field("result"));
                    }
                    result = Some(map.next_value()?);
                }
                "error" => {
                    if error.is_some() {
                        return Err(de::Error::duplicate_field("error"));
                    }
                    error = Some(map.next_value()?);
                }
                other => {
                    return Err(de::Error::custom(format!(
                        "unknown field '{other}' in wire envelope"
                    )));
                }
            }
        }

        let Some(kind_str) = kind else {
            return Err(de::Error::missing_field("type"));
        };

        let env = match kind_str.as_ref() {
            "req" => {
                if ok.is_some()
                    || seq.is_some()
                    || ts_ms.is_some()
                    || result.is_some()
                    || error.is_some()
                {
                    return Err(de::Error::custom("unexpected field in req envelope"));
                }
                BorrowedRawEnvelope::Req {
                    id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    method: method.ok_or_else(|| de::Error::missing_field("method"))?,
                    params: params.ok_or_else(|| de::Error::missing_field("params"))?,
                }
            }
            "res" => {
                if method.is_some() || seq.is_some() || ts_ms.is_some() || params.is_some() {
                    return Err(de::Error::custom("unexpected field in res envelope"));
                }
                let req_id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                match ok {
                    Some(true) => {
                        if error.is_some() {
                            return Err(de::Error::custom(
                                "res envelope with ok=true cannot carry error",
                            ));
                        }
                        BorrowedRawEnvelope::ResOk {
                            id: req_id,
                            result: result.ok_or_else(|| de::Error::missing_field("result"))?,
                        }
                    }
                    Some(false) => {
                        if result.is_some() {
                            return Err(de::Error::custom(
                                "res envelope with ok=false cannot carry result",
                            ));
                        }
                        BorrowedRawEnvelope::ResErr {
                            id: req_id,
                            error: error.ok_or_else(|| de::Error::missing_field("error"))?,
                        }
                    }
                    None => return Err(de::Error::missing_field("ok")),
                }
            }
            "notify" => {
                if id.is_some() || ok.is_some() || result.is_some() || error.is_some() {
                    return Err(de::Error::custom("unexpected field in notify envelope"));
                }
                BorrowedRawEnvelope::Notify {
                    method: method.ok_or_else(|| de::Error::missing_field("method"))?,
                    seq: seq.flatten(),
                    ts_ms: ts_ms.flatten(),
                    params: params.ok_or_else(|| de::Error::missing_field("params"))?,
                }
            }
            kind @ ("ping" | "pong") => {
                if id.is_some()
                    || ok.is_some()
                    || method.is_some()
                    || seq.is_some()
                    || params.is_some()
                    || result.is_some()
                    || error.is_some()
                {
                    return Err(de::Error::custom(format!(
                        "unexpected field in {kind} envelope"
                    )));
                }
                let Some(Some(ts)) = ts_ms else {
                    return Err(de::Error::missing_field("ts_ms"));
                };
                if kind == "ping" {
                    BorrowedRawEnvelope::Ping { ts_ms: ts }
                } else {
                    BorrowedRawEnvelope::Pong { ts_ms: ts }
                }
            }
            other => {
                return Err(de::Error::custom(format!(
                    "unknown envelope type '{other}'"
                )));
            }
        };

        env.validate().map_err(de::Error::custom)?;
        Ok(env)
    }
}

impl<'de> Deserialize<'de> for BorrowedRawEnvelope<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(BorrowedRawEnvelopeVisitor)
    }
}

/// Owned zero-parse control-plane envelope storing `params`/`result`/`error` as `Box<RawValue>`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RawEnvelope {
    Req {
        id: u64,
        method: String,
        params: Box<RawValue>,
    },
    ResOk {
        id: u64,
        result: Box<RawValue>,
    },
    ResErr {
        id: u64,
        error: Box<RawValue>,
    },
    Notify {
        method: String,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        params: Box<RawValue>,
    },
    Ping {
        ts_ms: u64,
    },
    Pong {
        ts_ms: u64,
    },
}

impl RawEnvelope {
    /// Borrows this owned envelope as a [`BorrowedRawEnvelope`] without cloning raw JSON payloads.
    #[must_use]
    pub fn as_borrowed(&self) -> BorrowedRawEnvelope<'_> {
        match self {
            Self::Req { id, method, params } => BorrowedRawEnvelope::Req {
                id: *id,
                method: Cow::Borrowed(method.as_str()),
                params: params.as_ref(),
            },
            Self::ResOk { id, result } => BorrowedRawEnvelope::ResOk {
                id: *id,
                result: result.as_ref(),
            },
            Self::ResErr { id, error } => BorrowedRawEnvelope::ResErr {
                id: *id,
                error: error.as_ref(),
            },
            Self::Notify {
                method,
                seq,
                ts_ms,
                params,
            } => BorrowedRawEnvelope::Notify {
                method: Cow::Borrowed(method.as_str()),
                seq: *seq,
                ts_ms: *ts_ms,
                params: params.as_ref(),
            },
            Self::Ping { ts_ms } => BorrowedRawEnvelope::Ping { ts_ms: *ts_ms },
            Self::Pong { ts_ms } => BorrowedRawEnvelope::Pong { ts_ms: *ts_ms },
        }
    }

    /// Validates envelope structural invariants.
    pub fn validate(&self) -> Result<(), CtlError> {
        self.as_borrowed().validate()
    }
}

impl Serialize for RawEnvelope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_borrowed().serialize(serializer)
    }
}

/// Multiplexed `owo-ctl` v2 wire frame: JSON control [`Envelope`] (`bit 31 = 0`) or binary
/// [`InbandFrame`] (`bit 31 = 1`). Reserved `bit 30` fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireFrame {
    Control(Envelope),
    Inband(InbandFrame),
}

/// Multiplexed zero-parse `owo-ctl` v2 wire frame: [`RawEnvelope`] (`bit 31 = 0`) or binary
/// [`InbandFrame`] (`bit 31 = 1`). Reserved `bit 30` fails closed.
#[derive(Debug, Clone)]
pub enum RawWireFrame {
    Control(RawEnvelope),
    Inband(InbandFrame),
}

/// Iterative O(n) JSON nesting depth check over raw UTF-8 bytes before invoking `serde_json`.
///
/// Counts `{` and `[` outside JSON string literals (respecting `\"` and `\\` escapes) and
/// fails closed with [`CtlError::JsonDepthExceeded`] if nesting exceeds `max_depth`.
pub fn check_json_depth(raw: &[u8], max_depth: usize) -> Result<(), CtlError> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;

    for &byte in raw {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    return Err(CtlError::JsonDepthExceeded { max_depth });
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Validates a 4-byte `u32 BE` JSON control-plane frame header before allocating payload storage.
///
/// Checks the `max_frame_bytes` cap first (preserving `FRAME_TOO_LARGE` on legacy NDJSON
/// crosstalk starting with `0x7B`), then fails closed on reserved CBOR `bit 30`
/// (`CBOR_RESERVED_BIT`), unexpected `bit 31` inband frames, and zero-length frames.
pub fn validate_frame_len(declared_len: u32, max_frame_bytes: usize) -> Result<usize, CtlError> {
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    let masked_len = (declared_len & FRAME_LEN_MASK) as usize;
    if masked_len > cap {
        return Err(CtlError::FrameTooLarge {
            len: declared_len as usize,
            max: cap,
        });
    }
    if (declared_len & CBOR_RESERVED_BIT) != 0 {
        return Err(CtlError::InvalidFrame(
            "reserved CBOR frame header bit 30 is set".into(),
        ));
    }
    if (declared_len & INBAND_FRAME_BIT) != 0 {
        return Err(CtlError::InvalidFrame(
            "unexpected inband binary frame (bit 31 = 1) on JSON control decoder".into(),
        ));
    }
    if masked_len == 0 {
        return Err(CtlError::InvalidFrame(
            "zero-length frame is forbidden".into(),
        ));
    }
    Ok(masked_len)
}

/// Parses a multiplexed wire header while preserving `FrameTooLarge` on legacy NDJSON crosstalk
/// (`0x7B...`, where `masked_len > cap`) and rejecting reserved CBOR `bit 30` with `InvalidFrame`.
fn parse_multiplexed_header(
    header_word: u32,
    max_frame_bytes: usize,
) -> Result<FrameHeaderKind, CtlError> {
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    let masked_len = (header_word & FRAME_LEN_MASK) as usize;
    if masked_len > cap {
        return Err(CtlError::FrameTooLarge {
            len: header_word as usize,
            max: cap,
        });
    }
    parse_wire_header(header_word, cap)
}

fn frame_json_bytes(payload: Vec<u8>, max_frame_bytes: usize) -> Result<Vec<u8>, CtlError> {
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    if payload.is_empty() {
        return Err(CtlError::InvalidFrame(
            "serialized envelope cannot be empty".into(),
        ));
    }
    if payload.len() > cap {
        return Err(CtlError::FrameTooLarge {
            len: payload.len(),
            max: cap,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| CtlError::FrameTooLarge {
        len: payload.len(),
        max: cap,
    })?;

    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&len_u32.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Encodes an [`Envelope`] into a compact `u32 BE` length-prefixed UTF-8 JSON frame.
pub fn encode_frame(envelope: &Envelope, max_frame_bytes: usize) -> Result<Vec<u8>, CtlError> {
    envelope.validate()?;
    let payload = serde_json::to_vec(envelope)
        .map_err(|err| CtlError::InvalidFrame(format!("failed to serialize envelope: {err}")))?;
    frame_json_bytes(payload, max_frame_bytes)
}

/// Encodes a borrowed zero-parse [`BorrowedRawEnvelope`] into a `u32 BE` UTF-8 JSON frame.
pub fn encode_borrowed_raw_frame(
    envelope: &BorrowedRawEnvelope<'_>,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, CtlError> {
    envelope.validate()?;
    let payload = serde_json::to_vec(envelope).map_err(|err| {
        CtlError::InvalidFrame(format!("failed to serialize raw envelope: {err}"))
    })?;
    frame_json_bytes(payload, max_frame_bytes)
}

/// Encodes an owned zero-parse [`RawEnvelope`] into a `u32 BE` UTF-8 JSON frame.
pub fn encode_raw_frame(
    envelope: &RawEnvelope,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, CtlError> {
    encode_borrowed_raw_frame(&envelope.as_borrowed(), max_frame_bytes)
}

/// Encodes a multiplexed [`WireFrame`] (`Control` JSON or `bit 31` `Inband` binary).
pub fn encode_wire_frame(frame: &WireFrame, max_frame_bytes: usize) -> Result<Vec<u8>, CtlError> {
    match frame {
        WireFrame::Control(env) => encode_frame(env, max_frame_bytes),
        WireFrame::Inband(inband) => {
            encode_inband_frame(inband.stream_id, &inband.payload, max_frame_bytes)
        }
    }
}

fn precheck_json_payload(payload: &[u8]) -> Result<&str, CtlError> {
    if payload.is_empty() {
        return Err(CtlError::InvalidFrame(
            "zero-length payload is forbidden".into(),
        ));
    }
    if matches!(payload.last(), Some(b'\n' | b'\r')) {
        return Err(CtlError::InvalidFrame(
            "trailing CR/LF is forbidden on wire frames".into(),
        ));
    }
    let text = std::str::from_utf8(payload)
        .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
    check_json_depth(payload, MAX_JSON_DEPTH)?;
    Ok(text)
}

/// Decodes a validated payload slice (without the 4-byte length prefix) into an [`Envelope`].
pub fn decode_payload(payload: &[u8]) -> Result<Envelope, CtlError> {
    let text = precheck_json_payload(payload)?;
    serde_json::from_str::<Envelope>(text)
        .map_err(|err| CtlError::InvalidFrame(format!("malformed or invalid envelope JSON: {err}")))
}

/// Zero-parse decodes a validated JSON payload slice into a [`BorrowedRawEnvelope`] borrowing
/// `params`/`result`/`error` directly from `payload` via `&RawValue`.
pub fn decode_borrowed_raw_payload(payload: &[u8]) -> Result<BorrowedRawEnvelope<'_>, CtlError> {
    let text = precheck_json_payload(payload)?;
    serde_json::from_str::<BorrowedRawEnvelope<'_>>(text).map_err(|err| {
        CtlError::InvalidFrame(format!("malformed or invalid raw envelope JSON: {err}"))
    })
}

/// Zero-parse decodes a validated JSON payload slice into an owned [`RawEnvelope`] (`Box<RawValue>`).
pub fn decode_raw_payload(payload: &[u8]) -> Result<RawEnvelope, CtlError> {
    decode_borrowed_raw_payload(payload).map(|borrowed| borrowed.to_owned_raw())
}

fn decode_inband_body(body: &[u8]) -> Result<InbandFrame, CtlError> {
    if body.len() < INBAND_STREAM_ID_LEN {
        return Err(CtlError::InvalidFrame(format!(
            "inband frame body ({} B) shorter than 4-byte stream_id",
            body.len()
        )));
    }
    let stream_id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    Ok(InbandFrame {
        stream_id,
        payload: body[INBAND_STREAM_ID_LEN..].to_vec(),
    })
}

fn split_json_frame(frame_bytes: &[u8], max_frame_bytes: usize) -> Result<&[u8], CtlError> {
    if frame_bytes.len() < FRAME_HEADER_LEN {
        return Err(CtlError::InvalidFrame(format!(
            "frame shorter than 4-byte length prefix ({} B)",
            frame_bytes.len()
        )));
    }
    let word = u32::from_be_bytes([
        frame_bytes[0],
        frame_bytes[1],
        frame_bytes[2],
        frame_bytes[3],
    ]);
    let declared_len = validate_frame_len(word, max_frame_bytes)?;
    let payload = &frame_bytes[FRAME_HEADER_LEN..];
    if payload.len() != declared_len {
        return Err(CtlError::InvalidFrame(format!(
            "declared length {declared_len} does not match payload length {}",
            payload.len()
        )));
    }
    Ok(payload)
}

fn decode_wire_frame_with<T, FJ, FI>(
    frame_bytes: &[u8],
    max_frame_bytes: usize,
    decode_json: FJ,
    decode_inband: FI,
) -> Result<T, CtlError>
where
    FJ: FnOnce(&[u8]) -> Result<T, CtlError>,
    FI: FnOnce(&[u8]) -> Result<T, CtlError>,
{
    if frame_bytes.len() < FRAME_HEADER_LEN {
        return Err(CtlError::InvalidFrame(format!(
            "frame shorter than 4-byte header ({} B)",
            frame_bytes.len()
        )));
    }
    let word = u32::from_be_bytes([
        frame_bytes[0],
        frame_bytes[1],
        frame_bytes[2],
        frame_bytes[3],
    ]);
    let kind = parse_multiplexed_header(word, max_frame_bytes)?;
    let body = &frame_bytes[FRAME_HEADER_LEN..];
    match kind {
        FrameHeaderKind::Json { payload_len } => {
            if body.len() != payload_len {
                return Err(CtlError::InvalidFrame(format!(
                    "declared length {payload_len} does not match payload length {}",
                    body.len()
                )));
            }
            decode_json(body)
        }
        FrameHeaderKind::Inband { payload_len } => {
            if body.len() != payload_len {
                return Err(CtlError::InvalidFrame(format!(
                    "declared inband length {payload_len} does not match body length {}",
                    body.len()
                )));
            }
            decode_inband(body)
        }
    }
}

/// Decodes a complete single `u32 BE` length-prefixed JSON control frame (rejecting bit 30,
/// bit 31 inband frames, truncated payloads, or trailing bytes).
pub fn decode_frame(frame_bytes: &[u8], max_frame_bytes: usize) -> Result<Envelope, CtlError> {
    decode_payload(split_json_frame(frame_bytes, max_frame_bytes)?)
}

/// Decodes a complete single `u32 BE` length-prefixed JSON frame into a zero-parse [`RawEnvelope`].
pub fn decode_raw_frame(
    frame_bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<RawEnvelope, CtlError> {
    decode_raw_payload(split_json_frame(frame_bytes, max_frame_bytes)?)
}

/// Decodes a complete multiplexed `owo-ctl` v2 wire frame (dispatching `bit 31` inband frames
/// and failing closed on reserved `bit 30`).
pub fn decode_wire_frame(
    frame_bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<WireFrame, CtlError> {
    decode_wire_frame_with(
        frame_bytes,
        max_frame_bytes,
        |b| decode_payload(b).map(WireFrame::Control),
        |b| decode_inband_body(b).map(WireFrame::Inband),
    )
}

/// Decodes a complete multiplexed `owo-ctl` v2 wire frame using zero-parse [`RawEnvelope`] for
/// JSON control frames and [`InbandFrame`] for `bit 31` binary frames.
pub fn decode_raw_wire_frame(
    frame_bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<RawWireFrame, CtlError> {
    decode_wire_frame_with(
        frame_bytes,
        max_frame_bytes,
        |b| decode_raw_payload(b).map(RawWireFrame::Control),
        |b| decode_inband_body(b).map(RawWireFrame::Inband),
    )
}

/// Incremental sans-IO frame decoder for non-blocking `kqueue` / `poll(2)` loops.
///
/// Validates the 4-byte `u32 BE` header immediately before buffering a full payload, failing
/// closed on reserved `bit 30` CBOR frames, zero-length frames, short inband frames, or
/// oversized frames, and poisoning the decoder on any framing error.
#[derive(Debug)]
pub struct FrameDecoder {
    max_frame_bytes: usize,
    buf: Vec<u8>,
    poisoned: bool,
}

impl FrameDecoder {
    /// Creates a new incremental decoder capped at `max_frame_bytes.min(MAX_FRAME_BYTES)`.
    #[must_use]
    pub fn new(max_frame_bytes: usize) -> Self {
        Self {
            max_frame_bytes: max_frame_bytes.min(MAX_FRAME_BYTES),
            buf: Vec::new(),
            poisoned: false,
        }
    }

    /// Updates the negotiated maximum frame size (never exceeding `MAX_FRAME_BYTES`).
    pub fn set_max_frame_bytes(&mut self, max_frame_bytes: usize) {
        self.max_frame_bytes = max_frame_bytes.min(MAX_FRAME_BYTES);
    }

    /// Returns the number of currently buffered undecoded bytes.
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Appends newly read bytes into the internal buffer while enforcing pre-allocation header
    /// validation (including fail-closed `bit 30` CBOR rejection).
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), CtlError> {
        if self.poisoned {
            return Err(CtlError::InvalidFrame(
                "decoder is poisoned after prior framing error".into(),
            ));
        }
        // Fail closed before buffering arbitrarily large chunks.
        let hard_cap = FRAME_HEADER_LEN
            .saturating_add(self.max_frame_bytes)
            .saturating_mul(2);
        let new_len = self.buf.len().saturating_add(chunk.len());
        if self.buf.len() < FRAME_HEADER_LEN && new_len >= FRAME_HEADER_LEN {
            let mut hdr = [0u8; FRAME_HEADER_LEN];
            let have = self.buf.len();
            hdr[..have].copy_from_slice(&self.buf);
            let need = FRAME_HEADER_LEN - have;
            hdr[have..].copy_from_slice(&chunk[..need]);
            if let Err(err) =
                parse_multiplexed_header(u32::from_be_bytes(hdr), self.max_frame_bytes)
            {
                self.poisoned = true;
                self.buf.clear();
                return Err(err);
            }
        }
        if new_len > hard_cap {
            self.poisoned = true;
            self.buf.clear();
            return Err(CtlError::FrameTooLarge {
                len: new_len,
                max: hard_cap,
            });
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    /// Attempts to decode the next complete JSON control [`Envelope`] from the buffer.
    ///
    /// Fails closed immediately on header inspection (and poisons the decoder) if a `bit 31`
    /// `inband` binary frame arrives on a JSON-only loop; use [`Self::next_wire_frame`] or
    /// [`Self::next_raw_wire_frame`] for multiplexed streams.
    pub fn next_frame(&mut self) -> Result<Option<Envelope>, CtlError> {
        if self.poisoned {
            return Err(CtlError::InvalidFrame(
                "decoder is poisoned after prior framing error".into(),
            ));
        }
        if self.buf.len() >= FRAME_HEADER_LEN {
            let word = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            if (word & INBAND_FRAME_BIT) != 0 {
                self.poisoned = true;
                self.buf.clear();
                return Err(CtlError::InvalidFrame(
                    "unexpected inband binary frame (bit 31 = 1) on JSON control decoder".into(),
                ));
            }
        }
        match self.next_wire_frame()? {
            None => Ok(None),
            Some(WireFrame::Control(env)) => Ok(Some(env)),
            Some(WireFrame::Inband(_)) => {
                self.poisoned = true;
                self.buf.clear();
                Err(CtlError::InvalidFrame(
                    "unexpected inband binary frame (bit 31 = 1) on JSON control decoder".into(),
                ))
            }
        }
    }

    /// Attempts to decode the next complete multiplexed [`WireFrame`] (`Control` or `Inband`).
    ///
    /// Returns `Ok(None)` when more bytes are needed.
    pub fn next_wire_frame(&mut self) -> Result<Option<WireFrame>, CtlError> {
        self.decode_next_with(
            |body| decode_payload(body).map(WireFrame::Control),
            |body| decode_inband_body(body).map(WireFrame::Inband),
        )
    }

    /// Attempts to decode the next complete multiplexed zero-parse [`RawWireFrame`]
    /// (`RawEnvelope` with `Box<RawValue>` or `InbandFrame`).
    pub fn next_raw_wire_frame(&mut self) -> Result<Option<RawWireFrame>, CtlError> {
        self.decode_next_with(
            |body| decode_raw_payload(body).map(RawWireFrame::Control),
            |body| decode_inband_body(body).map(RawWireFrame::Inband),
        )
    }

    fn decode_next_with<T, FJ, FI>(
        &mut self,
        decode_json: FJ,
        decode_inband: FI,
    ) -> Result<Option<T>, CtlError>
    where
        FJ: FnOnce(&[u8]) -> Result<T, CtlError>,
        FI: FnOnce(&[u8]) -> Result<T, CtlError>,
    {
        if self.poisoned {
            return Err(CtlError::InvalidFrame(
                "decoder is poisoned after prior framing error".into(),
            ));
        }
        if self.buf.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }
        let hdr = [self.buf[0], self.buf[1], self.buf[2], self.buf[3]];
        let kind = match parse_multiplexed_header(u32::from_be_bytes(hdr), self.max_frame_bytes) {
            Ok(kind) => kind,
            Err(err) => {
                self.poisoned = true;
                self.buf.clear();
                return Err(err);
            }
        };
        let payload_len = match kind {
            FrameHeaderKind::Json { payload_len } | FrameHeaderKind::Inband { payload_len } => {
                payload_len
            }
        };
        let total = FRAME_HEADER_LEN.saturating_add(payload_len);
        if self.buf.len() < total {
            return Ok(None);
        }
        let res = match kind {
            FrameHeaderKind::Json { .. } => decode_json(&self.buf[FRAME_HEADER_LEN..total]),
            FrameHeaderKind::Inband { .. } => decode_inband(&self.buf[FRAME_HEADER_LEN..total]),
        };
        self.buf.drain(..total);
        if res.is_err() {
            self.poisoned = true;
            self.buf.clear();
        }
        res.map(Some)
    }
}

fn read_json_payload<R: Read>(reader: &mut R, max_frame_bytes: usize) -> Result<Vec<u8>, CtlError> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    read_exact_frame(reader, &mut header, "frame header", true)?;
    let len = validate_frame_len(u32::from_be_bytes(header), max_frame_bytes)?;
    let mut payload = vec![0u8; len];
    read_exact_frame(reader, &mut payload, "frame payload", false)?;
    Ok(payload)
}

fn read_wire_frame_with<R: Read, T, FJ, FI>(
    reader: &mut R,
    max_frame_bytes: usize,
    decode_json: FJ,
    decode_inband: FI,
) -> Result<T, CtlError>
where
    FJ: FnOnce(&[u8]) -> Result<T, CtlError>,
    FI: FnOnce(&[u8]) -> Result<T, CtlError>,
{
    let mut header = [0u8; FRAME_HEADER_LEN];
    read_exact_frame(reader, &mut header, "wire frame header", true)?;
    let kind = parse_multiplexed_header(u32::from_be_bytes(header), max_frame_bytes)?;
    match kind {
        FrameHeaderKind::Json { payload_len } => {
            let mut payload = vec![0u8; payload_len];
            read_exact_frame(reader, &mut payload, "frame payload", false)?;
            decode_json(&payload)
        }
        FrameHeaderKind::Inband { payload_len } => {
            let mut body = vec![0u8; payload_len];
            read_exact_frame(reader, &mut body, "inband payload", false)?;
            decode_inband(&body)
        }
    }
}

/// Synchronously reads one JSON control frame from `reader`, checking the 4-byte length prefix
/// (and rejecting `bit 30` / `bit 31`) before allocating the payload buffer.
pub fn read_frame<R: Read>(reader: &mut R, max_frame_bytes: usize) -> Result<Envelope, CtlError> {
    decode_payload(&read_json_payload(reader, max_frame_bytes)?)
}

/// Synchronously reads one zero-parse JSON control frame (`RawEnvelope` with `Box<RawValue>`).
pub fn read_raw_frame<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<RawEnvelope, CtlError> {
    decode_raw_payload(&read_json_payload(reader, max_frame_bytes)?)
}

/// Synchronously reads one multiplexed `owo-ctl` v2 wire frame (`Control` or `bit 31` `Inband`),
/// failing closed on reserved `bit 30` before allocating the payload buffer.
pub fn read_wire_frame<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<WireFrame, CtlError> {
    read_wire_frame_with(
        reader,
        max_frame_bytes,
        |b| decode_payload(b).map(WireFrame::Control),
        |b| decode_inband_body(b).map(WireFrame::Inband),
    )
}

/// Synchronously reads one multiplexed zero-parse `owo-ctl` v2 wire frame (`RawEnvelope` or
/// `bit 31` `Inband`), failing closed on reserved `bit 30` before allocating.
pub fn read_raw_wire_frame<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<RawWireFrame, CtlError> {
    read_wire_frame_with(
        reader,
        max_frame_bytes,
        |b| decode_raw_payload(b).map(RawWireFrame::Control),
        |b| decode_inband_body(b).map(RawWireFrame::Inband),
    )
}

/// Synchronously encodes and writes one JSON control frame to `writer`, then flushes.
pub fn write_frame<W: Write>(
    writer: &mut W,
    envelope: &Envelope,
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    let bytes = encode_frame(envelope, max_frame_bytes)?;
    write_all_and_flush(writer, &bytes, "write_frame", "flush_frame")
}

/// Synchronously encodes and writes one zero-parse [`RawEnvelope`] frame to `writer`, then flushes.
pub fn write_raw_frame<W: Write>(
    writer: &mut W,
    envelope: &RawEnvelope,
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    let bytes = encode_raw_frame(envelope, max_frame_bytes)?;
    write_all_and_flush(writer, &bytes, "write_raw_frame", "flush_raw_frame")
}

/// Synchronously encodes and writes one multiplexed [`WireFrame`] to `writer`, then flushes.
pub fn write_wire_frame<W: Write>(
    writer: &mut W,
    frame: &WireFrame,
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    let bytes = encode_wire_frame(frame, max_frame_bytes)?;
    write_all_and_flush(writer, &bytes, "write_wire_frame", "flush_wire_frame")
}

fn write_all_and_flush<W: Write>(
    writer: &mut W,
    bytes: &[u8],
    write_ctx: &str,
    flush_ctx: &str,
) -> Result<(), CtlError> {
    writer
        .write_all(bytes)
        .map_err(|err| CtlError::io(write_ctx, err))?;
    writer
        .flush()
        .map_err(|err| CtlError::io(flush_ctx, err))?;
    Ok(())
}

pub(crate) fn read_exact_frame<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    what: &str,
    allow_clean_eof: bool,
) -> Result<(), CtlError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                if allow_clean_eof && filled == 0 {
                    return Err(CtlError::io(
                        format!("read {what}"),
                        std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "peer closed connection",
                        ),
                    ));
                }
                return Err(CtlError::InvalidFrame(format!(
                    "unexpected EOF while reading {what} ({filled}/{} bytes)",
                    buf.len()
                )));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(CtlError::Timeout(format!(
                    "timed out reading {what}: {err}"
                )));
            }
            Err(err) => return Err(CtlError::io(format!("read {what}"), err)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod eof_tests {
    use super::*;
    use std::io::Cursor;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn clean_zero_byte_header_eof_is_peer_closed_not_invalid_frame() -> TestResult {
        let mut empty = Cursor::new(Vec::<u8>::new());
        let Err(err) = read_frame(&mut empty, crate::MAX_FRAME_BYTES) else {
            return Err("empty reader must fail".into());
        };
        assert!(err.is_peer_closed(), "expected is_peer_closed, got {err:?}");
        assert!(matches!(
            err,
            CtlError::Io { ref source, .. } if source.kind() == std::io::ErrorKind::UnexpectedEof
        ));

        let mut empty_wire = Cursor::new(Vec::<u8>::new());
        let Err(wire_err) = read_wire_frame(&mut empty_wire, crate::MAX_FRAME_BYTES) else {
            return Err("empty wire reader must fail".into());
        };
        assert!(wire_err.is_peer_closed());
        Ok(())
    }

    #[test]
    fn partial_header_or_truncated_payload_remains_invalid_frame() -> TestResult {
        let mut partial_hdr = Cursor::new(vec![0u8, 0u8]);
        let Err(err) = read_frame(&mut partial_hdr, crate::MAX_FRAME_BYTES) else {
            return Err("partial header must fail".into());
        };
        assert!(!err.is_peer_closed());
        assert!(matches!(err, CtlError::InvalidFrame(_)));

        // Valid 4-byte header claiming 16 bytes, followed by 0 payload bytes -> truncated frame.
        let mut empty_payload = Cursor::new(16u32.to_be_bytes().to_vec());
        let Err(payload_err) = read_frame(&mut empty_payload, crate::MAX_FRAME_BYTES) else {
            return Err("truncated payload must fail".into());
        };
        assert!(!payload_err.is_peer_closed());
        assert!(matches!(payload_err, CtlError::InvalidFrame(_)));
        Ok(())
    }
}
