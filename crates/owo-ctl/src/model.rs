//! Typed `owo-ctl` v2 wire envelopes, protocol message models, shared DTOs, and boundary validators.

use std::collections::HashSet;

use serde::de::{self, Deserializer};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{CtlError, ErrorCode, ErrorObject, is_valid_approval_id};
use crate::peer::PeerCodeSigningIdentity;
use crate::stream::{MAX_SHM_BYTES, SHM_HEADER_BYTES, StreamFdKind, StreamTransport};
use crate::version::{
    ProtocolCompat, ProtocolTransport, ProtocolVersion, is_valid_semver_or_legacy,
};
use crate::{MAX_EVENT_PAYLOAD_BYTES, MAX_FRAME_BYTES, MAX_STATE_PAYLOAD_BYTES, PROTOCOL_NAME};

/// Generates forward-tolerant `Serialize` / `Deserialize` impls and a `validate()` method for an
/// open string enum carrying an `Unknown(String)` catch-all variant. Empty, oversized (`> 64` B),
/// control-byte, and non-string JSON tokens fail closed.
macro_rules! open_str_enum {
    ($ty:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        impl $ty {
            /// Returns the canonical wire string representation.
            #[must_use]
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)+
                    Self::Unknown(raw) => raw.as_str(),
                }
            }

            /// Validates that `Unknown(String)` values are non-empty, `<= 64` bytes, and contain
            /// no ASCII control characters.
            pub fn validate(&self) -> Result<(), CtlError> {
                if let Self::Unknown(raw) = self {
                    if raw.is_empty() || raw.len() > 64 {
                        return Err(CtlError::InvalidParams(format!(
                            "unknown {} value length must be 1..=64 bytes",
                            stringify!($ty)
                        )));
                    }
                    if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
                        return Err(CtlError::InvalidParams(format!(
                            "unknown {} value must not contain control bytes",
                            stringify!($ty)
                        )));
                    }
                }
                Ok(())
            }
        }

        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                let parsed = match raw.as_str() {
                    $($wire => Self::$variant,)+
                    _ => Self::Unknown(raw),
                };
                parsed.validate().map_err(de::Error::custom)?;
                Ok(parsed)
            }
        }
    };
}

/// Minimum allowed `max_frame_bytes` during `hello` negotiation.
pub const MIN_NEGOTIATED_FRAME_BYTES: u32 = 4_096;

/// Canonical feature name gating POSIX `SCM_RIGHTS` FD passing to direct local sockets only.
pub const FEATURE_SCM_RIGHTS: &str = "scm_rights";

/// Canonical feature name advertising MSB `bit 31` `inband` binary stream framing.
pub const FEATURE_INBAND_STREAMS: &str = "inband_streams";

/// Canonical feature name advertising `stream.credit` backpressure notifications.
pub const FEATURE_STREAM_CREDIT: &str = "stream_credit";

/// Control-plane notification method granting additional inbound bytes on an `inband` stream.
pub const METHOD_STREAM_CREDIT: &str = "stream.credit";

/// Control-plane notification method closing an active stream and releasing its slot/credits.
pub const METHOD_STREAM_CLOSE: &str = "stream.close";

/// Hard upper bound on any single stream's credit window (`4 MiB`).
pub const MAX_CREDIT_WINDOW_BYTES: u64 = 4 * 1024 * 1024;

/// Canonical feature name advertising idempotent `rpc.cancel` support.
pub const FEATURE_RPC_CANCEL: &str = "rpc_cancel";

/// Canonical feature name advertising support for kernel-stamped caller identity fields
/// (`caller_pid`, `caller_role`, `caller_service_id`) on forwarded `service.call` requests.
pub const FEATURE_CALLER_IDENTITY: &str = "caller_identity";

/// Maximum `service.call` `call_stack` depth (Red-Team Invariant #1).
pub const MAX_CALL_STACK_DEPTH: usize = 8;

/// Maximum peering relay `hop_count` on notifications (Red-Team Invariant #6).
pub const MAX_NOTIFICATION_HOP_COUNT: u8 = 1;

/// Maximum concurrent connections per `service_id` (Red-Team Invariant #9).
pub const MAX_CONNS_PER_SERVICE: usize = 4;

/// Maximum retained `StateTable` keys per `service_id` (Red-Team Invariant #9).
pub const MAX_STATE_KEYS_PER_SERVICE: usize = 256;

/// Reserved `host_id` referring to the local machine (`CHARTER.md` §10.4).
pub const RESERVED_HOST_LOCAL: &str = "local";

/// Reserved `host_id` referring to all connected hosts (`CHARTER.md` §10.4).
pub const RESERVED_HOST_ALL: &str = "all";

/// Validates `^[a-z0-9][a-z0-9-]{0,31}$` (bans `_` to prevent MCP `owo_<service>_<action>`
/// namespace collisions per `CHARTER.md` §10.1 and `owo-component.schema.json`).
#[must_use]
pub fn is_valid_service_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validates a host identifier slug (`^[a-z0-9][a-z0-9-]{0,31}$`).
#[must_use]
pub fn is_valid_host_id(s: &str) -> bool {
    is_valid_service_id(s)
}

/// Returns `true` when `s` is a reserved `host_id` (`"local"` or `"all"`).
#[must_use]
pub fn is_reserved_host_id(s: &str) -> bool {
    matches!(s, RESERVED_HOST_LOCAL | RESERVED_HOST_ALL)
}

/// Returns `true` when `s` is a valid non-reserved remote `host_id` (rejects `"local"` and `"all"`).
#[must_use]
pub fn is_valid_remote_host_id(s: &str) -> bool {
    is_valid_host_id(s) && !is_reserved_host_id(s)
}

/// Validates a `host_id`, optionally rejecting reserved identifiers (`"local"`, `"all"`).
pub fn validate_host_id(host_id: &str, allow_reserved: bool) -> Result<(), CtlError> {
    if !is_valid_host_id(host_id) {
        return Err(CtlError::InvalidParams(format!(
            "invalid host_id '{host_id}'"
        )));
    }
    if !allow_reserved && is_reserved_host_id(host_id) {
        return Err(CtlError::InvalidParams(format!(
            "host_id '{host_id}' is reserved"
        )));
    }
    Ok(())
}

/// Returns `true` when `s` falls inside the reserved first-party OwO namespace
/// (`"owo"`, `"owod"`, or `"owo-*"`).
#[must_use]
pub fn is_reserved_owo_service_id(s: &str) -> bool {
    s == "owo" || s == "owod" || s.starts_with("owo-")
}

/// Validates a first-party `owo-*` component/service identifier (`^owo-[a-z0-9][a-z0-9-]{0,27}$`,
/// rejecting empty or leading-hyphen suffixes and underscores).
#[must_use]
pub fn is_valid_owo_prefixed_name(s: &str) -> bool {
    is_valid_service_id(s)
        && s.strip_prefix("owo-").is_some_and(|rest| {
            let bytes = rest.as_bytes();
            !bytes.is_empty() && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        })
}

/// Returns `true` when `s` is a valid third-party `service_id` (valid syntax and outside
/// the reserved `"owo"` / `"owod"` / `"owo-*"` namespace).
#[must_use]
pub fn is_valid_third_party_service_id(s: &str) -> bool {
    is_valid_service_id(s) && !is_reserved_owo_service_id(s)
}

/// Validates a third-party `service_id`, failing closed on syntax errors or `owo-*` squatting.
pub fn validate_third_party_service_id(s: &str) -> Result<(), CtlError> {
    if !is_valid_service_id(s) {
        return Err(CtlError::InvalidParams(format!("invalid service_id '{s}'")));
    }
    if is_reserved_owo_service_id(s) {
        return Err(CtlError::InvalidParams(format!(
            "service_id '{s}' is reserved for first-party owo-* components"
        )));
    }
    Ok(())
}

/// Validates a dotted `config_kv` key (`1..=128` bytes, `^[a-z0-9][a-z0-9_.-]{0,127}$`,
/// no empty `..` segments and no trailing `.`).
#[must_use]
pub fn is_valid_config_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) || bytes[bytes.len() - 1] == b'.' {
        return false;
    }
    if s.contains("..") {
        return false;
    }
    bytes[1..].iter().all(|&b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.' || b == b'-'
    })
}

fn is_valid_slug_with_underscore(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Validates a concrete single-host `host_id` (allows `"local"` and named remote hosts;
/// rejects wildcard `"all"`).
fn validate_optional_concrete_host_id(host_id: Option<&str>) -> Result<(), CtlError> {
    if let Some(host) = host_id {
        if host == RESERVED_HOST_ALL {
            return Err(CtlError::InvalidParams(
                "host_id 'all' is only valid for query/watch filters".into(),
            ));
        }
        validate_host_id(host, true)?;
    }
    Ok(())
}

/// Validates a query/filter `host_id` (allows `"local"`, `"all"`, and named remote hosts).
fn validate_optional_query_host_id(host_id: Option<&str>) -> Result<(), CtlError> {
    if let Some(host) = host_id {
        validate_host_id(host, true)?;
    }
    Ok(())
}

/// Validates an audio pack ID (`^[a-z0-9][a-z0-9_-]{1,31}$`, matching `spec/schemas/v2/audio-pack.schema.json`).
fn is_valid_audio_pack_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    (2..=32).contains(&bytes.len()) && is_valid_slug_with_underscore(s)
}

/// Maximum number of extension keys permitted in `stream.open` `extra`.
pub const MAX_STREAM_OPEN_EXTRA_KEYS: usize = 16;

/// Maximum length in bytes of any `stream.open` `extra` key (`1..=64` printable ASCII).
pub const MAX_STREAM_OPEN_EXTRA_KEY_LEN: usize = 64;

/// Maximum serialized JSON byte size of `stream.open` `extra` metadata (`2 KiB`).
pub const MAX_STREAM_OPEN_EXTRA_BYTES: usize = 2_048;

/// Rejects legacy side-socket keys (`direct_socket_path`, `unix_path`) smuggled into `extra`.
fn reject_legacy_side_socket_keys(
    extra: &Map<String, Value>,
    context: &str,
) -> Result<(), CtlError> {
    if extra.contains_key("direct_socket_path") || extra.contains_key("unix_path") {
        return Err(CtlError::stream(
            ErrorCode::UnsupportedTransport,
            format!("{context} forbids legacy direct_socket_path/unix_path side sockets"),
        ));
    }
    Ok(())
}

fn is_reserved_stream_open_extra_key(key: &str) -> bool {
    matches!(
        key,
        "stream_id"
            | "purpose"
            | "transport"
            | "transports"
            | "fd_kind"
            | "shm_bytes"
            | "max_bytes"
            | "service_id"
            | "host_id"
            | "origin_host"
            | "hop_count"
            | "owner_pid"
            | "pidversion"
            | "audit_token"
    ) || key.starts_with("caller_")
        || key.starts_with("hub_")
}

/// Validates `stream.open` `extra` metadata fail-closed before flattening:
/// - Rejects legacy side-socket keys (`direct_socket_path`, `unix_path`) -> `UnsupportedTransport`.
/// - Rejects reserved hub/protocol/identity keys and `caller_*`/`hub_*` prefixes -> `InvalidParams`.
/// - Caps key count (`<= 16`), key length (`1..=64` printable ASCII), and serialized size (`<= 2_048` B).
fn validate_stream_open_extra(extra: &Map<String, Value>, context: &str) -> Result<(), CtlError> {
    reject_legacy_side_socket_keys(extra, context)?;
    if extra.len() > MAX_STREAM_OPEN_EXTRA_KEYS {
        return Err(CtlError::InvalidParams(format!(
            "{context} extra exceeds max {MAX_STREAM_OPEN_EXTRA_KEYS} keys"
        )));
    }
    for key in extra.keys() {
        if is_reserved_stream_open_extra_key(key) {
            return Err(CtlError::InvalidParams(format!(
                "{context} extra forbids reserved key '{key}'"
            )));
        }
        if key.is_empty()
            || key.len() > MAX_STREAM_OPEN_EXTRA_KEY_LEN
            || !key.bytes().all(|b| (0x20..=0x7E).contains(&b))
        {
            return Err(CtlError::InvalidParams(format!(
                "{context} extra key must be 1..={MAX_STREAM_OPEN_EXTRA_KEY_LEN} printable ASCII bytes"
            )));
        }
    }
    if !extra.is_empty() {
        let encoded = serde_json::to_vec(extra).map_err(|err| {
            CtlError::InvalidFrame(format!("failed to serialize {context} extra: {err}"))
        })?;
        if encoded.len() > MAX_STREAM_OPEN_EXTRA_BYTES {
            return Err(CtlError::InvalidParams(format!(
                "{context} extra serialized size {} exceeds {MAX_STREAM_OPEN_EXTRA_BYTES} bytes",
                encoded.len()
            )));
        }
    }
    Ok(())
}

fn validate_printable_field(value: &str, field: &str, max_len: usize) -> Result<(), CtlError> {
    if value.is_empty() || value.len() > max_len {
        return Err(CtlError::InvalidParams(format!(
            "{field} length must be 1..={max_len} bytes"
        )));
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(CtlError::InvalidParams(format!(
            "{field} must not contain control bytes"
        )));
    }
    Ok(())
}

fn validate_optional_hub_epoch(hub_epoch: Option<u64>) -> Result<(), CtlError> {
    if hub_epoch == Some(0) {
        return Err(CtlError::InvalidParams("hub_epoch must be >= 1".into()));
    }
    Ok(())
}

fn validate_optional_client_id(client_id: Option<&str>, field: &str) -> Result<(), CtlError> {
    if let Some(cid) = client_id {
        validate_printable_field(cid, field, 128)?;
    }
    Ok(())
}

/// Validates a negotiated `hello.features[]` identifier (`^[a-z][a-z0-9_.-]{0,63}$`).
#[must_use]
pub fn is_valid_feature_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|&b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.' || b == b'-'
        })
}

