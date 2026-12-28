//! Canonical `owo-ctl` v2 error codes, forward-tolerant wire error objects, and crate error types.

use std::fmt;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::version::UnsupportedVersionData;

/// Canonical stable `owo-ctl/v1` error codes matching `protocols/owo-ctl/v1/schemas/error.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum ErrorCode {
    InvalidFrame,
    FrameTooLarge,
    JsonDepthExceeded,
    InvalidUtf8,
    HandshakeRequired,
    UnsupportedVersion,
    MethodNotFound,
    InvalidParams,
    Unauthorized,
    PtyAncestryDenied,
    PolicyDenied,
    ApprovalRequired,
    SecretRejected,
    RateLimited,
    TooManyInflight,
    SlowConsumer,
    Timeout,
    Unavailable,
    Conflict,
    LockedByHuman,
    CycleDetected,
    Cancelled,
    Forbidden,
    UnsupportedTransport,
    UnsupportedFeature,
    ResourceExhausted,
    InternalError,
}

impl ErrorCode {
    /// Returns the canonical wire string representation for this error code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidFrame => "INVALID_FRAME",
            Self::FrameTooLarge => "FRAME_TOO_LARGE",
            Self::JsonDepthExceeded => "JSON_DEPTH_EXCEEDED",
            Self::InvalidUtf8 => "INVALID_UTF8",
            Self::HandshakeRequired => "HANDSHAKE_REQUIRED",
            Self::UnsupportedVersion => "UNSUPPORTED_VERSION",
            Self::MethodNotFound => "METHOD_NOT_FOUND",
            Self::InvalidParams => "INVALID_PARAMS",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::PtyAncestryDenied => "PTY_ANCESTRY_DENIED",
            Self::PolicyDenied => "POLICY_DENIED",
            Self::ApprovalRequired => "APPROVAL_REQUIRED",
            Self::SecretRejected => "SECRET_REJECTED",
            Self::RateLimited => "RATE_LIMITED",
            Self::TooManyInflight => "TOO_MANY_INFLIGHT",
            Self::SlowConsumer => "SLOW_CONSUMER",
            Self::Timeout => "TIMEOUT",
            Self::Unavailable => "UNAVAILABLE",
            Self::Conflict => "CONFLICT",
            Self::LockedByHuman => "LOCKED_BY_HUMAN",
            Self::CycleDetected => "CYCLE_DETECTED",
            Self::Cancelled => "CANCELLED",
            Self::Forbidden => "FORBIDDEN",
            Self::UnsupportedTransport => "UNSUPPORTED_TRANSPORT",
            Self::UnsupportedFeature => "UNSUPPORTED_FEATURE",
            Self::ResourceExhausted => "RESOURCE_EXHAUSTED",
            Self::InternalError => "INTERNAL_ERROR",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Maximum accepted `ErrorObject.data.reason` length in bytes.
pub const MAX_ERROR_REASON_BYTES: usize = 64;

/// Forward-tolerant structured error reason serialized into `ErrorObject.data.reason`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorReason {
    /// Hub is inside the boot-reconcile window.
    BootReconciling,
    /// Hub is draining for graceful handoff.
    Draining,
    /// Target service is registered but offline.
    Offline,
    /// Target service is not registered.
    ServiceOffline,
    /// Component manifest is unknown.
    UnknownComponent,
    /// Component exists but cannot be launched.
    NotLaunchable,
    /// Target disconnected before dispatch completed.
    TargetDisconnected,
    /// Cold-start launch failed.
    ColdStartFailed,
    /// Cold-start is not supported for this component.
    ColdStartUnsupported,
    /// Transport closed with unexpected EOF.
    TransportEof,
    /// Unknown or future reason preserved for forward tolerance.
    Unknown(String),
}

