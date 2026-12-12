//! Error types for `owo-hw-broker` (`service_id = "hw"`).

use std::fmt;
use std::io;

use owo_ctl::{CtlError, ErrorCode, ErrorObject};

/// Wire ceiling enforced by `owo_ctl::ErrorObject::validate()`.
const MAX_ERROR_MESSAGE_BYTES: usize = 1_024;

/// Typed error returned by `owo-hw-broker` subsystems.
#[derive(Debug)]
pub enum HwError {
    InvalidParams(String),
    Conflict(String),
    Forbidden(String),
    NotFound(String),
    MethodNotFound(String),
    PacketTooLarge { actual: usize, limit: usize },
    DeviceOffline(String),
    PathRejected(String),
    PngEncoding(String),
    SimWindow(String),
    Io(io::Error),
    Ctl(CtlError),
}

fn truncate_error_message(mut msg: String) -> String {
    if msg.len() <= MAX_ERROR_MESSAGE_BYTES {
        return msg;
    }
    let mut cut = MAX_ERROR_MESSAGE_BYTES.saturating_sub(3);
    while cut > 0 && !msg.is_char_boundary(cut) {
        cut -= 1;
    }
    msg.truncate(cut);
    msg.push_str("...");
    msg
}

impl HwError {
    /// Maps this hardware broker error into a wire-validated [`ErrorObject`] (`<= 1024 B`).
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        match self {
            Self::InvalidParams(msg)
            | Self::NotFound(msg)
            | Self::PathRejected(msg)
            | Self::PngEncoding(msg) => {
                ErrorObject::new(ErrorCode::InvalidParams, truncate_error_message(msg.clone()))
            }
            Self::PacketTooLarge { actual, limit } => ErrorObject::new(
                ErrorCode::InvalidParams,
                truncate_error_message(format!(
                    "COBS DrawCmd packet size {actual} exceeds strict limit {limit}"
                )),
            ),
            Self::MethodNotFound(msg) => ErrorObject::new(
                ErrorCode::MethodNotFound,
                truncate_error_message(msg.clone()),
            ),
            Self::Conflict(msg) => {
                ErrorObject::new(ErrorCode::Conflict, truncate_error_message(msg.clone()))
            }
            Self::Forbidden(msg) => {
                ErrorObject::new(ErrorCode::Forbidden, truncate_error_message(msg.clone()))
            }
            Self::DeviceOffline(msg) => {
                ErrorObject::new(ErrorCode::Unavailable, truncate_error_message(msg.clone()))
                    .with_retryable(true)
            }
            Self::SimWindow(msg) => {
                ErrorObject::new(ErrorCode::InternalError, truncate_error_message(msg.clone()))
            }
            Self::Io(err) => ErrorObject::new(
                ErrorCode::InternalError,
                truncate_error_message(format!("i/o error: {err}")),
            ),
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
            Self::MethodNotFound(msg) => write!(f, "method not found: {msg}"),
            Self::PacketTooLarge { actual, limit } => {
                write!(f, "COBS packet length {actual} exceeds limit {limit}")
            }
            Self::DeviceOffline(msg) => write!(f, "device offline: {msg}"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_object_truncates_oversized_messages_to_wire_limit() -> Result<(), CtlError> {
        let huge = "x".repeat(4_096);
        let obj = HwError::InvalidParams(huge).to_error_object();
        assert!(obj.message.len() <= MAX_ERROR_MESSAGE_BYTES);
        obj.validate()?;
        Ok(())
    }
}