fn validate_feature_list(features: &[String], field: &str) -> Result<(), CtlError> {
    if features.len() > 64 {
        return Err(CtlError::InvalidParams(format!(
            "{field} exceeds maxItems 64"
        )));
    }
    let mut seen = HashSet::with_capacity(features.len());
    for feat in features {
        if !is_valid_feature_name(feat) {
            return Err(CtlError::InvalidParams(format!(
                "invalid feature name '{feat}' in {field}"
            )));
        }
        if !seen.insert(feat.as_str()) {
            return Err(CtlError::InvalidParams(format!(
                "duplicate feature '{feat}' in {field}"
            )));
        }
    }
    Ok(())
}

/// Validates `^[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_]*)*$` with length `2..=64` (allowing hyphenated
/// `<service_id>` prefixes such as `owo-print.job.progress` on notifications).
#[must_use]
pub fn is_valid_method_name(s: &str) -> bool {
    if !(2..=64).contains(&s.len()) {
        return false;
    }
    let mut parts = s.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let fb = first.as_bytes();
    if fb.is_empty()
        || !fb[0].is_ascii_lowercase()
        || !fb[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return false;
    }
    parts.all(is_lower_ident)
}

/// Validates `^[a-z0-9][a-z0-9-]{0,31}\.[a-z][a-z0-9_]{0,63}$`.
#[must_use]
pub fn is_valid_command_name(s: &str) -> bool {
    let Some((svc, action)) = s.split_once('.') else {
        return false;
    };
    if action.contains('.') || action.is_empty() || action.len() > 64 {
        return false;
    }
    let ab = action.as_bytes();
    is_valid_service_id(svc)
        && ab[0].is_ascii_lowercase()
        && ab[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Validates `^[0-9a-f]{64}$` (`theme-config.schema.json#/$defs/blake3Hex`).
#[must_use]
pub fn is_valid_blake3_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validates `^[0-9a-f]{64}$` (`update.schema.json#/$defs/sha256Hex`).
#[must_use]
pub fn is_valid_sha256_hex(s: &str) -> bool {
    is_valid_blake3_hex(s)
}

/// Validates `^([a-z][a-z0-9-]{0,31}(\.[a-z][a-z0-9_]*){1,3}|[a-z][a-z0-9-]{0,31}\.\*)$`
/// (`maxLength: 64`, supporting hyphenated v2 `service_id` namespaces while banning `_`).
#[must_use]
pub fn is_valid_topic_pattern(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    if let Some(prefix) = s.strip_suffix(".*") {
        return is_event_namespace_ident(prefix);
    }
    is_valid_event_topic(s)
}

/// Validates an open-world event topic `^[a-z][a-z0-9-]{0,31}(\.[a-z][a-z0-9_]*){1,3}$`
/// (`maxLength: 64`, supporting hyphenated v2 `service_id` prefixes while banning `_` in prefix).
#[must_use]
pub fn is_valid_event_topic(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    let mut parts = s.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if !is_event_namespace_ident(first) {
        return false;
    }
    let mut count = 1usize;
    for part in parts {
        if !is_lower_ident(part) {
            return false;
        }
        count += 1;
    }
    (2..=4).contains(&count)
}

/// Validates an open-world `~/.config/owo/<name>.toml` filename (`^[a-z0-9][a-z0-9_-]{0,31}\.toml$`).
#[must_use]
pub fn is_valid_config_file(s: &str) -> bool {
    s.strip_suffix(".toml")
        .is_some_and(is_valid_slug_with_underscore)
}

/// Validates an open-world UI surface identifier (`^[a-z0-9][a-z0-9_-]{0,31}$`).
#[must_use]
pub fn is_valid_surface_id(s: &str) -> bool {
    is_valid_slug_with_underscore(s)
}

/// Validates a retained `StateTable` key (`^[a-z0-9][a-z0-9_.-]{0,63}$`).
#[must_use]
pub fn is_valid_state_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..].iter().all(|&b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.' || b == b'-'
    })
}

/// Returns `true` if `service_id` owns `topic` under `SPEC.md` §6.7 namespace rules:
/// `<service_id>.*`, plus reserved hub prefixes `ctl.*`, `registry.*`, `config.*`
/// when emitted by `owod` or `control`.
#[must_use]
pub fn event_topic_matches_service(topic: &str, service_id: &str) -> bool {
    if !is_valid_event_topic(topic) || !is_valid_service_id(service_id) {
        return false;
    }
    let Some(prefix) = topic.split('.').next() else {
        return false;
    };
    if prefix == service_id {
        return true;
    }
    (service_id == "owod" || service_id == "control")
        && matches!(prefix, "ctl" | "registry" | "config")
}

fn is_event_namespace_ident(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_lower_ident(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_valid_surface_path(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    s.split('/').all(|seg| {
        let bytes = seg.as_bytes();
        !bytes.is_empty()
            && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
            && bytes[1..]
                .iter()
                .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    })
}

fn validate_payload_size(payload: &Map<String, Value>, max: usize) -> Result<(), CtlError> {
    let encoded = serde_json::to_vec(payload)
        .map_err(|err| CtlError::InvalidFrame(format!("failed to serialize payload: {err}")))?;
    if encoded.len() > max {
        return Err(CtlError::FrameTooLarge {
            len: encoded.len(),
            max,
        });
    }
    Ok(())
}

/// Top-level multiplexed bidirectional `owo-ctl/v1` wire envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Envelope {
    /// Request expecting a correlated `Res` with the same `id` (`>= 1`).
    Req {
        id: u64,
        method: String,
        params: Map<String, Value>,
    },
    /// Successful response (`"ok": true`) correlated by `id`.
    ResOk { id: u64, result: Map<String, Value> },
    /// Failed response (`"ok": false`) correlated by `id`.
    ResErr { id: u64, error: ErrorObject },
    /// One-way push notification (no `id`, no response).
    Notify {
        method: String,
        seq: Option<u64>,
        ts_ms: Option<u64>,
        params: Map<String, Value>,
    },
    /// Liveness ping.
    Ping { ts_ms: u64 },
    /// Liveness pong echoing `ping.ts_ms`.
    Pong { ts_ms: u64 },
}

impl Envelope {
    /// Validates structural invariants from `envelope.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        match self {
            Self::Req { id, method, .. } => {
                if *id == 0 {
                    return Err(CtlError::InvalidParams("req.id must be >= 1".into()));
                }
                if !is_valid_method_name(method) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid req.method '{method}'"
                    )));
                }
                Ok(())
            }
            Self::ResOk { id, .. } => {
                if *id == 0 {
                    return Err(CtlError::InvalidParams("res.id must be >= 1".into()));
                }
                Ok(())
            }
            Self::ResErr { id, error } => {
                if *id == 0 {
                    return Err(CtlError::InvalidParams("res.id must be >= 1".into()));
                }
                error.validate()
            }
            Self::Notify { method, .. } => {
                if !is_valid_method_name(method) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid notify.method '{method}'"
                    )));
                }
                Ok(())
            }
            Self::Ping { .. } | Self::Pong { .. } => Ok(()),
        }
    }
}

impl Serialize for Envelope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Req { id, method, params } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "req")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("method", method)?;
                map.serialize_entry("params", params)?;
                map.end()
            }
            Self::ResOk { id, result } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "res")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("ok", &true)?;
                map.serialize_entry("result", result)?;
                map.end()
            }
            Self::ResErr { id, error } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "res")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("ok", &false)?;
                map.serialize_entry("error", error)?;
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
                map.serialize_entry("method", method)?;
                if let Some(seq_val) = seq {
                    map.serialize_entry("seq", seq_val)?;
                }
                if let Some(ts_val) = ts_ms {
                    map.serialize_entry("ts_ms", ts_val)?;
                }
                map.serialize_entry("params", params)?;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReq {
    #[serde(rename = "type")]
    _kind: String,
    id: u64,
    method: String,
    params: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResOk {
    #[serde(rename = "type")]
    _kind: String,
    id: u64,
    #[serde(rename = "ok")]
    _ok: bool,
    result: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResErr {
    #[serde(rename = "type")]
    _kind: String,
    id: u64,
    #[serde(rename = "ok")]
    _ok: bool,
    error: ErrorObject,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNotify {
    #[serde(rename = "type")]
    _kind: String,
    method: String,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    ts_ms: Option<u64>,
    params: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPingPong {
    #[serde(rename = "type")]
    _kind: String,
    ts_ms: u64,
}

impl<'de> Deserialize<'de> for Envelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Some(obj) = value.as_object() else {
            return Err(de::Error::custom("envelope must be a JSON object"));
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            return Err(de::Error::custom("envelope missing string field 'type'"));
        };

        let env = match kind {
            "req" => {
                let raw: RawReq = serde_json::from_value(value).map_err(de::Error::custom)?;
                Self::Req {
                    id: raw.id,
                    method: raw.method,
                    params: raw.params,
                }
            }
            "res" => match obj.get("ok") {
                Some(Value::Bool(true)) => {
                    let raw: RawResOk =
                        serde_json::from_value(value).map_err(de::Error::custom)?;
                    Self::ResOk {
                        id: raw.id,
                        result: raw.result,
                    }
                }
                Some(Value::Bool(false)) => {
                    let raw: RawResErr =
                        serde_json::from_value(value).map_err(de::Error::custom)?;
                    Self::ResErr {
                        id: raw.id,
                        error: raw.error,
                    }
                }
                _ => {
                    return Err(de::Error::custom(
                        "res envelope requires boolean field 'ok'",
                    ));
                }
            },
            "notify" => {
                let raw: RawNotify = serde_json::from_value(value).map_err(de::Error::custom)?;
                Self::Notify {
                    method: raw.method,
                    seq: raw.seq,
                    ts_ms: raw.ts_ms,
                    params: raw.params,
                }
            }
            "ping" => {
                let raw: RawPingPong = serde_json::from_value(value).map_err(de::Error::custom)?;
                Self::Ping { ts_ms: raw.ts_ms }
            }
            "pong" => {
                let raw: RawPingPong = serde_json::from_value(value).map_err(de::Error::custom)?;
                Self::Pong { ts_ms: raw.ts_ms }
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

/// Peer role declared during `hello` handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PeerRole {
    Product,
    Client,
}

/// Client identity metadata carried in `hello` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    pub version: String,
    pub pid: u32,
    pub instance_id: String,
}

/// Mandatory frame #1 `hello` request params (`hello.schema.json#/$defs/helloParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol: String,
    pub protocol_version: ProtocolVersion,
    pub min_protocol_version: ProtocolVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_version: Option<String>,
    #[serde(default = "default_max_frame_bytes")]
    pub max_frame_bytes: u32,
    pub role: PeerRole,
    pub client: ClientIdentity,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_features: Vec<String>,
}

/// Alias matching the issue/spec short name `Hello`.
pub type Hello = HelloParams;

pub(crate) const fn default_max_frame_bytes() -> u32 {
    MAX_FRAME_BYTES as u32
}

impl HelloParams {
    /// Validates `hello` params against `hello.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.protocol != PROTOCOL_NAME {
            return Err(CtlError::InvalidParams(format!(
                "hello.protocol must be '{PROTOCOL_NAME}', got '{}'",
                self.protocol
            )));
        }
        if self.min_protocol_version > self.protocol_version {
            return Err(CtlError::InvalidParams(
                "min_protocol_version must be <= protocol_version".into(),
            ));
        }
        if let Some(ref sv) = self.spec_version
            && (sv.is_empty() || sv.len() > 64)
        {
            return Err(CtlError::InvalidParams(
                "spec_version length must be 1..=64".into(),
            ));
        }
        if self.max_frame_bytes < MIN_NEGOTIATED_FRAME_BYTES
            || self.max_frame_bytes as usize > MAX_FRAME_BYTES
        {
            return Err(CtlError::InvalidParams(format!(
                "max_frame_bytes {} outside {MIN_NEGOTIATED_FRAME_BYTES}..={MAX_FRAME_BYTES}",
                self.max_frame_bytes
            )));
        }
        if let Some(ref sid) = self.client.service_id
            && !is_valid_service_id(sid)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid client.service_id '{sid}'"
            )));
        }
        if self.client.pid == 0 {
            return Err(CtlError::InvalidParams("client.pid must be >= 1".into()));
        }
        if self.client.version.is_empty() || self.client.version.len() > 64 {
            return Err(CtlError::InvalidParams(
                "client.version length must be 1..=64".into(),
            ));
        }
        if self.client.instance_id.is_empty() || self.client.instance_id.len() > 128 {
            return Err(CtlError::InvalidParams(
                "client.instance_id length must be 1..=128".into(),
            ));
        }
        if self.capabilities.len() > 64 {
            return Err(CtlError::InvalidParams(
                "capabilities exceeds maxItems 64".into(),
            ));
        }
        validate_feature_list(&self.features, "hello.features")?;
        validate_feature_list(&self.required_features, "hello.required_features")?;
        Ok(())
    }
}

/// Authoritative daemon state snapshot returned inside `hello` responses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_preset: Option<ThemePreset>,
    pub config_rev: u64,
}

/// `hello` response result (`hello.schema.json#/$defs/helloResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol: String,
    pub negotiated_protocol_version: ProtocolVersion,
    pub server_protocol_version: ProtocolVersion,
    pub server_min_protocol_version: ProtocolVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_compat: Option<ProtocolCompat>,
    pub daemon_version: String,
    pub session_id: String,
    pub max_frame_bytes: u32,
    pub ping_interval_ms: u64,
    pub idle_timeout_ms: u64,
    pub capabilities: Vec<String>,
    pub snapshot: HelloSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
}

