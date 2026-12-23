//! Unified fail-closed error types for `owo-authd`, mapped to canonical `owo-ctl` [`ErrorCode`].

use std::fmt;
use std::io;
use std::path::PathBuf;

use owo_ctl::{CtlError, ErrorCode, ErrorObject};
use serde_json::{Map, Value};

/// Unified fail-closed error type for `owo-authd` storage, Keychain, switching, and RPC.
#[derive(Debug)]
#[non_exhaustive]
pub enum AuthError {
    /// Invalid parameter, provider, profile slug, or `host_id`.
    InvalidParams(String),
    /// Requested provider is disabled by `auth.enabled_providers`.
    ProviderDisabled { provider: String },
    /// Raw credential material was supplied to a metadata-only boundary (SQLite, state, or logs).
    SecretRejected { field: String, reason: String },
    /// Tier 2/3 switch requires explicit `auth.switch_confirm` approval before applying.
    ConfirmationRequired {
        handoff_id: String,
        handoff_markdown: String,
    },
    /// Resource not found (profile, handoff, or active reconnect).
    NotFound(String),
    /// Conflicting state transition (already resolved handoff, mismatched switch_id, etc.).
    Conflict(String),
    /// Refused to follow a symlink at a database, directory, backup, or WAL sidecar path.
    SymlinkRefused(PathBuf),
    /// Database directory or file failed owner UID or `0600`/`0700` permission checks.
    InsecurePermissions {
        path: PathBuf,
        mode: u32,
        uid: u32,
        expected_uid: u32,
        reason: String,
    },
    /// File is missing the SQLite 3 header magic or truncated before bytes `[60..64]`.
    InvalidSqliteHeader { path: PathBuf, reason: String },
    /// On-disk `PRAGMA user_version` is newer than this binary supports (fail-closed downgrade).
    SchemaDowngrade {
        db_path: PathBuf,
        current_version: u32,
        supported_version: u32,
    },
    /// `PRAGMA quick_check` or WAL checkpoint verification failed.
    IntegrityCheckFailed { path: PathBuf, details: String },
    /// Keychain backend error (never embeds raw credential material).
    Keychain { context: String, details: String },
    /// Live CLI auth switch command failed (details are sanitized and secret-free).
    CommandFailed { command: String, details: String },
    /// Underlying filesystem error.
    Io { context: String, source: io::Error },
    /// Underlying SQLite error.
    Sqlite {
        context: String,
        source: rusqlite::Error,
    },
    /// JSON serialization/deserialization error.
    Json {
        context: String,
        source: serde_json::Error,
    },
    /// Underlying `owo-ctl` protocol error.
    Ctl(CtlError),
    /// Internal synchronization lock was poisoned.
    LockPoisoned,
}

