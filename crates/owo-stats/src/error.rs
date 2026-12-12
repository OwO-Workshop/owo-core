//! Unified error type for `owo-stats` (`service_id = "stats"`).

use std::fmt;
use std::io;

use owo_ctl::{CtlError, ErrorCode, ErrorObject};

/// Domain and runtime error type for `owo-stats`.
#[derive(Debug)]
#[non_exhaustive]
pub enum StatsError {
    /// Invalid caller parameters or out-of-range configuration (e.g. cadence outside `500..=1000 ms`).
    InvalidParams(String),
    /// Unknown `service.call` action name.
    MethodNotFound(String),
    /// Error from OS metrics sampling (`host_statistics`, `sysctl`, etc.).
    Metrics(String),
    /// Error pushing a Tier 0 `fallback` stats card to the hardware sink.
    CardSink(String),
    /// Control-plane `owo-ctl` protocol or transport error.
    Ctl(CtlError),
    /// Underlying OS I/O error (`kqueue`, `poll`, `pipe`, `UnixStream`).
    Io(io::Error),
}

impl StatsError {
    /// Maps this error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidParams(_) => ErrorCode::InvalidParams,
            Self::MethodNotFound(_) => ErrorCode::MethodNotFound,
            Self::CardSink(_) => ErrorCode::Unavailable,
            Self::Ctl(err) => err.error_code(),
            Self::Metrics(_) | Self::Io(_) => ErrorCode::InternalError,
        }
    }

    /// Converts this error into an `owo-ctl` [`ErrorObject`] for RPC replies.
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        ErrorObject::new(self.error_code(), self.to_string())
    }
}

impl From<CtlError> for StatsError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

impl From<io::Error> for StatsError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for StatsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg) => write!(f, "invalid params: {msg}"),
            Self::MethodNotFound(msg) => write!(f, "method not found: {msg}"),
            Self::Metrics(msg) => write!(f, "metrics sampling error: {msg}"),
            Self::CardSink(msg) => write!(f, "card sink error: {msg}"),
            Self::Ctl(err) => write!(f, "{err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for StatsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ctl(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}