impl HelloResult {
    /// Validates `hello` response fields against `hello.schema.json#/$defs/helloResult`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.protocol != PROTOCOL_NAME {
            return Err(CtlError::InvalidParams(format!(
                "helloResult.protocol must be '{PROTOCOL_NAME}', got '{}'",
                self.protocol
            )));
        }
        if self.server_min_protocol_version > self.server_protocol_version {
            return Err(CtlError::InvalidParams(
                "server_min_protocol_version must be <= server_protocol_version".into(),
            ));
        }
        if self.negotiated_protocol_version.major != self.server_protocol_version.major
            || self.negotiated_protocol_version < self.server_min_protocol_version
            || self.negotiated_protocol_version > self.server_protocol_version
        {
            return Err(CtlError::InvalidParams(format!(
                "negotiated_protocol_version {} outside server range {}..={} (major {})",
                self.negotiated_protocol_version,
                self.server_min_protocol_version,
                self.server_protocol_version,
                self.server_protocol_version.major
            )));
        }
        if self.daemon_version.is_empty() || self.daemon_version.len() > 64 {
            return Err(CtlError::InvalidParams(
                "daemon_version length must be 1..=64".into(),
            ));
        }
        let valid_session = self.session_id.strip_prefix("ses_").is_some_and(|hex| {
            (16..=64).contains(&hex.len())
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !valid_session {
            return Err(CtlError::InvalidParams(format!(
                "invalid session_id '{}'",
                self.session_id
            )));
        }
        if self.max_frame_bytes < MIN_NEGOTIATED_FRAME_BYTES
            || self.max_frame_bytes as usize > MAX_FRAME_BYTES
        {
            return Err(CtlError::InvalidParams(format!(
                "helloResult.max_frame_bytes {} outside {MIN_NEGOTIATED_FRAME_BYTES}..={MAX_FRAME_BYTES}",
                self.max_frame_bytes
            )));
        }
        if self.ping_interval_ms != 0 && !(1_000..=60_000).contains(&self.ping_interval_ms) {
            return Err(CtlError::InvalidParams(format!(
                "ping_interval_ms {} must be 0 (App Nap) or 1000..=60000",
                self.ping_interval_ms
            )));
        }
        if !(3_000..=300_000).contains(&self.idle_timeout_ms) {
            return Err(CtlError::InvalidParams(format!(
                "idle_timeout_ms {} outside 3000..=300000",
                self.idle_timeout_ms
            )));
        }
        if self.capabilities.len() > 64 {
            return Err(CtlError::InvalidParams(
                "capabilities exceeds maxItems 64".into(),
            ));
        }
        validate_feature_list(&self.features, "helloResult.features")?;
        validate_optional_client_id(self.client_id.as_deref(), "helloResult.client_id")?;
        validate_optional_hub_epoch(self.hub_epoch)?;
        Ok(())
    }
}

/// Open risk tier for an advertised product command (`abilities.schema.json#/$defs/riskTier`).
///
/// Unknown future tiers deserialize into [`RiskTier::Unknown`] for v2 forward tolerance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RiskTier {
    ReadOnly,
    Write,
    Privileged,
    Physical,
    Unknown(String),
}

open_str_enum!(RiskTier {
    ReadOnly => "read_only",
    Write => "write",
    Privileged => "privileged",
    Physical => "physical",
});

/// Open reversibility classification for an advertised product command (`CHARTER.md` §1, §10).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Reversibility {
    Reversible,
    Compensatable,
    Irreversible,
    Unknown(String),
}

open_str_enum!(Reversibility {
    Reversible => "reversible",
    Compensatable => "compensatable",
    Irreversible => "irreversible",
});

/// Specification of a single command in a product's `AbilityManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub output_schema: Map<String, Value>,
    pub risk_tier: RiskTier,
    /// Enforced fail-closed by `owod`: when `true`, `service.call` requires a single-use
    /// owner-approved Pillar 5 `approval_token` bound to caller, target, action, arguments, and TTL.
    pub requires_approval: bool,
    /// True when the command returns a `job_id` immediately and streams `<service_id>.job.progress`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub async_job: bool,
    /// True when repeated invocations with identical arguments produce the same effect.
    #[serde(default, skip_serializing_if = "is_false")]
    pub idempotent: bool,
    /// True when the command is scheduled for removal in a future major release.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deprecated: bool,
    /// Optional SemVer version in which this command was introduced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_version: Option<String>,
    /// Optional v2 reversibility classification for undo/confirmation UX.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reversibility: Option<Reversibility>,
    /// Forward-tolerant unknown fields preserved across round-trips.
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

const fn is_false(v: &bool) -> bool {
    !*v
}

/// Maximum number of argument names a command may declare in `redact_args`.
pub const MAX_REDACT_ARGS: usize = 32;

/// Kernel journal policy declared on a [`CommandSpec`] via `extra.journal_policy`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum JournalPolicy {
    /// Journal the call with the default redaction rules.
    #[default]
    Default,
    /// Skip RPC journaling for high-rate commands.
    Skip,
    /// Unknown future policy preserved for forward tolerance.
    Unknown(String),
}

open_str_enum!(JournalPolicy {
    Default => "default",
    Skip => "skip",
});

impl CommandSpec {
    /// Returns the declared journal policy, defaulting to [`JournalPolicy::Default`].
    #[must_use]
    pub fn journal_policy(&self) -> JournalPolicy {
        self.extra
            .get("journal_policy")
            .and_then(Value::as_str)
            .map(|raw| match raw {
                "default" => JournalPolicy::Default,
                "skip" => JournalPolicy::Skip,
                other => JournalPolicy::Unknown(other.to_owned()),
            })
            .unwrap_or(JournalPolicy::Default)
    }

    /// Returns argument names that must be journaled as byte counts.
    pub fn redact_args(&self) -> Result<Vec<String>, CtlError> {
        let Some(raw) = self.extra.get("redact_args") else {
            return Ok(Vec::new());
        };
        let Some(items) = raw.as_array() else {
            return Err(CtlError::InvalidParams(format!(
                "command '{}' redact_args must be an array of strings",
                self.name
            )));
        };
        if items.len() > MAX_REDACT_ARGS {
            return Err(CtlError::InvalidParams(format!(
                "command '{}' redact_args exceeds maxItems {MAX_REDACT_ARGS}",
                self.name
            )));
        }
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(name) = item.as_str() else {
                return Err(CtlError::InvalidParams(format!(
                    "command '{}' redact_args entries must be strings",
                    self.name
                )));
            };
            if name.is_empty() || name.len() > 64 || name.bytes().any(|b| b < 0x20 || b == 0x7F) {
                return Err(CtlError::InvalidParams(format!(
                    "command '{}' has invalid redact_args entry",
                    self.name
                )));
            }
            out.push(name.to_owned());
        }
        Ok(out)
    }

    /// Returns `true` when the kernel must forward the verified caller PID to this command.
    #[must_use]
    pub fn forward_caller_pid(&self) -> bool {
        self.extra
            .get("forward_caller_pid")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Validates optional kernel-policy fields stored in `extra`.
    pub fn validate_kernel_policy(&self) -> Result<(), CtlError> {
        self.journal_policy().validate()?;
        let _ = self.redact_args()?;
        if let Some(raw) = self.extra.get("forward_caller_pid")
            && !raw.is_boolean()
        {
            return Err(CtlError::InvalidParams(format!(
                "command '{}' forward_caller_pid must be a boolean",
                self.name
            )));
        }
        Ok(())
    }
}

impl SurfaceSpec {
    /// Optional Mux adapter kind (`print`, `external_app`, `studio`, …).
    #[must_use]
    pub fn surface_kind(&self) -> Option<&str> {
        extra_nonempty_str(&self.extra, "surface_kind")
    }

    /// Optional `StateTable` key prefix this surface consumes.
    #[must_use]
    pub fn state_key_prefix(&self) -> Option<&str> {
        extra_nonempty_str(&self.extra, "state_key_prefix")
    }

    /// Optional launch action used by Mux session-picker fallback.
    #[must_use]
    pub fn launch_action(&self) -> Option<&str> {
        extra_nonempty_str(&self.extra, "launch_action")
    }

    /// Optional icon key for Mux session-picker cards.
    #[must_use]
    pub fn icon_key(&self) -> Option<&str> {
        extra_nonempty_str(&self.extra, "icon_key")
    }
}

fn extra_nonempty_str<'a>(extra: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Kernel-stamped MCP trust published on [`ProductAbilitiesRecord`]. Never self-asserted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum KernelTrust {
    /// Peer presented verified signed provenance under a verified component root.
    FirstParty,
    /// Unsigned, ad-hoc, mismatched, or otherwise unverified peer.
    #[default]
    ThirdParty,
}

/// Specification of an event topic in a product's `AbilityManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSpec {
    pub topic: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_schema: Option<Map<String, Value>>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Specification of a UI surface in a product's `AbilityManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceSpec {
    pub surface: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub title: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_params: Vec<String>,
    /// True when the surface implements `<surface>.capture` for headless PNG + layout verification.
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_capture: bool,
    /// True when the surface implements in-process `<surface>.inject` input parity.
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_inject: bool,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// `StateTable` trigger condition activating a declarative `macro_layers[]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroLayerTrigger {
    pub service_id: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_state: Option<SummaryState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<Value>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Declarative `OwO Macros` context layer advertised inside `AbilityManifest` v2 (`CHARTER.md` §10.1, §10.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroLayerSpec {
    pub layer_id: String,
    pub when_state: MacroLayerTrigger,
    /// Renewable lease TTL in milliseconds (`1..=3_600_000`) preventing wedged layers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u8>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl MacroLayerSpec {
    /// Validates a macro layer specification.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_state_key(&self.layer_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid macro layer_id '{}'",
                self.layer_id
            )));
        }
        if !is_valid_service_id(&self.when_state.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "macro layer '{}' has invalid when_state.service_id '{}'",
                self.layer_id, self.when_state.service_id
            )));
        }
        if !is_valid_state_key(&self.when_state.key) {
            return Err(CtlError::InvalidParams(format!(
                "macro layer '{}' has invalid when_state.key '{}'",
                self.layer_id, self.when_state.key
            )));
        }
        if let Some(ttl) = self.ttl_ms
            && !(1..=3_600_000).contains(&ttl)
        {
            return Err(CtlError::InvalidParams(format!(
                "macro layer '{}' ttl_ms {ttl} outside 1..=3600000",
                self.layer_id
            )));
        }
        Ok(())
    }
}

/// Live Ability Manifest v2 advertised by each OwO product (`CHARTER.md` §10.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbilityManifest {
    #[serde(default)]
    pub commands: Vec<CommandSpec>,
    #[serde(default)]
    pub events: Vec<EventSpec>,
    #[serde(default)]
    pub surfaces: Vec<SurfaceSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub macro_layers: Vec<MacroLayerSpec>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl AbilityManifest {
    /// Validates manifest size limits, command names, event topics, and surface IDs.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.commands.len() > 256 {
            return Err(CtlError::InvalidParams(
                "abilities.commands exceeds maxItems 256".into(),
            ));
        }
        if self.events.len() > 128 {
            return Err(CtlError::InvalidParams(
                "abilities.events exceeds maxItems 128".into(),
            ));
        }
        if self.surfaces.len() > 64 {
            return Err(CtlError::InvalidParams(
                "abilities.surfaces exceeds maxItems 64".into(),
            ));
        }
        for cmd in &self.commands {
            if !is_valid_command_name(&cmd.name) {
                return Err(CtlError::InvalidParams(format!(
                    "invalid command name '{}'",
                    cmd.name
                )));
            }
            let desc_len = cmd.description.chars().count();
            if desc_len == 0 || desc_len > 512 {
                return Err(CtlError::InvalidParams(format!(
                    "command '{}' description length {desc_len} outside 1..=512",
                    cmd.name
                )));
            }
            if let Some(ref since) = cmd.since_version
                && since.parse::<ProtocolVersion>().is_err()
            {
                return Err(CtlError::InvalidParams(format!(
                    "command '{}' has invalid since_version '{since}'",
                    cmd.name
                )));
            }
            cmd.risk_tier.validate()?;
            if let Some(ref rev) = cmd.reversibility {
                rev.validate()?;
            }
            cmd.validate_kernel_policy()?;
        }
        for ev in &self.events {
            if !is_valid_event_topic(&ev.topic) {
                return Err(CtlError::InvalidParams(format!(
                    "invalid event topic '{}'",
                    ev.topic
                )));
            }
            let desc_len = ev.description.chars().count();
            if desc_len == 0 || desc_len > 256 {
                return Err(CtlError::InvalidParams(format!(
                    "event '{}' description length {desc_len} outside 1..=256",
                    ev.topic
                )));
            }
        }
        for surf in &self.surfaces {
            if !is_valid_surface_id(&surf.surface) {
                return Err(CtlError::InvalidParams(format!(
                    "invalid surface id '{}'",
                    surf.surface
                )));
            }
            if let Some(ref path) = surf.path
                && !is_valid_surface_path(path)
            {
                return Err(CtlError::InvalidParams(format!(
                    "invalid surface path '{path}'"
                )));
            }
            let title_len = surf.title.chars().count();
            if title_len == 0 || title_len > 64 {
                return Err(CtlError::InvalidParams(format!(
                    "surface '{}' title length {title_len} outside 1..=64",
                    surf.surface
                )));
            }
            let desc_len = surf.description.chars().count();
            if desc_len == 0 || desc_len > 256 {
                return Err(CtlError::InvalidParams(format!(
                    "surface '{}' description length {desc_len} outside 1..=256",
                    surf.surface
                )));
            }
            if surf.route_params.len() > 32 {
                return Err(CtlError::InvalidParams(format!(
                    "surface '{}' route_params exceeds maxItems 32",
                    surf.surface
                )));
            }
            for param in &surf.route_params {
                if !is_lower_ident(param) || param.len() > 32 {
                    return Err(CtlError::InvalidParams(format!(
                        "surface '{}' has invalid route_param '{param}'",
                        surf.surface
                    )));
                }
            }
        }
        if self.macro_layers.len() > 32 {
            return Err(CtlError::InvalidParams(
                "abilities.macro_layers exceeds maxItems 32".into(),
            ));
        }
        for layer in &self.macro_layers {
            layer.validate()?;
        }
        Ok(())
    }
}