impl ErrorReason {
    /// Returns the canonical wire string for this reason.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::BootReconciling => "boot_reconciling",
            Self::Draining => "draining",
            Self::Offline => "offline",
            Self::ServiceOffline => "service_offline",
            Self::UnknownComponent => "unknown_component",
            Self::NotLaunchable => "not_launchable",
            Self::TargetDisconnected => "target_disconnected",
            Self::ColdStartFailed => "cold_start_failed",
            Self::ColdStartUnsupported => "cold_start_unsupported",
            Self::TransportEof => "transport_eof",
            Self::Unknown(raw) => raw.as_str(),
        }
    }

    /// Parses a wire reason, mapping unrecognized tokens to [`ErrorReason::Unknown`].
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "boot_reconciling" => Self::BootReconciling,
            "draining" => Self::Draining,
            "offline" => Self::Offline,
            "service_offline" => Self::ServiceOffline,
            "unknown_component" => Self::UnknownComponent,
            "not_launchable" => Self::NotLaunchable,
            "target_disconnected" => Self::TargetDisconnected,
            "cold_start_failed" => Self::ColdStartFailed,
            "cold_start_unsupported" => Self::ColdStartUnsupported,
            "transport_eof" => Self::TransportEof,
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// Validates unknown reasons: non-empty, `<= 64` bytes, no control characters.
    pub fn validate(&self) -> Result<(), CtlError> {
        if let Self::Unknown(raw) = self {
            if raw.is_empty() || raw.len() > MAX_ERROR_REASON_BYTES {
                return Err(CtlError::InvalidParams(format!(
                    "unknown ErrorReason length must be 1..={MAX_ERROR_REASON_BYTES} bytes"
                )));
            }
            if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
                return Err(CtlError::InvalidParams(
                    "unknown ErrorReason must not contain control bytes".into(),
                ));
            }
        }
        Ok(())
    }
}

impl fmt::Display for ErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ErrorReason {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ErrorReason {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let parsed = Self::parse(&raw);
        parsed.validate().map_err(serde::de::Error::custom)?;
        Ok(parsed)
    }
}

/// Wire error payload returned in failed (`"ok": false`) `owo-ctl` responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorObject {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Map<String, Value>>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl ErrorObject {
    /// Constructs a non-retryable error object with no approval ID or extra metadata.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
            approval_id: None,
            data: None,
            extra: Map::new(),
        }
    }

    /// Marks this error as safely retryable after backoff.
    #[must_use]
    pub const fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// Attaches a Pillar 5 Micro-Approval Card ID (`apr_<16..64 hex>`).
    #[must_use]
    pub fn with_approval_id(mut self, approval_id: impl Into<String>) -> Self {
        self.approval_id = Some(approval_id.into());
        self
    }

    /// Attaches optional structured error metadata.
    #[must_use]
    pub fn with_data(mut self, data: Map<String, Value>) -> Self {
        self.data = Some(data);
        self
    }

    /// Inserts `data.reason` without dropping other structured fields.
    #[must_use]
    pub fn with_reason(mut self, reason: ErrorReason) -> Self {
        let mut data = self.data.take().unwrap_or_default();
        data.insert("reason".into(), Value::String(reason.as_str().to_owned()));
        self.data = Some(data);
        self
    }

    /// Returns the structured `data.reason` when present and valid.
    #[must_use]
    pub fn reason(&self) -> Option<ErrorReason> {
        self.data
            .as_ref()
            .and_then(|data| data.get("reason"))
            .and_then(Value::as_str)
            .map(ErrorReason::parse)
    }

    /// Validates wire constraints from `error.schema.json`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if self.message.is_empty() || self.message.len() > 1024 {
            return Err(CtlError::InvalidParams(
                "error.message length must be 1..=1024 bytes".into(),
            ));
        }
        if let Some(ref approval_id) = self.approval_id
            && !is_valid_approval_id(approval_id)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid approval_id format: {approval_id}"
            )));
        }
        Ok(())
    }
}