impl AuthError {
    /// Maps this error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidParams(_) | Self::NotFound(_) => ErrorCode::InvalidParams,
            Self::ProviderDisabled { .. } => ErrorCode::PolicyDenied,
            Self::SecretRejected { .. } => ErrorCode::SecretRejected,
            Self::ConfirmationRequired { .. } => ErrorCode::ApprovalRequired,
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::SymlinkRefused(_) | Self::InsecurePermissions { .. } => ErrorCode::Unauthorized,
            Self::SchemaDowngrade { .. } => ErrorCode::UnsupportedVersion,
            Self::Ctl(err) => err.error_code(),
            Self::InvalidSqliteHeader { .. }
            | Self::IntegrityCheckFailed { .. }
            | Self::Keychain { .. }
            | Self::CommandFailed { .. }
            | Self::Io { .. }
            | Self::Sqlite { .. }
            | Self::Json { .. }
            | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    /// Converts this error into a sanitized wire [`ErrorObject`] (guaranteed secret-free).
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        let mut msg = self.to_string();
        if msg.len() > 1000 {
            let mut end = 1000;
            while end > 0 && !msg.is_char_boundary(end) {
                end -= 1;
            }
            msg.truncate(end);
        }
        let mut obj = ErrorObject::new(self.error_code(), msg);
        if let Self::ConfirmationRequired {
            handoff_id,
            handoff_markdown,
        } = self
        {
            let mut data = Map::new();
            data.insert("handoff_id".to_owned(), Value::String(handoff_id.clone()));
            data.insert(
                "handoff_markdown".to_owned(),
                Value::String(handoff_markdown.clone()),
            );
            data.insert("requires_confirm".to_owned(), Value::Bool(true));
            obj = obj.with_data(data);
        }
        obj
    }

    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn sqlite(context: impl Into<String>, source: rusqlite::Error) -> Self {
        Self::Sqlite {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn json(context: impl Into<String>, source: serde_json::Error) -> Self {
        Self::Json {
            context: context.into(),
            source,
        }
    }
}

impl From<CtlError> for AuthError {
    fn from(value: CtlError) -> Self {
        match value {
            CtlError::Keychain { context, details } => Self::Keychain { context, details },
            CtlError::LockPoisoned => Self::LockPoisoned,
            CtlError::InvalidParams(msg) => Self::InvalidParams(msg),
            CtlError::Stream {
                code: ErrorCode::SecretRejected,
                message,
            } => Self::SecretRejected {
                field: "keychain_ref".to_owned(),
                reason: message,
            },
            other => Self::Ctl(other),
        }
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg) => write!(f, "INVALID_PARAMS: {msg}"),
            Self::ProviderDisabled { provider } => write!(
                f,
                "POLICY_DENIED: provider '{provider}' is disabled in auth.enabled_providers; enable it in Unified Settings or config.set auth.enabled_providers"
            ),
            Self::SecretRejected { field, reason } => {
                write!(f, "SECRET_REJECTED on '{field}': {reason}")
            }
            Self::ConfirmationRequired { handoff_id, .. } => write!(
                f,
                "APPROVAL_REQUIRED: Tier 2/3 switch requires explicit auth.switch_confirm for handoff '{handoff_id}'"
            ),
            Self::NotFound(msg) => write!(f, "NOT_FOUND: {msg}"),
            Self::Conflict(msg) => write!(f, "CONFLICT: {msg}"),
            Self::SymlinkRefused(path) => {
                write!(f, "UNAUTHORIZED: refused symlink at '{}'", path.display())
            }
            Self::InsecurePermissions {
                path,
                mode,
                uid,
                expected_uid,
                reason,
            } => write!(
                f,
                "UNAUTHORIZED: insecure permissions on '{}' (mode={mode:#o}, uid={uid}, expected_uid={expected_uid}): {reason}",
                path.display()
            ),
            Self::InvalidSqliteHeader { path, reason } => {
                write!(f, "invalid SQLite header on '{}': {reason}", path.display())
            }
            Self::SchemaDowngrade {
                db_path,
                current_version,
                supported_version,
            } => write!(
                f,
                "UNSUPPORTED_VERSION: refusing schema downgrade on '{}': on-disk user_version {current_version} > supported {supported_version}",
                db_path.display()
            ),
            Self::IntegrityCheckFailed { path, details } => {
                write!(
                    f,
                    "SQLite integrity check failed on '{}': {details}",
                    path.display()
                )
            }
            Self::Keychain { context, details } => {
                write!(f, "keychain error ({context}): {details}")
            }
            Self::CommandFailed { command, details } => {
                write!(f, "auth command '{command}' failed: {details}")
            }
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
            Self::Sqlite { context, source } => write!(f, "SQLite error ({context}): {source}"),
            Self::Json { context, source } => write!(f, "JSON error ({context}): {source}"),
            Self::Ctl(err) => write!(f, "control-plane error: {err}"),
            Self::LockPoisoned => write!(f, "internal synchronization lock poisoned"),
        }
    }
}

impl std::error::Error for AuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Sqlite { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::Ctl(source) => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_ctl_error_preserves_local_keychain_lock_secret_and_invalid_params_variants() {
        assert!(matches!(
            AuthError::from(CtlError::Keychain {
                context: "load".into(),
                details: "osstatus -1".into(),
            }),
            AuthError::Keychain { .. }
        ));
        assert!(matches!(
            AuthError::from(CtlError::LockPoisoned),
            AuthError::LockPoisoned
        ));
        assert!(matches!(
            AuthError::from(CtlError::InvalidParams("bad tier".into())),
            AuthError::InvalidParams(_)
        ));
        assert!(matches!(
            AuthError::from(CtlError::stream(ErrorCode::SecretRejected, "raw secret")),
            AuthError::SecretRejected { .. }
        ));
        assert!(matches!(
            AuthError::from(CtlError::Timeout("hub".into())),
            AuthError::Ctl(_)
        ));
    }
}