/// Product `register` request params (`hello.schema.json#/$defs/registerParams`).
///
/// Legacy `direct_socket_path` / `unix_path` side-socket fields are removed in v2
/// (`CHARTER.md` §10.2) and rejected fail-closed during [`RegisterParams::validate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterParams {
    pub service_id: String,
    pub version: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub capabilities: Vec<String>,
    pub abilities: AbilityManifest,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Alias matching the issue/spec short name `Register`.
pub type Register = RegisterParams;

/// Canonical `extra` key carrying build provenance (`git` commit / build tag) on `service.register`.
pub const EXTRA_BUILD_COMMIT_KEY: &str = "build_commit";

/// Maximum length in bytes of a `build_commit` provenance string.
pub const MAX_BUILD_COMMIT_LEN: usize = 64;

/// Validates a build provenance commit/tag string (`1..=64` ASCII `[A-Za-z0-9._+-]`).
#[must_use]
pub fn is_valid_build_commit(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_BUILD_COMMIT_LEN {
        return false;
    }
    bytes.iter().all(|&b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')
    })
}

/// Returns the compile-time `OWO_BUILD_COMMIT` provenance string if set and valid.
#[must_use]
pub fn compiled_build_commit() -> Option<&'static str> {
    option_env!("OWO_BUILD_COMMIT").filter(|s| is_valid_build_commit(s))
}

impl RegisterParams {
    /// Attaches a `build_commit` provenance value in `extra["build_commit"]`.
    #[must_use]
    pub fn with_build_commit(mut self, commit: impl Into<String>) -> Self {
        self.extra.insert(
            EXTRA_BUILD_COMMIT_KEY.to_owned(),
            Value::String(commit.into()),
        );
        self
    }

    /// Returns the optional `build_commit` provenance carried in `extra["build_commit"]`.
    #[must_use]
    pub fn build_commit(&self) -> Option<&str> {
        self.extra
            .get(EXTRA_BUILD_COMMIT_KEY)
            .and_then(Value::as_str)
    }

    /// Validates `register` params against v2 protocol rules.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if self.pid == 0 {
            return Err(CtlError::InvalidParams("register.pid must be >= 1".into()));
        }
        validate_optional_concrete_host_id(self.host_id.as_deref())?;
        reject_legacy_side_socket_keys(&self.extra, "register")?;
        if let Some(raw_commit) = self.extra.get(EXTRA_BUILD_COMMIT_KEY) {
            let Some(commit) = raw_commit.as_str() else {
                return Err(CtlError::InvalidParams(
                    "register.build_commit must be a string".into(),
                ));
            };
            if !is_valid_build_commit(commit) {
                return Err(CtlError::InvalidParams(format!(
                    "invalid register.build_commit '{commit}'"
                )));
            }
        }
        self.abilities.validate()
    }
}

/// Product `register` response result (`hello.schema.json#/$defs/registerResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterResult {
    pub registered: bool,
    pub service_id: String,
    pub registry_rev: u64,
}

/// `abilities.get` request params (`abilities.schema.json#/$defs/abilitiesGetParams`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbilitiesGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    #[serde(default)]
    pub include_offline: bool,
}

/// Alias matching the issue/spec short name `AbilitiesGet`.
pub type AbilitiesGet = AbilitiesGetParams;

impl AbilitiesGetParams {
    /// Validates `abilities.get` params.
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Some(ref sid) = self.service_id
            && !is_valid_service_id(sid)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{sid}'"
            )));
        }
        Ok(())
    }
}

/// Single product record inside `abilities.get` responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductAbilitiesRecord {
    pub service_id: String,
    pub version: String,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negotiated_protocol_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<ProtocolTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_compat: Option<ProtocolCompat>,
    pub capabilities: Vec<String>,
    pub abilities: AbilityManifest,
    /// Kernel-verified MCP trust. Clients MUST ignore AbilityManifest self-asserted flags.
    #[serde(default)]
    pub kernel_trust: KernelTrust,
}

impl ProductAbilitiesRecord {
    /// Validates a product abilities record against `abilities.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        let ver_len = self.version.chars().count();
        if ver_len == 0 || ver_len > 64 {
            return Err(CtlError::InvalidParams(format!(
                "product '{}' version length {ver_len} outside 1..=64",
                self.service_id
            )));
        }
        if self.pid == Some(0) {
            return Err(CtlError::InvalidParams(format!(
                "product '{}' pid must be >= 1",
                self.service_id
            )));
        }
        if let Some(ref pv) = self.protocol_version
            && !is_valid_semver_or_legacy(pv)
        {
            return Err(CtlError::InvalidParams(format!(
                "product '{}' invalid protocol_version '{pv}'",
                self.service_id
            )));
        }
        if let Some(ref npv) = self.negotiated_protocol_version
            && !is_valid_semver_or_legacy(npv)
        {
            return Err(CtlError::InvalidParams(format!(
                "product '{}' invalid negotiated_protocol_version '{npv}'",
                self.service_id
            )));
        }
        if self.capabilities.len() > 64 {
            return Err(CtlError::InvalidParams(format!(
                "product '{}' capabilities exceeds maxItems 64",
                self.service_id
            )));
        }
        self.abilities.validate()
    }
}

/// `abilities.get` response result (`abilities.schema.json#/$defs/abilitiesGetResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbilitiesGetResult {
    pub products: Vec<ProductAbilitiesRecord>,
}

impl AbilitiesGetResult {
    /// Validates `abilities.get` result against `abilities.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.products.len() > 64 {
            return Err(CtlError::InvalidParams(
                "abilities.get products exceeds maxItems 64".into(),
            ));
        }
        for product in &self.products {
            product.validate()?;
        }
        Ok(())
    }
}

/// Live health status for a connected service (`health.schema.json#/$defs/serviceHealthStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ServiceHealthStatus {
    Starting,
    Healthy,
    Degraded,
    Error,
    Stopping,
}

/// Fleet health status including synthesized `offline` (`health.schema.json#/$defs/fleetHealthStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FleetHealthStatus {
    Starting,
    Healthy,
    Degraded,
    Error,
    Stopping,
    Offline,
}

/// Subsystem health detail inside `health.report` and `health.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemHealth {
    pub name: String,
    pub status: ServiceHealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Last error record inside `health.report` and `health.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastError {
    pub code: String,
    pub message: String,
    pub at_unix_ms: u64,
}

/// `health.report` notification params (`health.schema.json#/$defs/healthReportParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReportParams {
    pub service_id: String,
    pub status: ServiceHealthStatus,
    pub version: String,
    pub uptime_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_hang_count: Option<u64>,
    pub subsystems: Vec<SubsystemHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<LastError>,
}

/// Alias matching the issue/spec short name `HealthReport`.
pub type HealthReport = HealthReportParams;

impl HealthReportParams {
    /// Validates `health.report` params.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if self.subsystems.len() > 32 {
            return Err(CtlError::InvalidParams(
                "subsystems exceeds maxItems 32".into(),
            ));
        }
        Ok(())
    }
}

/// `health.get` request params (`health.schema.json#/$defs/healthGetParams`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    #[serde(default)]
    pub probe_live: bool,
}

impl HealthGetParams {
    /// Validates `health.get` params.
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Some(ref sid) = self.service_id
            && !is_valid_service_id(sid)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{sid}'"
            )));
        }
        Ok(())
    }
}

/// Per-service entry in `health.get` responses (`health.schema.json#/$defs/fleetHealthEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetHealthEntry {
    pub service_id: String,
    pub status: FleetHealthStatus,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negotiated_protocol_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<ProtocolTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_compat: Option<ProtocolCompat>,
    pub uptime_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_hang_count: Option<u64>,
    pub subsystems: Vec<SubsystemHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<LastError>,
}

/// `health.get` response result (`health.schema.json#/$defs/healthGetResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthGetResult {
    pub daemon_status: ServiceHealthStatus,
    pub daemon_uptime_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_protocol_version: Option<ProtocolVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_min_protocol_version: Option<ProtocolVersion>,
    pub services: Vec<FleetHealthEntry>,
}

/// Canonical 9-preset theme enum matching `themes/themes.json` and `theme-config.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ThemePreset {
    OwoBrass,
    Midnight,
    Nord,
    Gruvbox,
    Catppuccin,
    TokyoNight,
    MonochromeDark,
    SlateLight,
    MonochromeLight,
}

/// `config.get` request params (`theme-config.schema.json#/$defs/configGetParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigGetParams {
    pub file: String,
}

/// Alias matching the issue/spec short name `ConfigGet`.
pub type ConfigGet = ConfigGetParams;

impl ConfigGetParams {
    /// Validates `config.get` params against `theme-config.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_config_file(&self.file) {
            return Err(CtlError::InvalidParams(format!(
                "invalid config file '{}'",
                self.file
            )));
        }
        Ok(())
    }
}

/// `config.get` response result (`theme-config.schema.json#/$defs/configGetResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigGetResult {
    pub file: String,
    pub generation: u64,
    pub blake3: String,
    pub config: Map<String, Value>,
}

impl ConfigGetResult {
    /// Validates `config.get` result against `theme-config.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_config_file(&self.file) {
            return Err(CtlError::InvalidParams(format!(
                "invalid config file '{}'",
                self.file
            )));
        }
        if !is_valid_blake3_hex(&self.blake3) {
            return Err(CtlError::InvalidParams(format!(
                "invalid blake3 hex '{}'",
                self.blake3
            )));
        }
        Ok(())
    }
}

/// `config.changed` notification params (`theme-config.schema.json#/$defs/configChangedParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigChangedParams {
    pub file: String,
    pub generation: u64,
    pub blake3: String,
    pub changed_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop_count: Option<u8>,
}

/// Alias matching the issue/spec short name `ConfigChanged`.
pub type ConfigChanged = ConfigChangedParams;

impl ConfigChangedParams {
    /// Validates `config.changed` params.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_config_file(&self.file) {
            return Err(CtlError::InvalidParams(format!(
                "invalid config file '{}'",
                self.file
            )));
        }
        if self.generation < 1 {
            return Err(CtlError::InvalidParams("generation must be >= 1".into()));
        }
        if !is_valid_blake3_hex(&self.blake3) {
            return Err(CtlError::InvalidParams(format!(
                "invalid blake3 hex '{}'",
                self.blake3
            )));
        }
        if self.changed_keys.len() > 128 {
            return Err(CtlError::InvalidParams(
                "changed_keys exceeds maxItems 128".into(),
            ));
        }
        validate_optional_client_id(self.origin_client_id.as_deref(), "origin_client_id")?;
        if let Some(ref bid) = self.batch_id
            && !is_valid_job_id(bid)
        {
            return Err(CtlError::InvalidParams(format!("invalid batch_id '{bid}'")));
        }
        validate_optional_hub_epoch(self.hub_epoch)?;
        validate_peering_notification(self.origin_host.as_deref(), self.hop_count, None)?;
        Ok(())
    }
}

/// Reason `owod` is broadcasting `hub.draining` (`update.schema.json#/$defs/hubDrainingReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HubDrainingReason {
    SelfUpdate,
    DaemonDrain,
    VersionMismatch,
    Shutdown,
}

/// Socket handoff mechanism used when `owod` drains (`update.schema.json#/$defs/hubHandoffMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HubHandoffMode {
    LaunchdFd,
    SelfBound,
}

/// `hub.draining` notification params (`update.schema.json#/$defs/hubDrainingParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubDrainingParams {
    pub target_version: String,
    pub reason: HubDrainingReason,
    pub deadline_ms: u64,
    pub reconnect_after_ms: u64,
    pub handoff_mode: HubHandoffMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

/// Alias matching the issue/spec short name `HubDraining`.
pub type HubDraining = HubDrainingParams;

impl HubDrainingParams {
    /// Validates `hub.draining` params against `update.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.target_version.is_empty() || self.target_version.len() > 64 {
            return Err(CtlError::InvalidParams(
                "target_version length must be 1..=64".into(),
            ));
        }
        if !(500..=30_000).contains(&self.deadline_ms) {
            return Err(CtlError::InvalidParams(format!(
                "hub.draining deadline_ms {} outside 500..=30000",
                self.deadline_ms
            )));
        }
        if !(50..=10_000).contains(&self.reconnect_after_ms) {
            return Err(CtlError::InvalidParams(format!(
                "hub.draining reconnect_after_ms {} outside 50..=10000",
                self.reconnect_after_ms
            )));
        }
        validate_optional_hub_epoch(self.hub_epoch)?;
        Ok(())
    }
}

/// `event.emit` notification params (`event.schema.json#/$defs/eventEmitParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEmitParams {
    pub topic: String,
    pub source_service: String,
    pub payload: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop_count: Option<u8>,
}

/// Alias matching the issue/spec short name `EventEmit`.
pub type EventEmit = EventEmitParams;

impl EventEmitParams {
    /// Validates `event.emit` params including open-world topic syntax and the `<= 4_096` B payload cap.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_event_topic(&self.topic) {
            return Err(CtlError::InvalidParams(format!(
                "invalid event topic '{}'",
                self.topic
            )));
        }
        if !is_valid_service_id(&self.source_service) {
            return Err(CtlError::InvalidParams(format!(
                "invalid source_service '{}'",
                self.source_service
            )));
        }
        validate_optional_hub_epoch(self.hub_epoch)?;
        validate_peering_notification(self.origin_host.as_deref(), self.hop_count, None)?;
        validate_payload_size(&self.payload, MAX_EVENT_PAYLOAD_BYTES)
    }
}