/// Validates `^apr_[0-9a-f]{16,64}$`.
#[must_use]
pub fn is_valid_approval_id(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("apr_") else {
        return false;
    };
    (16..=64).contains(&hex.len())
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Unified fail-closed error type for `owo-ctl`.
#[derive(Debug)]
#[non_exhaustive]
pub enum CtlError {
    /// Wire framing violation (zero length, truncated frame, trailing CR/LF, malformed JSON).
    InvalidFrame(String),
    /// Frame or event payload exceeded configured byte cap (rejected before allocation).
    FrameTooLarge { len: usize, max: usize },
    /// JSON nesting depth exceeded `MAX_JSON_DEPTH` (64).
    JsonDepthExceeded { max_depth: usize },
    /// Wire payload was not valid UTF-8.
    InvalidUtf8(String),
    /// Peer sent a non-`hello` frame before completing the mandatory handshake.
    HandshakeRequired,
    /// Protocol version negotiation failed.
    UnsupportedVersion(UnsupportedVersionData),
    /// Schema or parameter validation failure.
    InvalidParams(String),
    /// Socket path failed validation (`SUN_LEN`, NUL/control bytes, or `..` traversal).
    InvalidPath { path: String, reason: String },
    /// Refused to follow a symlink at a socket directory or socket file.
    SymlinkRefused(PathBuf),
    /// Socket directory or file has insecure ownership or permission bits.
    InsecurePermissions {
        path: PathBuf,
        mode: u32,
        uid: u32,
        expected_uid: u32,
        reason: String,
    },
    /// Kernel or code-signing peer verification failed.
    PeerAuth(String),
    /// Peer UID did not match `geteuid()`.
    PeerUidMismatch { peer_uid: u32, expected_uid: u32 },
    /// Peer is a PTY descendant blocked from privileged orchestration.
    PtyAncestryDenied(String),
    /// Re-entrant `service.call` loop detected via `call_stack`.
    CycleDetected(String),
    /// Binary stream transport, `SCM_RIGHTS`, `inband`, or `shm` error.
    Stream { code: ErrorCode, message: String },
    /// Remote peer returned a protocol error response.
    Remote(ErrorObject),
    /// Operation timed out.
    Timeout(String),
    /// Underlying OS or I/O error.
    Io {
        context: String,
        source: io::Error,
    },
    /// Keychain backend error (never embeds raw credential material).
    Keychain {
        context: String,
        details: String,
    },
    /// Internal synchronization lock was poisoned.
    LockPoisoned,
}

impl CtlError {
    /// Maps this error to its canonical `owo-ctl/v1` wire `ErrorCode`.
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidFrame(_) => ErrorCode::InvalidFrame,
            Self::FrameTooLarge { .. } => ErrorCode::FrameTooLarge,
            Self::JsonDepthExceeded { .. } => ErrorCode::JsonDepthExceeded,
            Self::InvalidUtf8(_) => ErrorCode::InvalidUtf8,
            Self::HandshakeRequired => ErrorCode::HandshakeRequired,
            Self::UnsupportedVersion { .. } => ErrorCode::UnsupportedVersion,
            Self::InvalidParams(_) | Self::InvalidPath { .. } => ErrorCode::InvalidParams,
            Self::SymlinkRefused(_)
            | Self::InsecurePermissions { .. }
            | Self::PeerAuth(_)
            | Self::PeerUidMismatch { .. } => ErrorCode::Unauthorized,
            Self::PtyAncestryDenied(_) => ErrorCode::PtyAncestryDenied,
            Self::CycleDetected(_) => ErrorCode::CycleDetected,
            Self::Stream { code, .. } => *code,
            Self::Remote(obj) => obj.code,
            Self::Timeout(_) => ErrorCode::Timeout,
            Self::Io { .. } => ErrorCode::Unavailable,
            Self::Keychain { .. } | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    /// Converts this error into a wire `ErrorObject`.
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        if let Self::Remote(obj) = self {
            return obj.clone();
        }
        let retryable = matches!(self, Self::Timeout(_) | Self::Io { .. });
        let mut msg = self.to_string();
        if msg.len() > 1024 {
            let mut end = 1024;
            while end > 0 && !msg.is_char_boundary(end) {
                end -= 1;
            }
            msg.truncate(end);
        }
        let mut obj = ErrorObject::new(self.error_code(), msg).with_retryable(retryable);
        if let Self::UnsupportedVersion(data) = self {
            obj = obj.with_data(data.to_json_map());
        }
        obj
    }

    /// Wraps a binary stream transport/framing error with an explicit wire [`ErrorCode`].
    #[must_use]
    pub fn stream(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Stream {
            code,
            message: message.into(),
        }
    }

    /// Builds a retryable `Unavailable` error carrying structured `data.reason`.
    #[must_use]
    pub fn unavailable_reason(reason: ErrorReason, message: impl Into<String>) -> Self {
        Self::Remote(
            ErrorObject::new(ErrorCode::Unavailable, message)
                .with_retryable(true)
                .with_reason(reason),
        )
    }

    /// Canonical draining rejection used by every 5-verb dispatch path.
    #[must_use]
    pub fn hub_draining() -> Self {
        Self::unavailable_reason(
            ErrorReason::Draining,
            "hub is draining for graceful handoff; reconnect after backoff",
        )
    }

    /// Wraps an `std::io::Error` with context.
    #[must_use]
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    /// Returns `true` when this error represents a clean peer disconnect
    /// (`UnexpectedEof`, `ConnectionReset`, or `BrokenPipe`).
    #[must_use]
    pub fn is_peer_closed(&self) -> bool {
        matches!(
            self,
            Self::Io { source, .. }
                if matches!(
                    source.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                )
        )
    }
}

