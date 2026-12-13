//! Signed Zone B2 stdio peer-OwO bridge (`owo-ssh-bridge`).
//!
//! Bridges `owo-ctl` v2 frames across an OpenSSH stdio pipe (`ssh <host> owo bridge-stdio`)
//! while preserving four hard security and correctness invariants:
//!
//! 1. **Dual-Host Peer Auth (`auth`):** Local `audit_token_t` and Apple Developer ID `Team-ID`
//!    peer verification are enforced independently on both local and remote `owod.sock` ends.
//! 2. **Zero `scm_rights` Leakage (`engine`):** `"scm_rights"` is stripped from `hello`
//!    negotiation (failing closed with `UNSUPPORTED_TRANSPORT` if required), and `stream.open`
//!    `fd`/`shm` requests are converted to `inband` framing.
//! 3. **`stream.credit` Flow Control (`credit`):** All bridged `inband` streams are governed by
//!    bounded per-stream credit windows with automatic replenishment and `SLOW_CONSUMER`
//!    enforcement.
//! 4. **Loop Prevention & Provenance (`engine`):** Bridged frames carry concrete non-reserved
//!    `origin_host` metadata and fail closed with `CYCLE_DETECTED` when `hop_count > 1` or on
//!    reflection loops.

pub mod auth;
pub mod credit;
pub mod engine;
pub mod relay;

use std::fmt;

use owo_ctl::{
    is_valid_remote_host_id, CtlError, ErrorCode, ErrorObject, MAX_FRAME_BYTES,
    MIN_NEGOTIATED_FRAME_BYTES,
};

pub use auth::{
    build_ssh_bridge_args, connect_authenticated_owod, validate_remote_binary, validate_ssh_target,
    validate_team_id, verify_bridge_peer, BridgeAuthConfig, SshBridgeSpec, DEFAULT_CONNECT_TIMEOUT,
    MAX_REMOTE_BINARY_LEN, MAX_SSH_TARGET_LEN, MAX_TEAM_ID_LEN,
};
pub use credit::{
    pump_fd_stream_to_inband, CreditFlowController, StreamCloseParams, StreamCreditParams,
    StreamCreditSnapshot, DEFAULT_INBAND_CHUNK_BYTES, DEFAULT_INITIAL_CREDIT_BYTES,
    DEFAULT_MAX_QUEUED_BYTES_PER_STREAM, FEATURE_STREAM_CREDIT, MAX_CREDIT_WINDOW_BYTES,
    METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT,
};
pub use engine::{BridgeActions, BridgeEngine, BridgeStats};
pub use relay::{
    run_sequential_bridge, run_stdio_bridge, run_stdio_bridge_on_socket, spawn_and_run_ssh_bridge,
    BridgeRelayReport, StdioWriter,
};

/// Configuration for one endpoint of `owo-ssh-bridge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeConfig {
    /// Concrete non-reserved host identifier for this machine (`!= "local"`, `!= "all"`).
    pub local_host_id: String,
    /// Optional known concrete remote host identifier for the peer on the other end of stdio.
    pub peer_host_id: Option<String>,
    /// Negotiated wire frame byte cap (`MIN_NEGOTIATED_FRAME_BYTES..=MAX_FRAME_BYTES`).
    pub max_frame_bytes: usize,
    /// Initial per-stream `stream.credit` window in bytes (`1..=MAX_CREDIT_WINDOW_BYTES`).
    pub initial_credit_bytes: u64,
    /// Maximum outbound queued bytes per stream while waiting for peer `stream.credit`.
    pub max_queued_bytes_per_stream: usize,
    /// Local `AF_UNIX` `audit_token_t` + `Team-ID` authentication policy.
    pub auth: BridgeAuthConfig,
}

