//! Error types for `owo-hw-broker` (`service_id = "hw"`).

use std::fmt;
use std::io;

use owo_ctl::{CtlError, ErrorCode, ErrorObject};

/// Typed error returned by `owo-hw-broker` subsystems.
#[derive(Debug)]
pub enum HwError {
    InvalidParams(String),
    Conflict(String),
    Forbidden(String),
    NotFound(String),
    PacketTooLarge { actual: usize, limit: usize },
    DeviceOffline(String),
    DeviceSettling { remaining_ms: u64 },
    PathRejected(String),
    PngEncoding(String),
    SimWindow(String),
    Io(io::Error),
    Ctl(CtlError),
}

impl HwError {
    /// Maps this hardware broker error into a wire [`ErrorObject`].
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        match self {
            Self::InvalidParams(msg)
            | Self::PathRejected(msg)
            | Self::PngEncoding(msg) => ErrorObject::new(ErrorCode::InvalidParams, msg.clone()),
            Self::PacketTooLarge { actual, limit } => ErrorObject::new(
                ErrorCode::InvalidParams,
                format!("COBS DrawCmd packet size {actual} exceeds strict limit {limit}"),
            ),
            Self::Conflict(msg) => ErrorObject::new(ErrorCode::Conflict, msg.clone()),
            Self::Forbidden(msg) => ErrorObject::new(ErrorCode::Forbidden, msg.clone()),
            Self::NotFound(msg) => ErrorObject::new(ErrorCode::MethodNotFound, msg.clone()),
            Self::DeviceOffline(msg) => {
                ErrorObject::new(ErrorCode::Unavailable, msg.clone()).with_retryable(true)
            }
            Self::DeviceSettling { remaining_ms } => ErrorObject::new(
                ErrorCode::Unavailable,
                format!("terminal USB settle window active ({remaining_ms} ms remaining)"),
            )
            .with_retryable(true),
            Self::SimWindow(msg) => ErrorObject::new(ErrorCode::InternalError, msg.clone()),
            Self::Io(err) => ErrorObject::new(ErrorCode::InternalError, format!("i/o error: {err}")),
            Self::Ctl(err) => err.to_error_object(),
        }
    }
}

impl fmt::Display for HwError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg) => write!(f, "invalid params: {msg}"),
            Self::Conflict(msg) => write!(f, "conflict: {msg}"),
            Self::Forbidden(msg) => write!(f, "forbidden: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::PacketTooLarge { actual, limit } => {
                write!(f, "COBS packet length {actual} exceeds limit {limit}")
            }
            Self::DeviceOffline(msg) => write!(f, "device offline: {msg}"),
            Self::DeviceSettling { remaining_ms } => {
                write!(f, "terminal USB settle active ({remaining_ms} ms remaining)")
            }
            Self::PathRejected(msg) => write!(f, "capture path rejected: {msg}"),
            Self::PngEncoding(msg) => write!(f, "png encoding failed: {msg}"),
            Self::SimWindow(msg) => write!(f, "simulator window error: {msg}"),
            Self::Io(err) => write!(f, "i/o error: {err}"),
            Self::Ctl(err) => write!(f, "protocol error: {err}"),
        }
    }
}

impl std::error::Error for HwError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Ctl(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for HwError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<CtlError> for HwError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}