impl fmt::Display for CtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFrame(msg) => write!(f, "INVALID_FRAME: {msg}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "FRAME_TOO_LARGE: {len} bytes exceeds {max}-byte cap")
            }
            Self::JsonDepthExceeded { max_depth } => {
                write!(f, "JSON_DEPTH_EXCEEDED: nesting depth exceeded {max_depth}")
            }
            Self::InvalidUtf8(msg) => write!(f, "INVALID_UTF8: {msg}"),
            Self::HandshakeRequired => {
                write!(f, "HANDSHAKE_REQUIRED: hello must be the first frame")
            }
            Self::UnsupportedVersion(data) => write!(
                f,
                "UNSUPPORTED_VERSION: client {} incompatible with server {}..={} (upgrade: {})",
                data.client_version, data.server_min_version, data.server_version, data.upgrade_cmd
            ),
            Self::InvalidParams(msg) => write!(f, "INVALID_PARAMS: {msg}"),
            Self::InvalidPath { path, reason } => {
                write!(f, "invalid socket path '{path}': {reason}")
            }
            Self::SymlinkRefused(path) => {
                write!(f, "refused symlink at '{}'", path.display())
            }
            Self::InsecurePermissions {
                path,
                mode,
                uid,
                expected_uid,
                reason,
            } => write!(
                f,
                "insecure permissions on '{}' (mode={mode:#o}, uid={uid}, expected_uid={expected_uid}): {reason}",
                path.display()
            ),
            Self::PeerAuth(msg) => write!(f, "UNAUTHORIZED: {msg}"),
            Self::PeerUidMismatch {
                peer_uid,
                expected_uid,
            } => write!(
                f,
                "UNAUTHORIZED: peer euid {peer_uid} does not match expected euid {expected_uid}"
            ),
            Self::PtyAncestryDenied(msg) => write!(f, "PTY_ANCESTRY_DENIED: {msg}"),
            Self::CycleDetected(msg) => write!(f, "CYCLE_DETECTED: {msg}"),
            Self::Stream { code, message } => write!(f, "{code}: {message}"),
            Self::Remote(obj) => write!(f, "{}: {}", obj.code, obj.message),
            Self::Timeout(msg) => write!(f, "TIMEOUT: {msg}"),
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
            Self::Keychain { context, details } => {
                write!(f, "keychain error ({context}): {details}")
            }
            Self::LockPoisoned => write!(f, "INTERNAL_ERROR: internal lock poisoned"),
        }
    }
}

impl std::error::Error for CtlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