impl BridgeConfig {
    /// Constructs a validated bridge configuration with default credit/frame caps.
    pub fn new(local_host_id: impl Into<String>) -> Result<Self, BridgeError> {
        let cfg = Self {
            local_host_id: local_host_id.into(),
            peer_host_id: None,
            max_frame_bytes: MAX_FRAME_BYTES,
            initial_credit_bytes: DEFAULT_INITIAL_CREDIT_BYTES,
            max_queued_bytes_per_stream: DEFAULT_MAX_QUEUED_BYTES_PER_STREAM,
            auth: BridgeAuthConfig::default(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Sets the expected remote `peer_host_id` (validated against self-bridging and reserved IDs).
    pub fn with_peer_host_id(
        mut self,
        peer_host_id: impl Into<String>,
    ) -> Result<Self, BridgeError> {
        self.peer_host_id = Some(peer_host_id.into());
        self.validate()?;
        Ok(self)
    }

    /// Attaches a local `AF_UNIX` peer authentication policy.
    pub fn with_auth(mut self, auth: BridgeAuthConfig) -> Result<Self, BridgeError> {
        auth.validate()?;
        self.auth = auth;
        Ok(self)
    }

    /// Validates all configuration bounds fail-closed.
    pub fn validate(&self) -> Result<(), BridgeError> {
        if !is_valid_remote_host_id(&self.local_host_id) {
            return Err(BridgeError::InvalidConfig(format!(
                "local_host_id '{}' must be a valid non-reserved host_id (not 'local' or 'all')",
                self.local_host_id
            )));
        }
        if let Some(ref peer) = self.peer_host_id {
            if !is_valid_remote_host_id(peer) {
                return Err(BridgeError::InvalidConfig(format!(
                    "peer_host_id '{peer}' must be a valid non-reserved host_id"
                )));
            }
            if peer == &self.local_host_id {
                return Err(BridgeError::InvalidConfig(format!(
                    "peer_host_id '{peer}' cannot match local_host_id"
                )));
            }
        }
        if self.max_frame_bytes < MIN_NEGOTIATED_FRAME_BYTES as usize
            || self.max_frame_bytes > MAX_FRAME_BYTES
        {
            return Err(BridgeError::InvalidConfig(format!(
                "max_frame_bytes {} outside {MIN_NEGOTIATED_FRAME_BYTES}..={MAX_FRAME_BYTES}",
                self.max_frame_bytes
            )));
        }
        if self.initial_credit_bytes == 0 || self.initial_credit_bytes > MAX_CREDIT_WINDOW_BYTES {
            return Err(BridgeError::InvalidConfig(format!(
                "initial_credit_bytes {} outside 1..={MAX_CREDIT_WINDOW_BYTES}",
                self.initial_credit_bytes
            )));
        }
        if self.max_queued_bytes_per_stream == 0 {
            return Err(BridgeError::InvalidConfig(
                "max_queued_bytes_per_stream must be >= 1".into(),
            ));
        }
        self.auth.validate()?;
        Ok(())
    }
}

/// Derives a sanitized concrete `host_id` slug from the local OS hostname, falling back to
/// `"remote-host"` when unavailable or reserved (`"local"`/`"all"`).
#[must_use]
pub fn default_local_host_id() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `gethostname` writes at most `buf.len()` bytes into valid stack storage.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return "remote-host".to_owned();
    }
    let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let raw = String::from_utf8_lossy(&buf[..nul_pos]);
    sanitize_host_id_slug(&raw)
}

/// Sanitizes an arbitrary hostname into a valid concrete non-reserved `host_id` slug.
#[must_use]
pub fn sanitize_host_id_slug(raw: &str) -> String {
    let short = raw.split('.').next().unwrap_or(raw);
    let mut slug = String::with_capacity(short.len().min(32));
    for ch in short.chars() {
        if slug.len() >= 32 {
            break;
        }
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);
        } else if (lower == '-' || lower == '_' || lower == ' ')
            && !slug.is_empty()
            && !slug.ends_with('-')
        {
            slug.push('-');
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if is_valid_remote_host_id(&slug) {
        slug
    } else {
        "remote-host".to_owned()
    }
}

/// Fail-closed error type for `owo-ssh-bridge`.
#[derive(Debug)]
pub enum BridgeError {
    /// Invalid configuration or CLI parameter.
    InvalidConfig(String),
    /// Underlying `owo-ctl` framing, validation, peer auth, or transport error.
    Ctl(CtlError),
    /// Prohibited `scm_rights` / FD transport requested or returned across the bridge.
    UnsupportedTransport(String),
    /// Multi-hop forwarding (`hop_count > 1`) or reflection loop (`origin_host == local_host_id`).
    CycleDetected(String),
    /// `inband` frame or `stream.credit` referenced an unregistered `stream_id`.
    UnknownStream(u32),
    /// Outbound backpressure queue overflowed or remote peer violated its receive credit window.
    SlowConsumer(String),
    /// Failed to spawn or supervise the OpenSSH child process.
    Process(String),
}

impl BridgeError {
    /// Maps this bridge error to its canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidConfig(_) => ErrorCode::InvalidParams,
            Self::Ctl(err) => err.error_code(),
            Self::UnsupportedTransport(_) => ErrorCode::UnsupportedTransport,
            Self::CycleDetected(_) => ErrorCode::CycleDetected,
            Self::UnknownStream(_) => ErrorCode::InvalidFrame,
            Self::SlowConsumer(_) => ErrorCode::SlowConsumer,
            Self::Process(_) => ErrorCode::Unavailable,
        }
    }

    /// Converts this error into an `owo-ctl` wire [`ErrorObject`].
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        match self {
            Self::Ctl(err) => err.to_error_object(),
            _ => {
                let mut msg = self.to_string();
                if msg.len() > 1024 {
                    let mut end = 1024;
                    while end > 0 && !msg.is_char_boundary(end) {
                        end -= 1;
                    }
                    msg.truncate(end);
                }
                ErrorObject::new(self.error_code(), msg)
            }
        }
    }
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "INVALID_PARAMS: {msg}"),
            Self::Ctl(err) => write!(f, "{err}"),
            Self::UnsupportedTransport(msg) => write!(f, "UNSUPPORTED_TRANSPORT: {msg}"),
            Self::CycleDetected(msg) => write!(f, "CYCLE_DETECTED: {msg}"),
            Self::UnknownStream(id) => write!(f, "INVALID_FRAME: unknown bridged stream_id {id}"),
            Self::SlowConsumer(msg) => write!(f, "SLOW_CONSUMER: {msg}"),
            Self::Process(msg) => write!(f, "UNAVAILABLE: {msg}"),
        }
    }
}

impl std::error::Error for BridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ctl(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CtlError> for BridgeError {
    fn from(value: CtlError) -> Self {
        match value {
            CtlError::CycleDetected(msg) => Self::CycleDetected(msg),
            other => Self::Ctl(other),
        }
    }
}