/// `event.subscribe` / `event.unsubscribe` params (`event.schema.json#/$defs/eventSubscribeParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSubscribeParams {
    pub topics: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Alias matching the issue/spec short name `EventSubscribe`.
pub type EventSubscribe = EventSubscribeParams;

impl EventSubscribeParams {
    /// Validates topic count, uniqueness, allowlisted pattern syntax, and optional replay epoch.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.topics.is_empty() || self.topics.len() > 32 {
            return Err(CtlError::InvalidParams(
                "topics length must be 1..=32".into(),
            ));
        }
        for (idx, topic) in self.topics.iter().enumerate() {
            if !is_valid_topic_pattern(topic) {
                return Err(CtlError::InvalidParams(format!(
                    "invalid topic pattern '{topic}'"
                )));
            }
            if self.topics[idx + 1..].contains(topic) {
                return Err(CtlError::InvalidParams(format!(
                    "duplicate topic pattern '{topic}'"
                )));
            }
        }
        validate_optional_hub_epoch(self.hub_epoch)?;
        Ok(())
    }
}

/// `event.subscribe` / `event.unsubscribe` result (`event.schema.json#/$defs/eventSubscribeResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSubscribeResult {
    pub subscribed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

impl EventSubscribeResult {
    /// Validates `event.subscribe` result fields.
    pub fn validate(&self) -> Result<(), CtlError> {
        validate_optional_hub_epoch(self.hub_epoch)?;
        Ok(())
    }
}

/// `event.lagged` notification params (`event.schema.json#/$defs/eventLaggedParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventLaggedParams {
    pub dropped_count: u64,
    pub next_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

/// Standardized 6-state product summary badge (`state.schema.json#/$defs/summaryState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SummaryState {
    Idle,
    Thinking,
    Working,
    Happy,
    Alert,
    Sleeping,
}

/// Retained live `StateTable` entry (`state.schema.json#/$defs/stateEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateEntry {
    pub service_id: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_state: Option<SummaryState>,
    pub payload: Map<String, Value>,
    pub updated_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
}

impl StateEntry {
    /// Validates `StateEntry` fields and enforces the `<= 4_096` B payload cap.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if !is_valid_state_key(&self.key) {
            return Err(CtlError::InvalidParams(format!(
                "invalid state key '{}'",
                self.key
            )));
        }
        validate_optional_concrete_host_id(self.host_id.as_deref())?;
        validate_payload_size(&self.payload, MAX_STATE_PAYLOAD_BYTES)
    }
}

/// `state.publish` request/notify params (`state.schema.json#/$defs/statePublishParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatePublishParams {
    pub service_id: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_state: Option<SummaryState>,
    pub payload: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
}

/// Alias matching the issue/spec short name `StatePublish`.
pub type StatePublish = StatePublishParams;

impl StatePublishParams {
    /// Validates `state.publish` params including the `<= 4_096` B payload cap.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if !is_valid_state_key(&self.key) {
            return Err(CtlError::InvalidParams(format!(
                "invalid state key '{}'",
                self.key
            )));
        }
        validate_optional_concrete_host_id(self.host_id.as_deref())?;
        validate_payload_size(&self.payload, MAX_STATE_PAYLOAD_BYTES)
    }
}

/// `state.get` request params (`state.schema.json#/$defs/stateGetParams`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
}

/// Alias matching the issue/spec short name `StateGet`.
pub type StateGet = StateGetParams;

impl StateGetParams {
    /// Validates optional `state.get` filter fields.
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Some(ref svc) = self.service_id
            && !is_valid_service_id(svc)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{svc}'"
            )));
        }
        if let Some(ref key) = self.key
            && !is_valid_state_key(key)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid state key '{key}'"
            )));
        }
        validate_optional_query_host_id(self.host_id.as_deref())?;
        Ok(())
    }
}

/// `state.get` response result (`state.schema.json#/$defs/stateGetResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateGetResult {
    pub entries: Vec<StateEntry>,
}

impl StateGetResult {
    /// Validates `state.get` result size and each retained `StateEntry`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.entries.len() > 256 {
            return Err(CtlError::InvalidParams(
                "state.get entries exceeds maxItems 256".into(),
            ));
        }
        for entry in &self.entries {
            entry.validate()?;
        }
        Ok(())
    }
}

/// `state.watch` request params (`state.schema.json#/$defs/stateWatchParams`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateWatchParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
}

/// Alias matching the issue/spec short name `StateWatch`.
pub type StateWatch = StateWatchParams;

impl StateWatchParams {
    /// Validates optional `state.watch` filter and replay cursor fields.
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Some(ref svc) = self.service_id
            && !is_valid_service_id(svc)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{svc}'"
            )));
        }
        if let Some(ref key) = self.key
            && !is_valid_state_key(key)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid state key '{key}'"
            )));
        }
        validate_optional_query_host_id(self.host_id.as_deref())?;
        validate_optional_hub_epoch(self.hub_epoch)?;
        Ok(())
    }
}

/// `state.watch` response result (`state.schema.json#/$defs/stateWatchResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateWatchResult {
    pub subscribed: bool,
    pub snapshot: Vec<StateEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

impl StateWatchResult {
    /// Validates `state.watch` result snapshot size and each retained `StateEntry`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.snapshot.len() > 256 {
            return Err(CtlError::InvalidParams(
                "state.watch snapshot exceeds maxItems 256".into(),
            ));
        }
        validate_optional_hub_epoch(self.hub_epoch)?;
        for entry in &self.snapshot {
            entry.validate()?;
        }
        Ok(())
    }
}

/// `state.delta` notification params (`state.schema.json#/$defs/stateDeltaParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateDeltaParams {
    pub service_id: String,
    pub key: String,
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_state: Option<SummaryState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Map<String, Value>>,
    pub updated_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop_count: Option<u8>,
}

/// Alias matching the issue/spec short name `StateDelta`.
pub type StateDelta = StateDeltaParams;

impl StateDeltaParams {
    /// Validates `state.delta` params including the `<= 4_096` B payload cap when present.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if !is_valid_state_key(&self.key) {
            return Err(CtlError::InvalidParams(format!(
                "invalid state key '{}'",
                self.key
            )));
        }
        validate_optional_concrete_host_id(self.host_id.as_deref())?;
        validate_optional_hub_epoch(self.hub_epoch)?;
        validate_optional_client_id(self.origin_client_id.as_deref(), "origin_client_id")?;
        validate_peering_notification(self.origin_host.as_deref(), self.hop_count, None)?;
        if let Some(ref payload) = self.payload {
            validate_payload_size(payload, MAX_STATE_PAYLOAD_BYTES)?;
        }
        Ok(())
    }
}


/// Validates an opaque job or artifact identifier (`^[a-z0-9][a-z0-9_-]{0,63}$`).
#[must_use]
pub fn is_valid_job_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Validates an opaque `ArtifactRef.artifact_id` (`^[a-z0-9][a-z0-9_-]{0,63}$`).
#[must_use]
pub fn is_valid_artifact_id(s: &str) -> bool {
    is_valid_job_id(s)
}

/// Validates a normalized MIME type (`^[a-z0-9!#$&^_.+-]{1,64}/[a-z0-9!#$&^_.+-]{1,64}$`).
#[must_use]
pub fn is_valid_mime_type(s: &str) -> bool {
    let Some((major, minor)) = s.split_once('/') else {
        return false;
    };
    if minor.contains('/') {
        return false;
    }
    let valid_part = |p: &str| {
        !p.is_empty()
            && p.len() <= 64
            && p.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-')
            })
    };
    valid_part(major) && valid_part(minor)
}

/// Validates an `ArtifactRef.path`: non-empty, `2..=1024` bytes, absolute (`/`-prefixed,
/// never bare `"/"`, `"//"`, or trailing-slash directory path), zero NUL/control/DEL bytes,
/// and zero `..` path traversal segments.
pub fn validate_artifact_path(path: &str) -> Result<(), CtlError> {
    if path.len() < 2 || path.len() > 1024 {
        return Err(CtlError::InvalidParams(
            "artifact_ref.path length must be 2..=1024 bytes".into(),
        ));
    }
    if !path.starts_with('/') || path.ends_with('/') {
        return Err(CtlError::InvalidParams(format!(
            "artifact_ref.path '{path}' must be an absolute file path"
        )));
    }
    if path.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(CtlError::InvalidParams(
            "artifact_ref.path must not contain NUL or control bytes".into(),
        ));
    }
    if path.split('/').any(|seg| seg == "..") {
        return Err(CtlError::InvalidParams(format!(
            "artifact_ref.path '{path}' must not contain '..' traversal segments"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// G5: Unified ArtifactRef (`artifact.schema.json#/$defs/artifactRef`)
// ---------------------------------------------------------------------------

/// Open artifact classification for unified v2 [`ArtifactRef`] handles.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArtifactKind {
    Screenshot,
    Audio,
    Model,
    Log,
    Blob,
    Unknown(String),
}

open_str_enum!(ArtifactKind {
    Screenshot => "screenshot",
    Audio => "audio",
    Model => "model",
    Log => "log",
    Blob => "blob",
});

/// Unified control-plane metadata handle pointing to a local `0600`/`0700` artifact file
/// (`artifact.schema.json#/$defs/artifactRef` + v2 `host_id`/`kind`/`extra`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub path: String,
    pub mime_type: String,
    pub byte_len: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ArtifactKind>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl ArtifactRef {
    /// Validates `ArtifactRef` invariants (non-empty absolute path without `..`, valid sha256 hex,
    /// valid artifact_id, mime_type, and optional `host_id`).
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_artifact_id(&self.artifact_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid artifact_id '{}'",
                self.artifact_id
            )));
        }
        validate_artifact_path(&self.path)?;
        if !is_valid_mime_type(&self.mime_type) {
            return Err(CtlError::InvalidParams(format!(
                "invalid mime_type '{}'",
                self.mime_type
            )));
        }
        if !is_valid_sha256_hex(&self.sha256) {
            return Err(CtlError::InvalidParams(format!(
                "invalid artifact sha256 '{}'",
                self.sha256
            )));
        }
        validate_optional_concrete_host_id(self.host_id.as_deref())?;
        if let Some(ref kind) = self.kind {
            kind.validate()?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// G1: config.set & config.validate (`theme-config.schema.json` + v2 multi-key KV)
// ---------------------------------------------------------------------------

/// Single key/value write inside an atomic multi-key v2 `config.set` batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSetEntry {
    pub key: String,
    pub value: Value,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl ConfigSetEntry {
    /// Validates the dotted config key syntax.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_config_key(&self.key) {
            return Err(CtlError::InvalidParams(format!(
                "invalid config key '{}'",
                self.key
            )));
        }
        Ok(())
    }
}

/// `config.set` request params supporting both v2 echo-free multi-key KV writes
/// (`entries[]`, `client_id`, `expected_rev`, `batch_id`) and legacy file-based `patch`/`config`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<ConfigSetEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_token: Option<String>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Alias matching the spec short name `ConfigSet`.
pub type ConfigSet = ConfigSetParams;

impl ConfigSetParams {
    /// Validates `config.set` params: mutually exclusive `entries` vs `patch` vs `config`,
    /// valid `file` when required/present, unique valid entry keys, `client_id`, `batch_id`,
    /// optional `idempotency_key`, and optional `approval_token`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Some(ref f) = self.file
            && !is_valid_config_file(f)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid config file '{f}'"
            )));
        }
        let has_entries = !self.entries.is_empty();
        let mode_count = usize::from(self.patch.is_some())
            + usize::from(self.config.is_some())
            + usize::from(has_entries);
        if mode_count == 0 {
            return Err(CtlError::InvalidParams(
                "config.set requires exactly one of 'entries', 'patch', or 'config'".into(),
            ));
        }
        if mode_count > 1 {
            return Err(CtlError::InvalidParams(
                "config.set must supply only one of 'entries', 'patch', or 'config'".into(),
            ));
        }
        if (self.patch.is_some() || self.config.is_some()) && self.file.is_none() {
            return Err(CtlError::InvalidParams(
                "config.set with 'patch' or 'config' requires 'file'".into(),
            ));
        }
        if has_entries {
            if self.entries.len() > 128 {
                return Err(CtlError::InvalidParams(
                    "config.set entries exceeds maxItems 128".into(),
                ));
            }
            let mut seen = HashSet::with_capacity(self.entries.len());
            for entry in &self.entries {
                entry.validate()?;
                if !seen.insert(entry.key.as_str()) {
                    return Err(CtlError::InvalidParams(format!(
                        "duplicate config.set entry key '{}'",
                        entry.key
                    )));
                }
            }
        }
        validate_optional_client_id(self.client_id.as_deref(), "client_id")?;
        if let Some(ref bid) = self.batch_id
            && !is_valid_job_id(bid)
        {
            return Err(CtlError::InvalidParams(format!("invalid batch_id '{bid}'")));
        }
        if let Some(ref key) = self.idempotency_key {
            crate::operate::validate_idempotency_key(key)?;
        }
        if let Some(ref token) = self.approval_token
            && !is_valid_approval_id(token)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid approval_token '{token}'"
            )));
        }
        Ok(())
    }
}

