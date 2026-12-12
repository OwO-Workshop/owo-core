//! Unified fail-closed error type for `owo-buddyd`.

use std::fmt;
use std::io;
use std::path::PathBuf;

use owo_ctl::{CtlError, ErrorCode, ErrorObject};
use owo_packs::PackError;

/// Fail-closed error type covering control-plane IPC, `buddy.db` persistence,
/// `owo-packs` validation, loop protection, props, audio, and hardware push seams.
#[derive(Debug)]
#[non_exhaustive]
pub enum BuddyError {
    InvalidParams(String),
    NotFound(String),
    Conflict(String),
    Forbidden(String),
    CycleDetected(String),
    SymlinkRefused(PathBuf),
    InsecurePermissions {
        path: PathBuf,
        mode: u32,
        uid: u32,
        expected_uid: u32,
        reason: String,
    },
    InvalidSqliteHeader {
        path: PathBuf,
        reason: String,
    },
    SchemaDowngrade {
        db_path: PathBuf,
        current_version: u32,
        supported_version: u32,
    },
    IntegrityCheckFailed {
        path: PathBuf,
        details: String,
    },
    PackValidation(String),
    Ctl(CtlError),
    Io {
        context: String,
        source: io::Error,
    },
    Sqlite {
        context: String,
        source: rusqlite::Error,
    },
    Json {
        context: String,
        source: serde_json::Error,
    },
    LockPoisoned,
}

impl BuddyError {
    /// Maps this error to its canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidParams(_) | Self::NotFound(_) | Self::PackValidation(_) => {
                ErrorCode::InvalidParams
            }
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::Forbidden(_) => ErrorCode::Forbidden,
            Self::CycleDetected(_) => ErrorCode::CycleDetected,
            Self::SymlinkRefused(_) | Self::InsecurePermissions { .. } => ErrorCode::Unauthorized,
            Self::SchemaDowngrade { .. } => ErrorCode::UnsupportedVersion,
            Self::Ctl(err) => err.error_code(),
            Self::InvalidSqliteHeader { .. }
            | Self::IntegrityCheckFailed { .. }
            | Self::Io { .. }
            | Self::Sqlite { .. }
            | Self::Json { .. }
            | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    /// Converts this error into an `owo-ctl` wire [`ErrorObject`].
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        ErrorObject::new(self.error_code(), self.to_string())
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

    pub fn json(context: impl Into<String>, source: serde_json::Error) -> Self {
        Self::Json {
            context: context.into(),
            source,
        }
    }
}

impl From<CtlError> for BuddyError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

impl From<PackError> for BuddyError {
    fn from(value: PackError) -> Self {
        Self::PackValidation(value.to_string())
    }
}

impl fmt::Display for BuddyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg) => write!(f, "INVALID_PARAMS: {msg}"),
            Self::NotFound(msg) => write!(f, "NOT_FOUND: {msg}"),
            Self::Conflict(msg) => write!(f, "CONFLICT: {msg}"),
            Self::Forbidden(msg) => write!(f, "FORBIDDEN: {msg}"),
            Self::CycleDetected(msg) => write!(f, "CYCLE_DETECTED: {msg}"),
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
                "UNSUPPORTED_VERSION: refusing buddy.db downgrade on '{}' (on-disk v{current_version} > supported v{supported_version})",
                db_path.display()
            ),
            Self::IntegrityCheckFailed { path, details } => {
                write!(
                    f,
                    "buddy.db integrity check failed on '{}': {details}",
                    path.display()
                )
            }
            Self::PackValidation(msg) => write!(f, "pack validation failed: {msg}"),
            Self::Ctl(err) => write!(f, "{err}"),
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
            Self::Sqlite { context, source } => write!(f, "SQLite error ({context}): {source}"),
            Self::Json { context, source } => write!(f, "JSON error ({context}): {source}"),
            Self::LockPoisoned => write!(f, "internal synchronization lock poisoned"),
        }
    }
}

impl std::error::Error for BuddyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ctl(err) => Some(err),
            Self::Io { source, .. } => Some(source),
            Self::Sqlite { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            _ => None,
        }
    }
}