/// `config.set` response result (`theme-config.schema.json#/$defs/configSetResult` + v2 rev/echo fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSetResult {
    pub file: String,
    pub generation: u64,
    pub blake3: String,
    pub changed_keys: Vec<String>,
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notified_services: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_client_id: Option<String>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl ConfigSetResult {
    /// Validates `config.set` result fields.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_config_file(&self.file) {
            return Err(CtlError::InvalidParams(format!(
                "invalid config file '{}'",
                self.file
            )));
        }
        if !is_valid_blake3_hex(&self.blake3) {
            return Err(CtlError::InvalidParams(format!(
                "invalid blake3 '{}'",
                self.blake3
            )));
        }
        if self.changed_keys.len() > 128 {
            return Err(CtlError::InvalidParams(
                "changed_keys exceeds maxItems 128".into(),
            ));
        }
        for key in &self.changed_keys {
            if key.is_empty() || key.len() > 128 {
                return Err(CtlError::InvalidParams(format!(
                    "changed_key '{key}' length outside 1..=128"
                )));
            }
        }
        if self.notified_services.len() > 64 {
            return Err(CtlError::InvalidParams(
                "notified_services exceeds maxItems 64".into(),
            ));
        }
        for svc in &self.notified_services {
            if !is_valid_service_id(svc) {
                return Err(CtlError::InvalidParams(format!(
                    "invalid notified service_id '{svc}'"
                )));
            }
        }
        if let Some(ref bid) = self.batch_id
            && !is_valid_job_id(bid)
        {
            return Err(CtlError::InvalidParams(format!("invalid batch_id '{bid}'")));
        }
        validate_optional_client_id(self.origin_client_id.as_deref(), "origin_client_id")?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// G4: Component Lifecycle (`component.schema.json`)
// ---------------------------------------------------------------------------

/// Observed runtime lifecycle state of a component (`component.schema.json#/$defs/componentState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ComponentState {
    Running,
    Stopped,
    Starting,
    Stopping,
    Failed,
    NotInstalled,
}

/// Discovered component record (`component.schema.json#/$defs/componentInfo`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentInfo {
    pub service_id: String,
    pub display_name: String,
    pub state: ComponentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub cold_start_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    /// Kernel-stamped MCP catalog trust. Clients MUST ignore self-asserted flags.
    #[serde(default)]
    pub kernel_trust: KernelTrust,
}

impl ComponentInfo {
    /// Validates a component info record.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        let name_len = self.display_name.chars().count();
        if name_len == 0 || name_len > 64 {
            return Err(CtlError::InvalidParams(format!(
                "display_name length {name_len} outside 1..=64"
            )));
        }
        if let Some(ref version) = self.version {
            let ver_len = version.chars().count();
            if ver_len == 0 || ver_len > 64 {
                return Err(CtlError::InvalidParams(format!(
                    "component version length {ver_len} outside 1..=64"
                )));
            }
        }
        if let Some(pid) = self.pid
            && pid == 0
        {
            return Err(CtlError::InvalidParams("component pid must be >= 1".into()));
        }
        if let Some(ref mp) = self.manifest_path
            && (mp.is_empty() || mp.len() > 512)
        {
            return Err(CtlError::InvalidParams(
                "manifest_path length outside 1..=512".into(),
            ));
        }
        Ok(())
    }
}

/// `component.list` request params (`component.schema.json#/$defs/componentListParams`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentListParams {
    #[serde(default = "default_true")]
    pub include_stopped: bool,
}

const fn default_true() -> bool {
    true
}

impl Default for ComponentListParams {
    fn default() -> Self {
        Self {
            include_stopped: true,
        }
    }
}

/// Alias matching the spec short name `ComponentList`.
pub type ComponentList = ComponentListParams;

/// `component.list` response result (`component.schema.json#/$defs/componentListResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentListResult {
    pub components: Vec<ComponentInfo>,
}

impl ComponentListResult {
    /// Validates `component.list` result fields.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.components.len() > 64 {
            return Err(CtlError::InvalidParams(
                "components exceeds maxItems 64".into(),
            ));
        }
        for comp in &self.components {
            comp.validate()?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// v2 Shared DTOs: Capture, Inject, Draw, Audio, StreamOpen, RpcCancel
// ---------------------------------------------------------------------------

const fn default_one_u8() -> u8 {
    1
}

/// Bounding rectangle returned by `<surface>.capture` for mechanical layout-invariant checks
/// (`CHARTER.md` §9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutRect {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl LayoutRect {
    /// Validates finite geometry, non-negative dimensions, and printable `id`/`kind`.
    pub fn validate(&self) -> Result<(), CtlError> {
        validate_printable_field(&self.id, "layout_rect.id", 128)?;
        if let Some(ref kind) = self.kind {
            validate_printable_field(kind, "layout_rect.kind", 64)?;
        }
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.width.is_finite()
            || !self.height.is_finite()
        {
            return Err(CtlError::InvalidParams(format!(
                "layout_rect '{}' coordinates must be finite",
                self.id
            )));
        }
        if self.width < 0.0 || self.height < 0.0 {
            return Err(CtlError::InvalidParams(format!(
                "layout_rect '{}' width/height must be >= 0",
                self.id
            )));
        }
        Ok(())
    }
}

/// Shared request DTO for `<surface>.capture` (`CHARTER.md` §9).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CaptureRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(default, alias = "include_layout", skip_serializing_if = "is_false")]
    pub include_layout_rects: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl CaptureRequest {
    /// Validates surface identifier, output path safety, pixel bounds, scale, and `host_id`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Some(ref surf) = self.surface
            && !is_valid_surface_id(surf)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid surface id '{surf}'"
            )));
        }
        if let Some(ref path) = self.out_path {
            validate_artifact_path(path)?;
        }
        if let Some(w) = self.width
            && !(1..=16_384).contains(&w)
        {
            return Err(CtlError::InvalidParams(format!(
                "capture width {w} outside 1..=16384"
            )));
        }
        if let Some(h) = self.height
            && !(1..=16_384).contains(&h)
        {
            return Err(CtlError::InvalidParams(format!(
                "capture height {h} outside 1..=16384"
            )));
        }
        if let Some(sc) = self.scale
            && (!sc.is_finite() || sc <= 0.0 || sc > 8.0)
        {
            return Err(CtlError::InvalidParams(format!(
                "capture scale {sc} must be finite and in (0.0, 8.0]"
            )));
        }
        validate_optional_concrete_host_id(self.host_id.as_deref())
    }
}

/// Shared result DTO returned by `<surface>.capture` (`CHARTER.md` §9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureResult {
    pub png_path: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub sha256: String,
    pub skin: String,
    pub display_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome_style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_scheme: Option<String>,
    pub render_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_rects: Option<Vec<LayoutRect>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ArtifactRef>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl CaptureResult {
    /// Validates `png_path` safety, dimensions, scale, sha256, skin/mode strings, layout rects,
    /// and optional unified [`ArtifactRef`].
    pub fn validate(&self) -> Result<(), CtlError> {
        validate_artifact_path(&self.png_path)?;
        if !(1..=16_384).contains(&self.width) || !(1..=16_384).contains(&self.height) {
            return Err(CtlError::InvalidParams(format!(
                "capture dimensions {}x{} outside 1..=16384",
                self.width, self.height
            )));
        }
        if !self.scale.is_finite() || self.scale <= 0.0 || self.scale > 8.0 {
            return Err(CtlError::InvalidParams(format!(
                "capture scale {} must be finite and in (0.0, 8.0]",
                self.scale
            )));
        }
        if !is_valid_sha256_hex(&self.sha256) {
            return Err(CtlError::InvalidParams(format!(
                "invalid capture sha256 '{}'",
                self.sha256
            )));
        }
        validate_printable_field(&self.skin, "capture skin", 64)?;
        validate_printable_field(&self.display_mode, "capture display_mode", 32)?;
        if let Some(ref chrome_style) = self.chrome_style {
            validate_printable_field(chrome_style, "capture chrome_style", 32)?;
        }
        if let Some(ref slot_mode) = self.slot_mode {
            validate_printable_field(slot_mode, "capture slot_mode", 32)?;
        }
        if let Some(ref color_scheme) = self.color_scheme {
            validate_printable_field(color_scheme, "capture color_scheme", 32)?;
        }
        if let Some(ref rects) = self.layout_rects {
            if rects.len() > 2_048 {
                return Err(CtlError::InvalidParams(
                    "capture layout_rects exceeds maxItems 2048".into(),
                ));
            }
            for rect in rects {
                rect.validate()?;
            }
        }
        if let Some(ref art) = self.artifact {
            art.validate()?;
        }
        Ok(())
    }
}

fn validate_point(x: f64, y: f64) -> Result<(), CtlError> {
    if !x.is_finite() || !y.is_finite() {
        return Err(CtlError::InvalidParams(
            "pointer coordinates must be finite".into(),
        ));
    }
    Ok(())
}

fn validate_key_input(key: &str, modifiers: &[String]) -> Result<(), CtlError> {
    validate_printable_field(key, "key", 64)?;
    if modifiers.len() > 8 {
        return Err(CtlError::InvalidParams(
            "key modifiers exceeds maxItems 8".into(),
        ));
    }
    for m in modifiers {
        validate_printable_field(m, "key modifier", 32)?;
    }
    Ok(())
}

fn validate_optional_pointer_button(button: Option<&str>) -> Result<(), CtlError> {
    if let Some(btn) = button
        && !matches!(btn, "left" | "right" | "middle")
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid pointer button '{btn}' (allowed: left, right, middle)"
        )));
    }
    Ok(())
}

fn validate_optional_target_id(target_id: Option<&str>) -> Result<(), CtlError> {
    if let Some(tid) = target_id {
        validate_printable_field(tid, "target_id", 128)?;
    }
    Ok(())
}

/// Strictly in-process UI/hardware input event accepted by `<surface>.inject` (`CHARTER.md` §9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InjectEvent {
    KeyDown {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
    },
    KeyUp {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
    },
    KeyTap {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
        #[serde(default = "default_one_u8")]
        count: u8,
    },
    KeyHold {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
        duration_ms: u64,
    },
    Text {
        text: String,
    },
    PointerClick {
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
        #[serde(default = "default_one_u8")]
        count: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        meta: bool,
    },
    PointerDown {
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
    },
    PointerMove {
        x: f64,
        y: f64,
    },
    PointerUp {
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
    },
    PointerHold {
        x: f64,
        y: f64,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    DropFiles {
        x: f64,
        y: f64,
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
    },
    AudioFixture {
        path: String,
    },
    HardwareKey {
        key_id: String,
        pressed: bool,
    },
    AdvanceMs {
        ms: u64,
    },
}

impl InjectEvent {
    /// Validates event bounds, finite coordinates, and safe artifact/fixture paths.
    pub fn validate(&self) -> Result<(), CtlError> {
        match self {
            Self::KeyDown { key, modifiers } | Self::KeyUp { key, modifiers } => {
                validate_key_input(key, modifiers)
            }
            Self::KeyTap {
                key,
                modifiers,
                count,
            } => {
                if *count == 0 || *count > 16 {
                    return Err(CtlError::InvalidParams("key_tap count must be 1..=16".into()));
                }
                validate_key_input(key, modifiers)
            }
            Self::KeyHold {
                key,
                modifiers,
                duration_ms,
            } => {
                if *duration_ms == 0 || *duration_ms > 60_000 {
                    return Err(CtlError::InvalidParams(
                        "key_hold duration_ms must be 1..=60000".into(),
                    ));
                }
                validate_key_input(key, modifiers)
            }
            Self::Text { text } => {
                if text.is_empty() || text.len() > 4_096 {
                    return Err(CtlError::InvalidParams(
                        "inject text length must be 1..=4096 bytes".into(),
                    ));
                }
                if text.as_bytes().contains(&0) {
                    return Err(CtlError::InvalidParams(
                        "inject text must not contain NUL bytes".into(),
                    ));
                }
                Ok(())
            }
            Self::PointerClick {
                x,
                y,
                button,
                count,
                target_id,
                ..
            } => {
                validate_point(*x, *y)?;
                validate_optional_pointer_button(button.as_deref())?;
                validate_optional_target_id(target_id.as_deref())?;
                if *count == 0 || *count > 16 {
                    return Err(CtlError::InvalidParams(
                        "pointer_click count must be 1..=16".into(),
                    ));
                }
                Ok(())
            }
            Self::PointerDown {
                x,
                y,
                button,
                target_id,
            } => {
                validate_point(*x, *y)?;
                validate_optional_pointer_button(button.as_deref())?;
                validate_optional_target_id(target_id.as_deref())
            }
            Self::PointerMove { x, y } => validate_point(*x, *y),
            Self::PointerUp { x, y, button } => {
                validate_point(*x, *y)?;
                validate_optional_pointer_button(button.as_deref())
            }
            Self::PointerHold {
                x,
                y,
                duration_ms,
                button,
                target_id,
            } => {
                validate_point(*x, *y)?;
                validate_optional_pointer_button(button.as_deref())?;
                validate_optional_target_id(target_id.as_deref())?;
                if *duration_ms == 0 || *duration_ms > 60_000 {
                    return Err(CtlError::InvalidParams(
                        "pointer_hold duration_ms must be 1..=60000".into(),
                    ));
                }
                Ok(())
            }
            Self::Scroll { x, y, dx, dy } => {
                validate_point(*x, *y)?;
                validate_point(*dx, *dy)
            }
            Self::DropFiles {
                x,
                y,
                paths,
                target_id,
            } => {
                validate_point(*x, *y)?;
                validate_optional_target_id(target_id.as_deref())?;
                if paths.is_empty() || paths.len() > 64 {
                    return Err(CtlError::InvalidParams(
                        "drop_files paths length must be 1..=64".into(),
                    ));
                }
                for p in paths {
                    validate_artifact_path(p)?;
                }
                Ok(())
            }
            Self::AudioFixture { path } => validate_artifact_path(path),
            Self::HardwareKey { key_id, pressed: _ } => {
                if !is_valid_state_key(key_id) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid hardware key_id '{key_id}'"
                    )));
                }
                Ok(())
            }
            Self::AdvanceMs { ms } => {
                if *ms == 0 || *ms > 3_600_000 {
                    return Err(CtlError::InvalidParams(
                        "advance_ms must be 1..=3600000".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Batchable request wrapper for `<surface>.inject` (`CHARTER.md` §9).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InjectBatchParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    pub events: Vec<InjectEvent>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl InjectBatchParams {
    /// Validates optional surface ID and every event in the batch (`1..=256`).
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Some(ref surf) = self.surface
            && !is_valid_surface_id(surf)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid surface id '{surf}'"
            )));
        }
        if self.events.is_empty() || self.events.len() > 256 {
            return Err(CtlError::InvalidParams(
                "inject events length must be 1..=256".into(),
            ));
        }
        for ev in &self.events {
            ev.validate()?;
        }
        Ok(())
    }
}

/// Shared hardware display draw command for `OwO Terminal` (`600×450` RGB565, `CHARTER.md` §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DrawCmd {
    Clear {
        color_rgb565: u16,
    },
    FillRect {
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        color_rgb565: u16,
    },
    DrawRect {
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        color_rgb565: u16,
        #[serde(default = "default_one_u8")]
        stroke_px: u8,
    },
    BlitAsset {
        asset_blake3: String,
        x: i16,
        y: i16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        src_x: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        src_y: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u16>,
    },
    DrawText {
        x: i16,
        y: i16,
        text: String,
        color_rgb565: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<u8>,
    },
    SetBrightness {
        level: u8,
    },
    Present,
}

impl DrawCmd {
    /// Validates `DrawCmd` invariants (BLAKE3 digest, non-empty text, stroke/scale >= 1).
    pub fn validate(&self) -> Result<(), CtlError> {
        match self {
            Self::DrawRect { stroke_px, .. } => {
                if *stroke_px == 0 {
                    return Err(CtlError::InvalidParams(
                        "draw_rect stroke_px must be >= 1".into(),
                    ));
                }
                Ok(())
            }
            Self::BlitAsset { asset_blake3, .. } => {
                if !is_valid_blake3_hex(asset_blake3) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid blit asset_blake3 '{asset_blake3}'"
                    )));
                }
                Ok(())
            }
            Self::DrawText { text, scale, .. } => {
                if text.is_empty() || text.len() > 256 {
                    return Err(CtlError::InvalidParams(
                        "draw_text length must be 1..=256 bytes".into(),
                    ));
                }
                if text.as_bytes().contains(&0) {
                    return Err(CtlError::InvalidParams(
                        "draw_text must not contain NUL bytes".into(),
                    ));
                }
                if *scale == Some(0) {
                    return Err(CtlError::InvalidParams(
                        "draw_text scale must be >= 1".into(),
                    ));
                }
                Ok(())
            }
            Self::Clear { .. }
            | Self::FillRect { .. }
            | Self::SetBrightness { .. }
            | Self::Present => Ok(()),
        }
    }
}

/// Shared cross-surface audio command DTO (`CHARTER.md` §5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AudioCmd {
    PlayCue {
        cue_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gain: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pack_id: Option<String>,
    },
    PlayTone {
        freq_hz: u16,
        duration_ms: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gain: Option<f32>,
    },
    Stop {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cue_id: Option<String>,
    },
    SetMute {
        muted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    SetVolume {
        volume: f32,
    },
}

fn validate_unit_gain(value: f32, field: &str) -> Result<(), CtlError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(CtlError::InvalidParams(format!(
            "audio {field} {value} must be finite and in 0.0..=1.0"
        )));
    }
    Ok(())
}

impl AudioCmd {
    /// Validates `AudioCmd` ranges (audible frequency, positive duration, normalized gain/volume).
    pub fn validate(&self) -> Result<(), CtlError> {
        match self {
            Self::PlayCue {
                cue_id,
                gain,
                pack_id,
            } => {
                if !is_valid_state_key(cue_id) {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid audio cue_id '{cue_id}'"
                    )));
                }
                if let Some(g) = *gain {
                    validate_unit_gain(g, "gain")?;
                }
                if let Some(ref pack) = *pack_id
                    && !is_valid_audio_pack_id(pack)
                {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid audio pack_id '{pack}'"
                    )));
                }
                Ok(())
            }
            Self::PlayTone {
                freq_hz,
                duration_ms,
                gain,
            } => {
                if !(20..=20_000).contains(freq_hz) {
                    return Err(CtlError::InvalidParams(format!(
                        "audio play_tone freq_hz {freq_hz} outside 20..=20000"
                    )));
                }
                if !(1..=10_000).contains(duration_ms) {
                    return Err(CtlError::InvalidParams(format!(
                        "audio play_tone duration_ms {duration_ms} outside 1..=10000"
                    )));
                }
                if let Some(g) = *gain {
                    validate_unit_gain(g, "gain")?;
                }
                Ok(())
            }
            Self::Stop { cue_id } => {
                if let Some(ref cue) = *cue_id
                    && !is_valid_state_key(cue)
                {
                    return Err(CtlError::InvalidParams(format!(
                        "invalid audio cue_id '{cue}'"
                    )));
                }
                Ok(())
            }
            Self::SetMute { reason, .. } => {
                if let Some(ref r) = *reason {
                    validate_printable_field(r, "audio set_mute reason", 128)?;
                }
                Ok(())
            }
            Self::SetVolume { volume } => validate_unit_gain(*volume, "volume"),
        }
    }
}

/// `stream.open` request params negotiating strictly `fd | shm | inband` (`CHARTER.md` §3, §10.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamOpenParams {
    pub service_id: String,
    pub purpose: String,
    pub transports: Vec<StreamTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fd_kind: Option<StreamFdKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Alias matching the spec short name `StreamOpen`.
pub type StreamOpen = StreamOpenParams;

impl StreamOpenParams {
    /// Validates `stream.open` params, failing closed on legacy side-socket keys, reserved
    /// protocol/hub/identity keys, and oversized `extra` metadata.
    pub fn validate(&self) -> Result<(), CtlError> {
        validate_stream_open_extra(&self.extra, "stream.open")?;
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if !is_valid_state_key(&self.purpose) {
            return Err(CtlError::InvalidParams(format!(
                "invalid stream purpose '{}'",
                self.purpose
            )));
        }
        if self.transports.is_empty() || self.transports.len() > 8 {
            return Err(CtlError::InvalidParams(
                "stream.open transports length must be 1..=8".into(),
            ));
        }
        for (idx, t) in self.transports.iter().enumerate() {
            t.validate()?;
            if self.transports[idx + 1..].contains(t) {
                return Err(CtlError::InvalidParams(format!(
                    "duplicate stream transport '{}'",
                    t.as_str()
                )));
            }
        }
        if self.fd_kind.is_some()
            && !self
                .transports
                .iter()
                .any(|t| matches!(t, StreamTransport::Fd | StreamTransport::Shm))
        {
            return Err(CtlError::InvalidParams(
                "stream.open fd_kind requires 'fd' or 'shm' in transports".into(),
            ));
        }
        if let Some(bytes) = self.max_bytes
            && (bytes == 0 || bytes > MAX_SHM_BYTES as u64)
        {
            return Err(CtlError::InvalidParams(format!(
                "stream.open max_bytes {bytes} outside 1..={MAX_SHM_BYTES}"
            )));
        }
        validate_optional_concrete_host_id(self.host_id.as_deref())
    }
}

/// `stream.open` response result negotiating strictly `fd | shm | inband`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamOpenResult {
    pub stream_id: u32,
    pub transport: StreamTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fd_kind: Option<StreamFdKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_bytes: Option<u64>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl StreamOpenResult {
    /// Validates `stream.open` result invariants (`stream_id >= 1`, no legacy side-socket keys,
    /// consistent `transport`/`fd_kind`/`shm_bytes`).
    pub fn validate(&self) -> Result<(), CtlError> {
        reject_legacy_side_socket_keys(&self.extra, "stream.open result")?;
        if self.stream_id == 0 {
            return Err(CtlError::InvalidParams(
                "stream.open stream_id must be >= 1".into(),
            ));
        }
        self.transport.validate()?;
        match &self.transport {
            StreamTransport::Inband => {
                if self.fd_kind.is_some() {
                    return Err(CtlError::InvalidParams(
                        "inband stream must not declare fd_kind".into(),
                    ));
                }
                if self.shm_bytes.is_some() {
                    return Err(CtlError::InvalidParams(
                        "inband stream must not declare shm_bytes".into(),
                    ));
                }
            }
            StreamTransport::Shm => {
                if let Some(kind) = self.fd_kind
                    && kind != StreamFdKind::Shm
                {
                    return Err(CtlError::InvalidParams(
                        "shm stream fd_kind must be 'shm'".into(),
                    ));
                }
                if let Some(bytes) = self.shm_bytes
                    && (bytes <= SHM_HEADER_BYTES as u64 || bytes > MAX_SHM_BYTES as u64)
                {
                    return Err(CtlError::InvalidParams(format!(
                        "stream.open shm_bytes {bytes} outside {}..={MAX_SHM_BYTES}",
                        SHM_HEADER_BYTES + 1
                    )));
                }
            }
            StreamTransport::Fd => {
                if self.shm_bytes.is_some() && self.fd_kind != Some(StreamFdKind::Shm) {
                    return Err(CtlError::InvalidParams(
                        "fd stream shm_bytes requires fd_kind == 'shm'".into(),
                    ));
                }
                if let Some(bytes) = self.shm_bytes
                    && (bytes <= SHM_HEADER_BYTES as u64 || bytes > MAX_SHM_BYTES as u64)
                {
                    return Err(CtlError::InvalidParams(format!(
                        "stream.open shm_bytes {bytes} outside {}..={MAX_SHM_BYTES}",
                        SHM_HEADER_BYTES + 1
                    )));
                }
            }
            other => {
                return Err(CtlError::stream(
                    ErrorCode::UnsupportedTransport,
                    format!("unsupported stream transport '{}'", other.as_str()),
                ));
            }
        }
        Ok(())
    }
}

/// Wire parameters for hub-to-service `Notify { method: "stream.open", params }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamOpenNotify {
    pub stream_id: u32,
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<StreamTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fd_kind: Option<StreamFdKind>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl StreamOpenNotify {
    /// Validates `stream.open` notification parameters fail-closed (`stream_id >= 1`, valid
    /// `purpose`, consistent `transport`/`fd_kind`, and bounded non-reserved `extra`).
    pub fn validate(&self) -> Result<(), CtlError> {
        validate_stream_open_extra(&self.extra, "stream.open notify")?;
        if self.stream_id == 0 {
            return Err(CtlError::InvalidParams(
                "stream.open notify stream_id must be >= 1".into(),
            ));
        }
        if !is_valid_state_key(&self.purpose) {
            return Err(CtlError::InvalidParams(format!(
                "invalid stream purpose '{}'",
                self.purpose
            )));
        }
        if self.transport.is_none() && self.fd_kind.is_none() {
            return Err(CtlError::InvalidParams(
                "stream.open notify requires transport or fd_kind".into(),
            ));
        }
        if let Some(ref transport) = self.transport {
            transport.validate()?;
            match transport {
                StreamTransport::Inband => {
                    if self.fd_kind.is_some() {
                        return Err(CtlError::InvalidParams(
                            "inband stream.open notify must not declare fd_kind".into(),
                        ));
                    }
                }
                StreamTransport::Shm => {
                    if let Some(kind) = self.fd_kind
                        && kind != StreamFdKind::Shm
                    {
                        return Err(CtlError::InvalidParams(
                            "shm stream.open notify fd_kind must be 'shm'".into(),
                        ));
                    }
                }
                StreamTransport::Fd => {}
                other => {
                    return Err(CtlError::stream(
                        ErrorCode::UnsupportedTransport,
                        format!("unsupported stream transport '{}'", other.as_str()),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Serializes into a JSON object map for an `owo-ctl` `Envelope::Notify`.
    pub fn to_json_map(&self) -> Result<Map<String, Value>, CtlError> {
        self.validate()?;
        let val = serde_json::to_value(self).map_err(|err| {
            CtlError::InvalidFrame(format!("serialize stream.open notify: {err}"))
        })?;
        match val {
            Value::Object(map) => Ok(map),
            _ => Err(CtlError::InvalidFrame(
                "stream.open notify did not serialize to object".into(),
            )),
        }
    }
}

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
    /// Validates `stream.credit` parameters fail-closed (`stream_id >= 1`, `grant_bytes` in
    /// `1..=MAX_CREDIT_WINDOW_BYTES`, and valid peering headers).
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.stream_id == 0 {
            return Err(CtlError::InvalidParams(
                "stream.credit stream_id must be >= 1".into(),
            ));
        }
        if self.grant_bytes == 0 || self.grant_bytes > MAX_CREDIT_WINDOW_BYTES {
            return Err(CtlError::InvalidParams(format!(
                "stream.credit grant_bytes {} outside 1..={MAX_CREDIT_WINDOW_BYTES}",
                self.grant_bytes
            )));
        }
        validate_peering_notification(self.origin_host.as_deref(), self.hop_count, None)?;
        Ok(())
    }

    /// Serializes into a JSON object map for an `owo-ctl` `Envelope::Notify`.
    pub fn to_json_map(&self) -> Result<Map<String, Value>, CtlError> {
        self.validate()?;
        let val = serde_json::to_value(self).map_err(|err| {
            CtlError::InvalidFrame(format!("serialize stream.credit params: {err}"))
        })?;
        match val {
            Value::Object(map) => Ok(map),
            _ => Err(CtlError::InvalidFrame(
                "stream.credit params did not serialize to object".into(),
            )),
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
    /// Validates `stream.close` parameters fail-closed (`stream_id >= 1`, bounded printable
    /// `reason`, and valid peering headers).
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.stream_id == 0 {
            return Err(CtlError::InvalidParams(
                "stream.close stream_id must be >= 1".into(),
            ));
        }
        if let Some(ref reason) = self.reason {
            validate_printable_field(reason, "stream.close reason", 256)?;
        }
        validate_peering_notification(self.origin_host.as_deref(), self.hop_count, None)?;
        Ok(())
    }

    /// Serializes into a JSON object map for an `owo-ctl` `Envelope::Notify`.
    pub fn to_json_map(&self) -> Result<Map<String, Value>, CtlError> {
        self.validate()?;
        let val = serde_json::to_value(self).map_err(|err| {
            CtlError::InvalidFrame(format!("serialize stream.close params: {err}"))
        })?;
        match val {
            Value::Object(map) => Ok(map),
            _ => Err(CtlError::InvalidFrame(
                "stream.close params did not serialize to object".into(),
            )),
        }
    }
}

/// `rpc.cancel` request/notification params for idempotent in-flight request cancellation.
///
/// Accepts both `"target_id"` (canonical) and `"id"` (`v2-master.md` §0a.4 notify shorthand).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcCancelParams {
    #[serde(alias = "id")]
    pub target_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Alias matching the spec short name `RpcCancel`.
pub type RpcCancel = RpcCancelParams;

impl RpcCancelParams {
    /// Validates `rpc.cancel` params (`target_id >= 1`, bounded printable optional reason).
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.target_id == 0 {
            return Err(CtlError::InvalidParams(
                "rpc.cancel target_id must be >= 1".into(),
            ));
        }
        if let Some(ref r) = self.reason {
            validate_printable_field(r, "rpc.cancel reason", 256)?;
        }
        Ok(())
    }
}

/// `rpc.cancel` response result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcCancelResult {
    pub target_id: u64,
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub already_completed: bool,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl RpcCancelResult {
    /// Validates `rpc.cancel` result (`target_id >= 1`).
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.target_id == 0 {
            return Err(CtlError::InvalidParams(
                "rpc.cancel result target_id must be >= 1".into(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// v2 `service.call` & 9 Red-Team Invariants (`v2-master.md` §7.1)
// ---------------------------------------------------------------------------

/// Security-critical v2 `service.call` request params (`deny_unknown_fields` per Invariant #5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceCallParams {
    pub service_id: String,
    pub action: String,
    #[serde(default)]
    pub arguments: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_stack: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_token: Option<String>,
}

/// Alias matching the spec short name `ServiceCall`.
pub type ServiceCall = ServiceCallParams;

impl ServiceCallParams {
    /// Populates a fresh unique `idempotency_key` if none was supplied by the caller, preserving
    /// any caller-supplied key on explicit retry.
    #[must_use]
    pub fn with_auto_idempotency_key(mut self, prefix: &str) -> Self {
        if self.idempotency_key.is_none() {
            self.idempotency_key = Some(crate::operate::generate_idempotency_key(prefix));
        }
        self
    }

    /// Validates `service.call` syntax, `call_stack` cycle/depth guard, `deadline_unix_ms`,
    /// `idempotency_key`, concrete `target_host`, and optional `approval_token`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if self.action.len() > 64 || !is_lower_ident(&self.action) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service.call action '{}'",
                self.action
            )));
        }
        if let Some(ms) = self.timeout_ms
            && !(100..=30_000).contains(&ms)
        {
            return Err(CtlError::InvalidParams(format!(
                "timeout_ms {ms} outside 100..=30000"
            )));
        }
        let _ = validate_call_stack(&self.call_stack, &self.service_id)?;
        if self.deadline_unix_ms == Some(0) {
            return Err(CtlError::InvalidParams(
                "deadline_unix_ms must be >= 1".into(),
            ));
        }
        if let Some(ref key) = self.idempotency_key {
            validate_printable_field(key, "idempotency_key", 128)?;
        }
        validate_optional_concrete_host_id(self.target_host.as_deref())?;
        if let Some(ref token) = self.approval_token
            && !is_valid_approval_id(token)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid approval_token '{token}'"
            )));
        }
        Ok(())
    }
}

/// Red-Team Invariant #1: validates `call_stack` (max 8, valid `service_id` entries, no duplicates,
/// and `target_service` not already present) and returns the next stack with `target_service` pushed.
///
/// Rejects re-entrant cycles and depth overflow fail-closed with [`CtlError::CycleDetected`].
pub fn validate_call_stack(
    call_stack: &[String],
    target_service: &str,
) -> Result<Vec<String>, CtlError> {
    if !is_valid_service_id(target_service) {
        return Err(CtlError::InvalidParams(format!(
            "invalid target service_id '{target_service}'"
        )));
    }
    if call_stack.len() >= MAX_CALL_STACK_DEPTH {
        return Err(CtlError::CycleDetected(format!(
            "call_stack depth {} reached maximum {MAX_CALL_STACK_DEPTH} calling '{target_service}'",
            call_stack.len()
        )));
    }
    let mut seen = HashSet::with_capacity(call_stack.len() + 1);
    for entry in call_stack {
        if !is_valid_service_id(entry) {
            return Err(CtlError::InvalidParams(format!(
                "invalid call_stack service_id '{entry}'"
            )));
        }
        if !seen.insert(entry.as_str()) {
            return Err(CtlError::CycleDetected(format!(
                "duplicate service_id '{entry}' detected inside call_stack"
            )));
        }
    }
    if !seen.insert(target_service) {
        return Err(CtlError::CycleDetected(format!(
            "re-entrant call cycle detected targeting '{target_service}'"
        )));
    }
    let mut next = Vec::with_capacity(call_stack.len() + 1);
    next.extend(call_stack.iter().cloned());
    next.push(target_service.to_owned());
    Ok(next)
}

/// Red-Team Invariant #1: enforces `deadline_unix_ms` expiration and clamps nested timeouts.
///
/// Returns `(effective_timeout_ms, clamped_deadline_unix_ms)` or fails closed with
/// [`CtlError::Timeout`] when `deadline_unix_ms <= now_unix_ms`.
pub fn enforce_call_deadline(
    deadline_unix_ms: Option<u64>,
    requested_timeout_ms: u64,
    now_unix_ms: u64,
) -> Result<(u64, u64), CtlError> {
    if requested_timeout_ms == 0 {
        return Err(CtlError::InvalidParams(
            "requested_timeout_ms must be >= 1".into(),
        ));
    }
    if let Some(deadline) = deadline_unix_ms {
        if deadline == 0 {
            return Err(CtlError::InvalidParams(
                "deadline_unix_ms must be >= 1".into(),
            ));
        }
        if deadline <= now_unix_ms {
            return Err(CtlError::Timeout(format!(
                "request deadline_unix_ms {deadline} expired at {now_unix_ms}"
            )));
        }
        let remaining = deadline - now_unix_ms;
        let effective = requested_timeout_ms.min(remaining);
        Ok((effective, now_unix_ms.saturating_add(effective)))
    } else {
        Ok((
            requested_timeout_ms,
            now_unix_ms.saturating_add(requested_timeout_ms),
        ))
    }
}

/// Red-Team Invariant #1: returns `true` iff `err` represents an availability/transport/timeout
/// fault that should count toward a per-service circuit breaker (`CycleDetected` and caller/policy
/// validation errors are excluded so bad callers or loops never trip a healthy target).
#[must_use]
pub const fn is_circuit_breaker_fault(err: &CtlError) -> bool {
    matches!(err, CtlError::Timeout(_) | CtlError::Io { .. })
        || matches!(err.error_code(), ErrorCode::Timeout | ErrorCode::Unavailable)
}

/// Red-Team Invariant #3: returns `true` iff two JSON config values are canonically equal
/// (independent of object key order), suppressing no-op `config_rev` bumps and broadcasts.
#[must_use]
pub fn is_canonical_noop_config_value(old: &Value, new: &Value) -> bool {
    old == new
}

/// Red-Team Invariant #6: validates peering metadata (`origin_host`, `hop_count <= 1`) on
/// notifications and rejects peering loops (`hop_count > 1`, missing/`"local"` `origin_host` on
/// relayed hops, or relayed bounce back to `local_host_id`).
pub fn validate_peering_notification(
    origin_host: Option<&str>,
    hop_count: Option<u8>,
    local_host_id: Option<&str>,
) -> Result<u8, CtlError> {
    validate_optional_concrete_host_id(origin_host)?;
    let hops = hop_count.unwrap_or(0);
    if hops > MAX_NOTIFICATION_HOP_COUNT {
        return Err(CtlError::CycleDetected(format!(
            "notification hop_count {hops} exceeds peering limit {MAX_NOTIFICATION_HOP_COUNT}"
        )));
    }
    if hops > 0 {
        let Some(origin) = origin_host else {
            return Err(CtlError::InvalidParams(
                "relayed notification (hop_count > 0) requires non-local origin_host".into(),
            ));
        };
        if !is_valid_remote_host_id(origin) {
            return Err(CtlError::InvalidParams(format!(
                "relayed notification origin_host '{origin}' must be a concrete remote host_id"
            )));
        }
        if local_host_id == Some(origin) {
            return Err(CtlError::CycleDetected(format!(
                "peering notification looped back to origin_host '{origin}'"
            )));
        }
    }
    Ok(hops)
}

/// Red-Team Invariant #8: rejects raw plaintext values written to `secret`-typed config keys
/// with [`ErrorCode::SecretRejected`], permitting only `null` (clear) or printable non-empty
/// Keychain references (`"keychain:<ref>"` or `{"keychain_ref": "<ref>"}`).
pub fn validate_secret_config_write(is_redacted_key: bool, value: &Value) -> Result<(), CtlError> {
    if !is_redacted_key || value.is_null() {
        return Ok(());
    }
    let is_valid_ref = |r: &str| {
        !r.trim().is_empty()
            && r.len() <= 256
            && !r.bytes().any(|b| b < 0x20 || b == 0x7F)
    };
    let allowed_ref = match value {
        Value::String(s) => s.strip_prefix("keychain:").is_some_and(is_valid_ref),
        Value::Object(obj) => {
            obj.len() == 1
                && obj
                    .get("keychain_ref")
                    .and_then(Value::as_str)
                    .is_some_and(is_valid_ref)
        }
        _ => false,
    };
    if !allowed_ref {
        return Err(CtlError::stream(
            ErrorCode::SecretRejected,
            "plaintext values are forbidden on secret-typed config keys; store a keychain reference",
        ));
    }
    Ok(())
}

/// Red-Team Invariant #9: enforces `owo` / `owod` / `owo-*` namespace reservation against
/// Developer ID Team ID matching when `enforce_team_id` is enabled (release builds).
pub fn validate_service_namespace_registration(
    service_id: &str,
    peer_signing: Option<&PeerCodeSigningIdentity>,
    required_team_id: Option<&str>,
    enforce_team_id: bool,
) -> Result<(), CtlError> {
    if !is_valid_service_id(service_id) {
        return Err(CtlError::InvalidParams(format!(
            "invalid service_id '{service_id}'"
        )));
    }
    if !enforce_team_id || !is_reserved_owo_service_id(service_id) {
        return Ok(());
    }
    let Some(sig) = peer_signing else {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            format!("reserved service_id '{service_id}' requires verified Team-ID code signing"),
        ));
    };
    if !sig.is_valid || sig.is_adhoc {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            format!("reserved service_id '{service_id}' rejects ad-hoc or invalid code signature"),
        ));
    }
    let expected = required_team_id.filter(|t| !t.is_empty());
    let actual = sig.team_identifier.as_deref().filter(|t| !t.is_empty());
    if expected.is_none() || actual != expected {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            format!("reserved service_id '{service_id}' failed Team-ID ownership check"),
        ));
    }
    Ok(())
}

/// Red-Team Invariant #9 & Functional State Ownership (`CHARTER.md` §3): scopes `role="product"`
/// writes strictly to its own `service_id` (both `target_service_id` and `<service_id>.*` config
/// keys) and denies writes to `mcp-policy` or `display.*`.
pub fn validate_product_write_scope(
    role: PeerRole,
    caller_service_id: Option<&str>,
    target_service_id: Option<&str>,
    config_key: Option<&str>,
) -> Result<(), CtlError> {
    if role != PeerRole::Product {
        return Ok(());
    }
    let Some(caller) = caller_service_id else {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            "unregistered role='product' peer cannot write state or config",
        ));
    };
    if let Some(target) = target_service_id
        && caller != target
    {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            format!("product '{caller}' cannot write outside its own service_id (target '{target}')"),
        ));
    }
    if let Some(key) = config_key {
        if key == "mcp-policy"
            || key.starts_with("mcp-policy.")
            || key == "display"
            || key.starts_with("display.")
        {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!("role='product' is forbidden from writing protected key '{key}'"),
            ));
        }
        let owned = key == caller
            || key
                .strip_prefix(caller)
                .is_some_and(|rest| rest.starts_with('.'));
        if !owned {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!("product '{caller}' cannot write config key '{key}' outside '{caller}.*'"),
            ));
        }
    }
    Ok(())
}

/// Red-Team Invariant #9: enforces per-service connection (`<= 4`) and retained state key (`<= 256`)
/// quotas fail-closed.
pub fn validate_service_quotas(
    active_conns: usize,
    active_keys: usize,
) -> Result<(), CtlError> {
    if active_conns > MAX_CONNS_PER_SERVICE {
        return Err(CtlError::stream(
            ErrorCode::TooManyInflight,
            format!(
                "service connection count {active_conns} exceeds limit {MAX_CONNS_PER_SERVICE}"
            ),
        ));
    }
    if active_keys > MAX_STATE_KEYS_PER_SERVICE {
        return Err(CtlError::stream(
            ErrorCode::TooManyInflight,
            format!(
                "service state key count {active_keys} exceeds limit {MAX_STATE_KEYS_PER_SERVICE}"
            ),
        ));
    }
    Ok(())
}
