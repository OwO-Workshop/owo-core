//! Multi-box SSH/SSM transport state (`link_state` + `3s` `CLOCK_UPTIME_RAW` wake grace),
//! `ArtifactRef` remote pull via `ssh -O check` ControlMaster probe + `(host_id, sha256)` cache,
//! and Tier 1/2/3 auth handoff hook integration (`CHARTER.md` §10.4–10.5; `v2-master.md` §8, §10).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    is_valid_host_id, ArtifactRef, Clock, ErrorCode, UptimeClock, RESERVED_HOST_ALL,
    RESERVED_HOST_LOCAL,
};
use serde::{Deserialize, Serialize};

use crate::db::{
    current_euid, ensure_hardened_dir, harden_regular_file_0600, now_unix_ms, CachedArtifactRecord,
    DbError, PtydStore,
};

/// Mandatory macOS sleep/wake resume grace window (`3,000 ms` on `CLOCK_UPTIME_RAW`).
pub const WAKE_GRACE_WINDOW_MS: u64 = 3_000;

/// Consecutive post-grace failures before transitioning from `disconnected` to `offline`.
pub const OFFLINE_FAILURE_THRESHOLD: u32 = 3;

/// Hard upper bound on a pulled or locally verified artifact (`64 MiB`).
pub const MAX_ARTIFACT_PULL_BYTES: u64 = 64 * 1024 * 1024;

/// Default bounded deadline for helper subprocesses (`ssh -O check`, `scp`, `/usr/bin/open`).
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum stdout/stderr bytes captured from a helper subprocess (`4 MiB`).
const MAX_COMMAND_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Maximum NUL-terminated Unix socket path bytes on macOS (`sockaddr_un.sun_path` is 104 bytes).
pub const MAX_SSH_CONTROL_PATH_BYTES: usize = 103;

/// OpenSSH `%C` expands to a 40-character hex SHA-1 digest (replaces 2-byte `%C`, net +38 bytes).
const SSH_CONTROL_TOKEN_C_EXTRA_BYTES: usize = 40 - 2;

static PULL_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Orthogonal per-box connection link state published by `owo-ptyd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Connected,
    Degraded,
    Reconnecting,
    Disconnected,
    Offline,
}

/// Transport kind backing a session or host box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Local,
    Ssh,
    Ssm,
}

impl TransportKind {
    /// Canonical lowercase wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Ssh => "ssh",
            Self::Ssm => "ssm",
        }
    }
}

/// Error type for multi-box link tracking, `ArtifactRef` remote pull, and auth handoff.
#[derive(Debug)]
#[non_exhaustive]
pub enum MultiBoxError {
    InvalidInput(String),
    NotFound(String),
    Expired(String),
    ControlMasterUnavailable {
        host_id: String,
        details: String,
    },
    TransferFailed {
        host_id: String,
        details: String,
    },
    ChecksumMismatch {
        host_id: String,
        expected: String,
        actual: String,
    },
    AuthHandoffFailed(String),
    Storage(DbError),
    Io {
        context: String,
        source: io::Error,
    },
}

impl MultiBoxError {
    /// Maps this error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidInput(_) | Self::NotFound(_) | Self::Expired(_) => {
                ErrorCode::InvalidParams
            }
            Self::ControlMasterUnavailable { .. } | Self::TransferFailed { .. } => {
                ErrorCode::Unavailable
            }
            Self::ChecksumMismatch { .. } => ErrorCode::InvalidFrame,
            Self::AuthHandoffFailed(_) | Self::Io { .. } => ErrorCode::InternalError,
            Self::Storage(db) => db.error_code(),
        }
    }

    fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl From<DbError> for MultiBoxError {
    fn from(value: DbError) -> Self {
        Self::Storage(value)
    }
}

impl fmt::Display for MultiBoxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid multi-box input: {msg}"),
            Self::NotFound(msg) => write!(f, "multi-box resource not found: {msg}"),
            Self::Expired(msg) => write!(f, "artifact expired: {msg}"),
            Self::ControlMasterUnavailable { host_id, details } => write!(
                f,
                "SSH ControlMaster unavailable for host '{host_id}': {details}"
            ),
            Self::TransferFailed { host_id, details } => {
                write!(
                    f,
                    "remote artifact transfer failed for '{host_id}': {details}"
                )
            }
            Self::ChecksumMismatch {
                host_id,
                expected,
                actual,
            } => write!(
                f,
                "artifact SHA-256 mismatch from host '{host_id}': expected {expected}, got {actual}"
            ),
            Self::AuthHandoffFailed(msg) => write!(f, "auth handoff failed: {msg}"),
            Self::Storage(err) => write!(f, "storage error: {err}"),
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
        }
    }
}

impl std::error::Error for MultiBoxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(err) => Some(err),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Public snapshot of a tracked host box's link state and wake-grace status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxLinkSnapshot {
    pub host_id: String,
    pub transport: TransportKind,
    pub link_state: LinkState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    pub in_wake_grace: bool,
    pub wake_grace_remaining_ms: u64,
    pub reconnect_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
struct BoxLinkEntry {
    host_id: String,
    transport: TransportKind,
    link_state: LinkState,
    ssh_target: Option<String>,
    grace_until_mono_ms: Option<u64>,
    pending_grace_failure: Option<(String, bool)>,
    reconnect_attempts: u32,
    last_error: Option<String>,
}

/// Tracks orthogonal per-box `link_state` using monotonic `CLOCK_UPTIME_RAW` ([`Clock`])
/// with a `3s` sleep/wake resume grace window.
pub struct BoxLinkTracker {
    clock: Arc<dyn Clock + Send + Sync>,
    wake_grace_ms: u64,
    boxes: BTreeMap<String, BoxLinkEntry>,
}

impl Default for BoxLinkTracker {
    fn default() -> Self {
        Self::new(Arc::new(UptimeClock::new()))
    }
}

impl BoxLinkTracker {
    /// Creates a [`BoxLinkTracker`] with the canonical `3s` (`3,000 ms`) wake grace window.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock + Send + Sync>) -> Self {
        Self::with_grace_ms(clock, WAKE_GRACE_WINDOW_MS)
    }

    /// Creates a [`BoxLinkTracker`] with a configurable wake grace window.
    #[must_use]
    pub fn with_grace_ms(clock: Arc<dyn Clock + Send + Sync>, wake_grace_ms: u64) -> Self {
        let mut tracker = Self {
            clock,
            wake_grace_ms,
            boxes: BTreeMap::new(),
        };
        tracker.boxes.insert(
            RESERVED_HOST_LOCAL.to_owned(),
            BoxLinkEntry {
                host_id: RESERVED_HOST_LOCAL.to_owned(),
                transport: TransportKind::Local,
                link_state: LinkState::Connected,
                ssh_target: None,
                grace_until_mono_ms: None,
                pending_grace_failure: None,
                reconnect_attempts: 0,
                last_error: None,
            },
        );
        tracker
    }

    /// Registers or updates a host box with its transport and optional SSH/SSM target.
    pub fn register_box(
        &mut self,
        host_id: &str,
        transport: TransportKind,
        ssh_target: Option<String>,
    ) -> Result<BoxLinkSnapshot, MultiBoxError> {
        validate_box_host_id(host_id)?;
        if host_id == RESERVED_HOST_LOCAL && transport != TransportKind::Local {
            return Err(MultiBoxError::InvalidInput(
                "reserved host_id 'local' must use transport 'local'".into(),
            ));
        }
        if let Some(ref target) = ssh_target {
            match transport {
                TransportKind::Ssm => validate_ssm_target(target)?,
                TransportKind::Ssh => validate_ssh_target(target)?,
                TransportKind::Local => {}
            }
        }
        let now = self.clock.now_ms();
        let entry = self
            .boxes
            .entry(host_id.to_owned())
            .or_insert_with(|| BoxLinkEntry {
                host_id: host_id.to_owned(),
                transport,
                link_state: LinkState::Connected,
                ssh_target: ssh_target.clone(),
                grace_until_mono_ms: None,
                pending_grace_failure: None,
                reconnect_attempts: 0,
                last_error: None,
            });
        entry.transport = transport;
        if ssh_target.is_some() {
            entry.ssh_target = ssh_target;
        }
        Ok(snapshot_entry(entry, now))
    }

    /// Registers a persisted host box restored on daemon startup; remote boxes start
    /// `Disconnected` until an active ControlMaster or live PTY confirms connectivity.
    pub fn register_restored_box(
        &mut self,
        host_id: &str,
        transport: TransportKind,
        ssh_target: Option<String>,
    ) -> Result<BoxLinkSnapshot, MultiBoxError> {
        validate_box_host_id(host_id)?;
        if host_id == RESERVED_HOST_LOCAL && transport != TransportKind::Local {
            return Err(MultiBoxError::InvalidInput(
                "reserved host_id 'local' must use transport 'local'".into(),
            ));
        }
        if let Some(ref target) = ssh_target {
            match transport {
                TransportKind::Ssm => validate_ssm_target(target)?,
                TransportKind::Ssh => validate_ssh_target(target)?,
                TransportKind::Local => {}
            }
        }
        let now = self.clock.now_ms();
        let initial_state = if transport == TransportKind::Local {
            LinkState::Connected
        } else {
            LinkState::Disconnected
        };
        let entry = self
            .boxes
            .entry(host_id.to_owned())
            .or_insert_with(|| BoxLinkEntry {
                host_id: host_id.to_owned(),
                transport,
                link_state: initial_state,
                ssh_target: ssh_target.clone(),
                grace_until_mono_ms: None,
                pending_grace_failure: None,
                reconnect_attempts: 0,
                last_error: None,
            });
        entry.transport = transport;
        if ssh_target.is_some() {
            entry.ssh_target = ssh_target;
        }
        Ok(snapshot_entry(entry, now))
    }

    /// Arms the `3s` wake grace window on `CLOCK_UPTIME_RAW` for all remote (`ssh`/`ssm`) boxes.
    pub fn on_system_wake(&mut self) -> Vec<BoxLinkSnapshot> {
        let now = self.clock.now_ms();
        let grace_until = now.saturating_add(self.wake_grace_ms);
        let mut updated = Vec::new();
        for entry in self.boxes.values_mut() {
            if entry.transport == TransportKind::Local {
                continue;
            }
            entry.grace_until_mono_ms = Some(grace_until);
            entry.pending_grace_failure = None;
            if matches!(entry.link_state, LinkState::Connected | LinkState::Degraded) {
                entry.link_state = LinkState::Reconnecting;
            }
            updated.push(snapshot_entry(entry, now));
        }
        updated
    }

    /// Marks a successful probe/heartbeat on `host_id`, transitioning to `connected` and clearing grace/errors.
    pub fn record_probe_success(
        &mut self,
        host_id: &str,
    ) -> Result<BoxLinkSnapshot, MultiBoxError> {
        let now = self.clock.now_ms();
        let entry = self
            .boxes
            .get_mut(host_id)
            .ok_or_else(|| MultiBoxError::NotFound(format!("host '{host_id}' not registered")))?;
        entry.link_state = LinkState::Connected;
        entry.grace_until_mono_ms = None;
        entry.pending_grace_failure = None;
        entry.reconnect_attempts = 0;
        entry.last_error = None;
        Ok(snapshot_entry(entry, now))
    }

    /// Records a probe/link failure for `host_id`.
    ///
    /// While `CLOCK_UPTIME_RAW` is strictly inside the `3s` wake grace window, remote boxes
    /// remain in `reconnecting` instead of flapping straight to `disconnected` or `offline`.
    /// Once the `3s` grace window expires, failures transition cleanly to `disconnected`
    /// (or `offline` on hard offline / repeated failures).
    pub fn record_probe_failure(
        &mut self,
        host_id: &str,
        reason: impl Into<String>,
        hard_offline: bool,
    ) -> Result<BoxLinkSnapshot, MultiBoxError> {
        let now = self.clock.now_ms();
        let reason = reason.into();
        let entry = self
            .boxes
            .get_mut(host_id)
            .ok_or_else(|| MultiBoxError::NotFound(format!("host '{host_id}' not registered")))?;

        if entry.transport == TransportKind::Local {
            return Ok(snapshot_entry(entry, now));
        }

        entry.last_error = Some(reason.clone());
        let in_grace = entry.grace_until_mono_ms.is_some_and(|until| now < until);

        if in_grace {
            let prev_hard = entry
                .pending_grace_failure
                .as_ref()
                .is_some_and(|(_, h)| *h);
            entry.pending_grace_failure = Some((reason, hard_offline || prev_hard));
            entry.link_state = LinkState::Reconnecting;
        } else {
            entry.grace_until_mono_ms = None;
            entry.pending_grace_failure = None;
            entry.reconnect_attempts = entry.reconnect_attempts.saturating_add(1);
            entry.link_state =
                if hard_offline || entry.reconnect_attempts >= OFFLINE_FAILURE_THRESHOLD {
                    LinkState::Offline
                } else {
                    LinkState::Disconnected
                };
        }
        Ok(snapshot_entry(entry, now))
    }

    /// Evaluates elapsed `CLOCK_UPTIME_RAW` time and promotes expired wake-grace entries:
    /// pending failures promote to `disconnected`/`offline`, while unprobed `reconnecting`
    /// boxes promote to `degraded` so boxes never stick in `reconnecting` indefinitely.
    pub fn tick(&mut self) -> Vec<BoxLinkSnapshot> {
        let now = self.clock.now_ms();
        let mut transitioned = Vec::new();
        for entry in self.boxes.values_mut() {
            let Some(until) = entry.grace_until_mono_ms else {
                continue;
            };
            if now < until {
                continue;
            }
            entry.grace_until_mono_ms = None;
            if let Some((reason, hard_offline)) = entry.pending_grace_failure.take() {
                entry.last_error = Some(reason);
                entry.reconnect_attempts = entry.reconnect_attempts.saturating_add(1);
                entry.link_state =
                    if hard_offline || entry.reconnect_attempts >= OFFLINE_FAILURE_THRESHOLD {
                        LinkState::Offline
                    } else {
                        LinkState::Disconnected
                    };
                transitioned.push(snapshot_entry(entry, now));
            } else if entry.link_state == LinkState::Reconnecting {
                entry.link_state = LinkState::Degraded;
                transitioned.push(snapshot_entry(entry, now));
            }
        }
        transitioned
    }

    /// Marks `host_id` as `reconnecting` when an operator triggers 1-click `ptyd.reconnect`.
    pub fn begin_reconnect(&mut self, host_id: &str) -> Result<BoxLinkSnapshot, MultiBoxError> {
        let now = self.clock.now_ms();
        let entry = self
            .boxes
            .get_mut(host_id)
            .ok_or_else(|| MultiBoxError::NotFound(format!("host '{host_id}' not registered")))?;
        if entry.transport != TransportKind::Local {
            entry.link_state = LinkState::Reconnecting;
        }
        Ok(snapshot_entry(entry, now))
    }

    /// Returns the snapshot for a single box (evaluating expired grace lazily on read).
    pub fn get(&mut self, host_id: &str) -> Option<BoxLinkSnapshot> {
        let _ = self.tick();
        let now = self.clock.now_ms();
        self.boxes.get(host_id).map(|e| snapshot_entry(e, now))
    }

    /// Returns snapshots for all tracked boxes.
    pub fn list(&mut self) -> Vec<BoxLinkSnapshot> {
        let _ = self.tick();
        let now = self.clock.now_ms();
        self.boxes
            .values()
            .map(|e| snapshot_entry(e, now))
            .collect()
    }
}

fn snapshot_entry(entry: &BoxLinkEntry, now_mono_ms: u64) -> BoxLinkSnapshot {
    let remaining = entry
        .grace_until_mono_ms
        .map_or(0, |until| until.saturating_sub(now_mono_ms));
    BoxLinkSnapshot {
        host_id: entry.host_id.clone(),
        transport: entry.transport,
        link_state: entry.link_state,
        ssh_target: entry.ssh_target.clone(),
        in_wake_grace: remaining > 0,
        wake_grace_remaining_ms: remaining,
        reconnect_attempts: entry.reconnect_attempts,
        last_error: entry.last_error.clone(),
    }
}

fn validate_box_host_id(host_id: &str) -> Result<(), MultiBoxError> {
    if host_id == RESERVED_HOST_ALL {
        return Err(MultiBoxError::InvalidInput(
            "reserved wildcard host_id 'all' is forbidden for concrete boxes".into(),
        ));
    }
    if host_id == RESERVED_HOST_LOCAL || is_valid_host_id(host_id) {
        Ok(())
    } else {
        Err(MultiBoxError::InvalidInput(format!(
            "invalid host_id '{host_id}'"
        )))
    }
}

/// Validates an SSH target (`host` or `user@host`), rejecting flag injection (`-`), path
/// separators (`/`), colons (`:`), OpenSSH token escapes (`%`), whitespace, and shell metachars.
pub fn validate_ssh_target(target: &str) -> Result<(), MultiBoxError> {
    if target.is_empty() || target.len() > 256 || target.starts_with('-') {
        return Err(MultiBoxError::InvalidInput(format!(
            "unsafe ssh target '{target}'"
        )));
    }
    let valid_part = |part: &str| -> bool {
        !part.is_empty()
            && !part.starts_with('-')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    let ok = match target.split_once('@') {
        Some((user, host)) => !host.contains('@') && valid_part(user) && valid_part(host),
        None => valid_part(target),
    };
    if !ok {
        return Err(MultiBoxError::InvalidInput(format!(
            "unsafe ssh target '{target}'"
        )));
    }
    Ok(())
}

fn validate_ssm_target(target_instance_id: &str) -> Result<(), MultiBoxError> {
    if target_instance_id.is_empty()
        || target_instance_id.len() > 128
        || target_instance_id.starts_with('-')
        || !target_instance_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(MultiBoxError::InvalidInput(format!(
            "unsafe SSM target '{target_instance_id}'"
        )));
    }
    Ok(())
}

/// Strictly validates a remote artifact path before passing it to `scp` so shell/glob
/// metacharacters (`*`, `?`, `[`, `]`, `;`, `|`, `&`, `$`, quotes, `:`, whitespace) can
/// never be interpreted by remote `scp`/SFTP.
fn validate_remote_artifact_path(path: &str) -> Result<(), MultiBoxError> {
    if !path.starts_with('/')
        || path.len() < 2
        || path.len() > 4096
        || path.split('/').any(|seg| seg == ".." || seg == ".")
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+'))
    {
        return Err(MultiBoxError::InvalidInput(format!(
            "unsafe remote artifact path '{path}'"
        )));
    }
    Ok(())
}

/// Validates an OpenSSH `ControlPath` string against shell/control injection and macOS's
/// `104`-byte `sockaddr_un.sun_path` (`SUN_LEN`) limit after `%C` (40-hex SHA-1) expansion.
pub fn validate_control_path_str(control_path: &Path) -> Result<&str, MultiBoxError> {
    let cp = control_path
        .to_str()
        .ok_or_else(|| MultiBoxError::InvalidInput("SSH ControlPath must be valid UTF-8".into()))?;
    if cp.is_empty()
        || cp
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\'' | '"' | ';' | '`'))
    {
        return Err(MultiBoxError::InvalidInput(format!(
            "unsafe SSH ControlPath '{cp}'"
        )));
    }
    let token_c_count = cp.matches("%C").count();
    let expanded_len = cp
        .len()
        .saturating_add(token_c_count.saturating_mul(SSH_CONTROL_TOKEN_C_EXTRA_BYTES));
    if expanded_len > MAX_SSH_CONTROL_PATH_BYTES {
        return Err(MultiBoxError::InvalidInput(format!(
            "SSH ControlPath expands to {expanded_len} bytes, exceeding macOS SUN_LEN limit ({MAX_SSH_CONTROL_PATH_BYTES})"
        )));
    }
    Ok(cp)
}

/// Builds hardened OpenSSH ControlMaster argv (`BatchMode=yes`, `ConnectTimeout=5`,
/// `ServerAliveInterval=10`, `ServerAliveCountMax=3`, `ForwardAgent=no`).
pub fn build_ssh_session_args(
    ssh_target: &str,
    control_path: &Path,
    remote_cmd: Option<&str>,
) -> Result<Vec<String>, MultiBoxError> {
    validate_ssh_target(ssh_target)?;
    let cp = validate_control_path_str(control_path)?;
    let mut args = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=5".into(),
        "-o".into(),
        "ServerAliveInterval=10".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
        "-o".into(),
        "ForwardAgent=no".into(),
        "-o".into(),
        "ControlMaster=auto".into(),
        "-o".into(),
        "ControlPersist=5m".into(),
        "-o".into(),
        format!("ControlPath={cp}"),
        "--".into(),
        ssh_target.to_owned(),
    ];
    if let Some(cmd) = remote_cmd {
        args.push(cmd.to_owned());
    }
    Ok(args)
}

/// Builds hardened OpenSSH ControlMaster liveness probe argv (`ssh -O check`).
pub fn build_ssh_control_check_args(
    ssh_target: &str,
    control_path: &Path,
) -> Result<Vec<String>, MultiBoxError> {
    validate_ssh_target(ssh_target)?;
    let cp = validate_control_path_str(control_path)?;
    Ok(vec![
        "-O".into(),
        "check".into(),
        "-S".into(),
        cp.to_owned(),
        "-o".into(),
        "BatchMode=yes".into(),
        "--".into(),
        ssh_target.to_owned(),
    ])
}

/// Builds hardened OpenSSH ControlMaster teardown argv (`ssh -O exit`) for stale socket cleanup.
pub fn build_ssh_control_exit_args(
    ssh_target: &str,
    control_path: &Path,
) -> Result<Vec<String>, MultiBoxError> {
    validate_ssh_target(ssh_target)?;
    let cp = validate_control_path_str(control_path)?;
    Ok(vec![
        "-O".into(),
        "exit".into(),
        "-S".into(),
        cp.to_owned(),
        "-o".into(),
        "BatchMode=yes".into(),
        "--".into(),
        ssh_target.to_owned(),
    ])
}

/// Builds hardened AWS SSM `start-session` argv (rejecting flag injection).
pub fn build_ssm_session_args(target_instance_id: &str) -> Result<Vec<String>, MultiBoxError> {
    validate_ssm_target(target_instance_id)?;
    Ok(vec![
        "ssm".into(),
        "start-session".into(),
        "--target".into(),
        target_instance_id.to_owned(),
    ])
}

/// Output captured from a subprocess invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// Returns `true` when the command exited with code `0`.
    #[must_use]
    pub const fn success(&self) -> bool {
        self.status_code == 0
    }
}

/// Injectable command runner seam enabling deterministic tests for `ssh -O check` ControlMaster
/// probes and `scp` artifact transfers without real network/SSH sockets.
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, MultiBoxError>;
}

/// Production [`CommandRunner`] backed by `std::process::Command` with a bounded deadline
/// and process-group `killpg(SIGKILL)` cleanup so hung `ssh`/`scp` children never wedge `ptyd`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

impl SystemCommandRunner {
    /// Runs `program` with `args` in its own process group and enforces `timeout`, killing the
    /// entire child process group (`killpg(SIGKILL)`) and returning `io::ErrorKind::TimedOut`
    /// if the deadline expires.
    pub fn run_with_timeout(
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<CommandOutput, MultiBoxError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the child in its own
        // process group so `killpg(SIGKILL)` reaps the child and any grandchildren on timeout.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|err| MultiBoxError::io(format!("spawn '{program}'"), err))?;
        let pid = child.id();

        let stdout_handle = child.stdout.take().map(|mut reader| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = reader
                    .by_ref()
                    .take(MAX_COMMAND_OUTPUT_BYTES as u64)
                    .read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child.stderr.take().map(|mut reader| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = reader
                    .by_ref()
                    .take(MAX_COMMAND_OUTPUT_BYTES as u64)
                    .read_to_end(&mut buf);
                buf
            })
        });

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break None;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(rem.min(Duration::from_millis(10)));
                }
                Err(err) => {
                    kill_child_process_group(pid, &mut child);
                    let _ = stdout_handle.map(thread::JoinHandle::join);
                    let _ = stderr_handle.map(thread::JoinHandle::join);
                    return Err(MultiBoxError::io(format!("wait '{program}'"), err));
                }
            }
        };

        let Some(status) = status else {
            kill_child_process_group(pid, &mut child);
            let _ = stdout_handle.map(thread::JoinHandle::join);
            let _ = stderr_handle.map(thread::JoinHandle::join);
            return Err(MultiBoxError::io(
                format!("command '{program}' timed out after {}ms", timeout.as_millis()),
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("command '{program}' exceeded timeout"),
                ),
            ));
        };

        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        Ok(CommandOutput {
            status_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }
}

fn kill_child_process_group(pid: u32, child: &mut std::process::Child) {
    if let Ok(pgid) = i32::try_from(pid) {
        if pgid > 1 {
            // SAFETY: `pgid > 1` is the child's own process group created via `setpgid(0, 0)`.
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, MultiBoxError> {
        Self::run_with_timeout(program, args, DEFAULT_COMMAND_TIMEOUT)
    }
}

/// Result of pulling or resolving an [`ArtifactRef`] via [`ArtifactPuller`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactPullOutcome {
    pub artifact: ArtifactRef,
    pub local_path: PathBuf,
    pub cache_hit: bool,
    pub control_master_checked: bool,
}

/// Result of uploading a validated local file to a remote SSH host via [`ArtifactPuller::push_file`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePushOutcome {
    pub host_id: String,
    pub local_path: PathBuf,
    pub remote_path: String,
    pub byte_len: u64,
    pub control_master_checked: bool,
}

/// Pulls remote [`ArtifactRef`] files over an active OpenSSH ControlMaster (`ssh -O check` probe)
/// and caches verified `0600` artifacts locally under `(host_id, sha256)`.
pub struct ArtifactPuller {
    cache_root: PathBuf,
    control_dir: PathBuf,
    runner: Arc<dyn CommandRunner>,
}

impl ArtifactPuller {
    /// Creates an [`ArtifactPuller`] storing cached files in `cache_root` and probing
    /// OpenSSH ControlMaster sockets in `control_dir`.
    #[must_use]
    pub fn new(cache_root: PathBuf, control_dir: PathBuf, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            cache_root,
            control_dir,
            runner,
        }
    }

    /// Resolves `artifact` locally or pulls it from its remote `host_id` after verifying
    /// expiry, `ssh -O check` ControlMaster liveness, byte length, and SHA-256 integrity,
    /// caching under `(host_id, sha256)`.
    pub fn pull(
        &self,
        store: &PtydStore,
        tracker: &mut BoxLinkTracker,
        artifact: &ArtifactRef,
        ssh_target_override: Option<&str>,
    ) -> Result<ArtifactPullOutcome, MultiBoxError> {
        artifact
            .validate()
            .map_err(|err| MultiBoxError::InvalidInput(format!("invalid ArtifactRef: {err}")))?;

        if let Some(exp) = artifact.expires_at_unix_ms {
            if now_unix_ms() >= exp {
                return Err(MultiBoxError::Expired(format!(
                    "artifact '{}' expired at {exp}",
                    artifact.artifact_id
                )));
            }
        }
        if artifact.byte_len > MAX_ARTIFACT_PULL_BYTES {
            return Err(MultiBoxError::InvalidInput(format!(
                "artifact byte_len {} exceeds max allowed {MAX_ARTIFACT_PULL_BYTES}",
                artifact.byte_len
            )));
        }

        let host_id = artifact.host_id.as_deref().unwrap_or(RESERVED_HOST_LOCAL);
        let expected_sha = artifact.sha256.to_ascii_lowercase();

        // Local host: verify non-symlink regular file, owner UID, size, and SHA-256 directly.
        if host_id == RESERVED_HOST_LOCAL {
            let local_path = PathBuf::from(&artifact.path);
            let verified_len = verify_regular_file_sha256(
                &local_path,
                host_id,
                &expected_sha,
                Some(artifact.byte_len),
                true,
            )?;
            let mut resolved = artifact.clone();
            resolved.byte_len = verified_len;
            return Ok(ArtifactPullOutcome {
                artifact: resolved,
                local_path,
                cache_hit: false,
                control_master_checked: false,
            });
        }

        // 1. Check `(host_id, sha256)` cache in `ptyd.db` + verify on-disk integrity before returning.
        if let Some(cached) = store.get_cached_artifact(host_id, &expected_sha)? {
            let cached_path = PathBuf::from(&cached.local_path);
            if verify_regular_file_sha256(
                &cached_path,
                host_id,
                &expected_sha,
                Some(artifact.byte_len),
                true,
            )
            .is_ok()
            {
                harden_regular_file_0600(&cached_path)?;
                let mut resolved = artifact.clone();
                resolved.path = cached.local_path;
                resolved.byte_len = cached.byte_len;
                return Ok(ArtifactPullOutcome {
                    artifact: resolved,
                    local_path: cached_path,
                    cache_hit: true,
                    control_master_checked: false,
                });
            }
        }

        // 2. Validate remote target + path strictly and probe active ControlMaster (`ssh -O check`).
        let ssh_target = match ssh_target_override {
            Some(t) => t.to_owned(),
            None => tracker
                .get(host_id)
                .and_then(|s| s.ssh_target)
                .unwrap_or_else(|| host_id.to_owned()),
        };
        validate_ssh_target(&ssh_target)?;
        validate_remote_artifact_path(&artifact.path)?;

        let control_dir = ensure_hardened_dir(&self.control_dir)?;
        let control_path = control_dir.join("%C");
        let cp_str = validate_control_path_str(&control_path)?.to_owned();
        let check_args = build_ssh_control_check_args(&ssh_target, &control_path)?;
        let check_out = self.runner.run("ssh", &check_args)?;
        if !check_out.success() {
            let stderr = String::from_utf8_lossy(&check_out.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                format!("ssh -O check exited with status {}", check_out.status_code)
            } else {
                stderr
            };
            let _ = tracker.record_probe_failure(host_id, detail.clone(), false);
            return Err(MultiBoxError::ControlMasterUnavailable {
                host_id: host_id.to_owned(),
                details: detail,
            });
        }
        let _ = tracker.record_probe_success(host_id);

        // 3. Pull into a `0700` host cache dir staging file via SFTP `scp` over the live ControlMaster.
        let cache_root = ensure_hardened_dir(&self.cache_root)?;
        let host_cache_dir = ensure_hardened_dir(&cache_root.join(host_id))?;
        let final_name = match validated_artifact_extension(&artifact.path) {
            Some(ext) => format!("{expected_sha}.{ext}"),
            None => expected_sha.clone(),
        };
        let final_path = host_cache_dir.join(final_name);
        let tmp_seq = PULL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let staging_path = host_cache_dir.join(format!(
            ".pull-{}.{}.{tmp_seq}.tmp",
            expected_sha,
            std::process::id()
        ));
        let staging_str = staging_path.to_str().ok_or_else(|| {
            MultiBoxError::InvalidInput("staging path must be valid UTF-8".into())
        })?;

        let remote_spec = format!("{ssh_target}:{}", artifact.path);
        let scp_args = vec![
            "-s".into(),
            "-o".into(),
            "ControlMaster=no".into(),
            "-o".into(),
            format!("ControlPath={cp_str}"),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ForwardAgent=no".into(),
            "-o".into(),
            "ConnectTimeout=5".into(),
            "--".into(),
            remote_spec,
            staging_str.to_owned(),
        ];
        let scp_out = self.runner.run("scp", &scp_args)?;
        if !scp_out.success() {
            let _ = fs::remove_file(&staging_path);
            let stderr = String::from_utf8_lossy(&scp_out.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                format!("scp exited with status {}", scp_out.status_code)
            } else {
                stderr
            };
            return Err(MultiBoxError::TransferFailed {
                host_id: host_id.to_owned(),
                details: detail,
            });
        }

        // 4. Verify size + SHA-256 integrity fail-closed before promoting to `(host_id, sha256)` cache.
        let verified_len = match verify_regular_file_sha256(
            &staging_path,
            host_id,
            &expected_sha,
            Some(artifact.byte_len),
            true,
        ) {
            Ok(len) => len,
            Err(err) => {
                let _ = fs::remove_file(&staging_path);
                return Err(err);
            }
        };
        if let Err(err) = harden_regular_file_0600(&staging_path) {
            let _ = fs::remove_file(&staging_path);
            return Err(err.into());
        }
        fs::rename(&staging_path, &final_path).map_err(|err| {
            let _ = fs::remove_file(&staging_path);
            MultiBoxError::io(
                format!(
                    "promote cached artifact '{}' -> '{}'",
                    staging_path.display(),
                    final_path.display()
                ),
                err,
            )
        })?;
        harden_regular_file_0600(&final_path)?;

        let final_str = final_path.to_str().ok_or_else(|| {
            MultiBoxError::InvalidInput("cached artifact path must be valid UTF-8".into())
        })?;
        store.put_cached_artifact(&CachedArtifactRecord {
            host_id: host_id.to_owned(),
            sha256: expected_sha,
            artifact_id: artifact.artifact_id.clone(),
            remote_path: artifact.path.clone(),
            local_path: final_str.to_owned(),
            mime_type: artifact.mime_type.clone(),
            byte_len: verified_len,
            cached_ts_ms: now_unix_ms(),
        })?;

        let mut resolved = artifact.clone();
        resolved.path = final_str.to_owned();
        resolved.byte_len = verified_len;
        Ok(ArtifactPullOutcome {
            artifact: resolved,
            local_path: final_path,
            cache_hit: false,
            control_master_checked: true,
        })
    }

    /// Validates a local regular file (rejecting symlinks, directories, traversal, and oversized
    /// files fail-closed), probes `ssh -O check` over the active ControlMaster, and uploads via
    /// hardened `scp -s` (`ControlMaster=no`, `BatchMode=yes`, `ForwardAgent=no`, `--`) without
    /// ever shell-interpolating untrusted paths.
    pub fn push_file(
        &self,
        tracker: &mut BoxLinkTracker,
        host_id: &str,
        local_path: &Path,
        remote_dest_override: Option<&str>,
        ssh_target_override: Option<&str>,
    ) -> Result<FilePushOutcome, MultiBoxError> {
        validate_box_host_id(host_id)?;
        if host_id == RESERVED_HOST_LOCAL {
            return Err(MultiBoxError::InvalidInput(
                "file_push requires a remote host_id, not 'local'".into(),
            ));
        }

        let (local_str, byte_len, safe_filename) = validate_local_upload_file(local_path)?;

        let remote_path = match remote_dest_override {
            Some(dest) => {
                validate_remote_artifact_path(dest)?;
                dest.to_owned()
            }
            None => {
                let dest = format!("/tmp/{safe_filename}");
                validate_remote_artifact_path(&dest)?;
                dest
            }
        };

        let ssh_target = match ssh_target_override {
            Some(t) => t.to_owned(),
            None => tracker
                .get(host_id)
                .and_then(|s| s.ssh_target)
                .unwrap_or_else(|| host_id.to_owned()),
        };
        validate_ssh_target(&ssh_target)?;

        let control_dir = ensure_hardened_dir(&self.control_dir)?;
        let control_path = control_dir.join("%C");
        let cp_str = validate_control_path_str(&control_path)?.to_owned();
        let check_args = build_ssh_control_check_args(&ssh_target, &control_path)?;
        let check_out = self.runner.run("ssh", &check_args)?;
        if !check_out.success() {
            let stderr = String::from_utf8_lossy(&check_out.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                format!("ssh -O check exited with status {}", check_out.status_code)
            } else {
                stderr
            };
            let _ = tracker.record_probe_failure(host_id, detail.clone(), false);
            return Err(MultiBoxError::ControlMasterUnavailable {
                host_id: host_id.to_owned(),
                details: detail,
            });
        }
        let _ = tracker.record_probe_success(host_id);

        let remote_spec = format!("{ssh_target}:{remote_path}");
        let scp_args = vec![
            "-s".into(),
            "-o".into(),
            "ControlMaster=no".into(),
            "-o".into(),
            format!("ControlPath={cp_str}"),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ForwardAgent=no".into(),
            "-o".into(),
            "ConnectTimeout=5".into(),
            "--".into(),
            local_str,
            remote_spec,
        ];
        let scp_out = self.runner.run("scp", &scp_args)?;
        if !scp_out.success() {
            let stderr = String::from_utf8_lossy(&scp_out.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                format!("scp exited with status {}", scp_out.status_code)
            } else {
                stderr
            };
            return Err(MultiBoxError::TransferFailed {
                host_id: host_id.to_owned(),
                details: detail,
            });
        }

        Ok(FilePushOutcome {
            host_id: host_id.to_owned(),
            local_path: local_path.to_path_buf(),
            remote_path,
            byte_len,
            control_master_checked: true,
        })
    }
}

fn validated_artifact_extension(remote_path: &str) -> Option<String> {
    let path = Path::new(remote_path);
    owo_ctl::artifacts::artifact_kind_from_path(path)?;
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    (!ext.is_empty() && ext.bytes().all(|b| b.is_ascii_lowercase())).then_some(ext)
}

fn validate_local_upload_file(path: &Path) -> Result<(String, u64, String), MultiBoxError> {
    let raw = path
        .to_str()
        .ok_or_else(|| MultiBoxError::InvalidInput("local upload path must be valid UTF-8".into()))?;
    if raw.is_empty()
        || !path.is_absolute()
        || raw.bytes().any(|b| b == 0 || b < 0x20)
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(MultiBoxError::InvalidInput(format!(
            "unsafe local upload path '{raw}'"
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                MultiBoxError::Storage(DbError::SymlinkRefused(path.to_path_buf()))
            } else {
                MultiBoxError::io(format!("open upload file '{}'", path.display()), err)
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|err| MultiBoxError::io(format!("fstat upload file '{}'", path.display()), err))?;
    if !meta.is_file() {
        return Err(MultiBoxError::InvalidInput(format!(
            "upload path '{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_ARTIFACT_PULL_BYTES {
        return Err(MultiBoxError::InvalidInput(format!(
            "upload file '{}' ({} B) exceeds max size {MAX_ARTIFACT_PULL_BYTES} B",
            path.display(),
            meta.len()
        )));
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MultiBoxError::InvalidInput("upload file missing valid filename".into()))?;
    let sanitized: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_start_matches(['.', '-']);
    let safe_name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "upload".to_owned()
    } else {
        trimmed.chars().take(180).collect()
    };
    Ok((raw.to_owned(), meta.len(), safe_name))
}

/// Auth switch tier per `v2-master.md` §8 (`Tier 1` zero-restart vs `Tier 2/3` handoff flow),
/// canonically defined in `owo_ctl::agent_profile`.
pub use owo_ctl::agent_profile::AuthSwitchTier;

/// Read-only, metadata-only reference returned by `owo-authd` (`auth.resolve_ref`).
/// Never carries raw Keychain credential bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAuthRef {
    pub host_id: String,
    pub provider: String,
    pub profile: String,
    pub provider_kind: String,
    #[serde(default)]
    pub env_var: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain_ref: Option<String>,
    #[serde(default)]
    pub non_secret_env: BTreeMap<String, String>,
}

/// Dangerous environment variables that `auth.resolve_ref` MUST NEVER inject into child processes
/// (linker/runtime code-injection hooks, shell hijacks, git/SSH overrides, CA/TLS overrides, proxies,
/// and OwO control-plane internals).
const FORBIDDEN_INJECTED_ENV_VARS: &[&str] = &[
    "PATH",
    "IFS",
    "ENV",
    "BASH_ENV",
    "ZDOTDIR",
    "SHELLOPTS",
    "PS4",
    "CDPATH",
    "HOME",
    "USER",
    "SHELL",
    "TMPDIR",
    "PROMPT_COMMAND",
    "FPATH",
    "GLOBIGNORE",
    "OWO_HOME",
    "OWO_CTL_SOCK",
    "OWO_SESSION_ID",
    "NODE_OPTIONS",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "RUBYOPT",
    "RUBYLIB",
    "PERL5OPT",
    "PERL5LIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

/// Validates an environment variable name returned by `auth.resolve_ref` before child injection.
pub fn validate_injected_env_var_name(name: &str) -> Result<(), MultiBoxError> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !(bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(MultiBoxError::InvalidInput(
            "invalid environment variable name in auth.resolve_ref".into(),
        ));
    }
    if name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || name.starts_with("BASH_FUNC_")
        || FORBIDDEN_INJECTED_ENV_VARS.contains(&name)
    {
        return Err(MultiBoxError::InvalidInput(format!(
            "forbidden environment variable '{name}' in auth.resolve_ref"
        )));
    }
    if owo_ctl::keychain::contains_raw_credential(name) {
        return Err(MultiBoxError::InvalidInput(
            "raw credential material is forbidden in env var name".into(),
        ));
    }
    Ok(())
}

fn validate_resolved_profile_slug(profile: &str) -> Result<(), MultiBoxError> {
    let bytes = profile.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
    {
        return Err(MultiBoxError::InvalidInput(
            "invalid profile slug in auth.resolve_ref".into(),
        ));
    }
    Ok(())
}

impl ResolvedAuthRef {
    /// Validates all metadata fields, requested `(expected_host_id, expected_provider, expected_profile)`
    /// binding, `keychain_ref` ownership, and `non_secret_env` entries fail-closed before reading
    /// Keychain or injecting into a child process. Returns the verified [`KeychainRef`] when present.
    pub fn validate_for(
        &self,
        expected_host_id: &str,
        expected_provider: &str,
        expected_profile: Option<&str>,
    ) -> Result<Option<owo_ctl::keychain::KeychainRef>, MultiBoxError> {
        validate_box_host_id(&self.host_id)?;
        let _ = validate_auth_label(&self.provider, "provider")?;
        validate_resolved_profile_slug(&self.profile)?;
        if owo_ctl::keychain::contains_raw_credential(&self.host_id)
            || owo_ctl::keychain::contains_raw_credential(&self.provider)
            || owo_ctl::keychain::contains_raw_credential(&self.profile)
            || owo_ctl::keychain::contains_raw_credential(&self.provider_kind)
        {
            return Err(MultiBoxError::InvalidInput(
                "raw credential material is forbidden in auth.resolve_ref metadata".into(),
            ));
        }
        if self.host_id != expected_host_id
            || self.provider != expected_provider
            || expected_profile.is_some_and(|p| self.profile != p)
        {
            return Err(MultiBoxError::InvalidInput(
                "auth.resolve_ref target does not match requested (host_id, provider, profile)"
                    .into(),
            ));
        }
        if !self.env_var.is_empty() {
            validate_injected_env_var_name(&self.env_var)?;
        }
        let verified_ref = if let Some(ref uri) = self.keychain_ref {
            if self.env_var.is_empty() {
                return Err(MultiBoxError::InvalidInput(
                    "auth.resolve_ref returned keychain_ref without env_var".into(),
                ));
            }
            let parsed = owo_ctl::keychain::KeychainRef::parse_uri(uri)
                .map_err(|err| MultiBoxError::InvalidInput(err.to_string()))?;
            let expected = owo_ctl::keychain::KeychainRef::for_profile(
                &self.host_id,
                &self.provider,
                &self.profile,
            )
            .map_err(|err| MultiBoxError::InvalidInput(err.to_string()))?;
            if parsed != expected {
                return Err(MultiBoxError::InvalidInput(
                    "keychain_ref does not match resolved (host_id, provider, profile)".into(),
                ));
            }
            Some(parsed)
        } else {
            None
        };
        for (env_name, env_val) in &self.non_secret_env {
            validate_injected_env_var_name(env_name)?;
            if env_val.len() > 1024
                || env_val.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
                || owo_ctl::keychain::contains_raw_credential(env_val)
            {
                return Err(MultiBoxError::InvalidInput(format!(
                    "unsafe non_secret_env value for '{env_name}'"
                )));
            }
        }
        Ok(verified_ref)
    }
}

/// Injectable metadata-only seam querying `owo-authd` (`auth.resolve_ref`) over `owod.sock`.
pub trait AuthRefResolver: Send + Sync {
    fn resolve_ref(
        &self,
        host_id: &str,
        provider: &str,
        profile: Option<&str>,
    ) -> Result<ResolvedAuthRef, MultiBoxError>;

    /// Returns `true` only for [`UnconfiguredAuthRefResolver`] so [`crate::PtydDaemon::start`]
    /// auto-wires the live `owod.sock` resolver without overriding custom test doubles.
    fn is_unconfigured(&self) -> bool {
        false
    }
}

/// Default unconfigured [`AuthRefResolver`] used in standalone unit tests without a hub.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnconfiguredAuthRefResolver;

impl AuthRefResolver for UnconfiguredAuthRefResolver {
    fn resolve_ref(
        &self,
        host_id: &str,
        provider: &str,
        _profile: Option<&str>,
    ) -> Result<ResolvedAuthRef, MultiBoxError> {
        Err(MultiBoxError::AuthHandoffFailed(format!(
            "auth.resolve_ref unavailable for provider '{provider}' on host '{host_id}' (no owod resolver configured)"
        )))
    }

    fn is_unconfigured(&self) -> bool {
        true
    }
}

/// Injectable auth rotation hook invoked between stopping Tier 2/3 sessions and respawning
/// them under the rotated account/profile (wired to `owo-authd` in production).
pub trait AuthRotationHook: Send + Sync {
    fn rotate_auth(
        &self,
        provider: &str,
        target_profile: &str,
        tier: AuthSwitchTier,
        handoff_files: &[PathBuf],
    ) -> Result<(), MultiBoxError>;

    /// Optional provider-specific environment overrides (`AWS_PROFILE`, `CODEX_HOME`,
    /// `CLAUDE_CONFIG_DIR`, etc.) injected into respawned PTY processes strictly in memory.
    fn resolve_spawn_env(
        &self,
        _provider: &str,
        _target_profile: &str,
        _tier: AuthSwitchTier,
    ) -> Result<Vec<(String, String)>, MultiBoxError> {
        Ok(Vec::new())
    }

    /// Returns `true` only for [`NoopAuthRotationHook`] so [`crate::PtydDaemon::start`] can
    /// auto-wire the live `owod`-backed hook without overriding custom hooks in tests.
    fn is_noop(&self) -> bool {
        false
    }
}

/// Default no-op auth rotation hook used when `owo-authd` has already rotated credentials
/// or in standalone local runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAuthRotationHook;

impl AuthRotationHook for NoopAuthRotationHook {
    fn rotate_auth(
        &self,
        _provider: &str,
        _target_profile: &str,
        _tier: AuthSwitchTier,
        _handoff_files: &[PathBuf],
    ) -> Result<(), MultiBoxError> {
        Ok(())
    }

    fn is_noop(&self) -> bool {
        true
    }
}

/// Builds non-secret provider-specific environment overrides (`AWS_PROFILE`, `CODEX_HOME`,
/// `CLAUDE_CONFIG_DIR`, `OWO_AUTH_CONFIG_DIR`) for a rotated `(provider, target_profile)`.
#[must_use]
pub fn provider_profile_env_vars(
    provider: &str,
    target_profile: &str,
    config_dir: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if provider == "aws" && !target_profile.is_empty() {
        env.push(("AWS_PROFILE".to_owned(), target_profile.to_owned()));
    }
    if let Some(dir) = config_dir
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r'))
    {
        match provider {
            "codex" => env.push(("CODEX_HOME".to_owned(), dir.to_owned())),
            "claude" => env.push(("CLAUDE_CONFIG_DIR".to_owned(), dir.to_owned())),
            _ => {}
        }
        env.push(("OWO_AUTH_CONFIG_DIR".to_owned(), dir.to_owned()));
    }
    env
}

/// Summary of an executed Tier 1 / Tier 2 / Tier 3 auth handoff flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthHandoffReport {
    pub provider: String,
    pub target_profile: String,
    pub tier: AuthSwitchTier,
    pub affected_sessions: Vec<String>,
    pub handoff_files: Vec<String>,
    pub restarted_sessions: Vec<String>,
}

/// Validates an auth `provider` or `target_profile` token against PTY control-character injection.
pub fn validate_auth_label(value: &str, field: &str) -> Result<String, MultiBoxError> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'))
    {
        return Err(MultiBoxError::InvalidInput(format!(
            "invalid {field} '{value}': only ASCII alphanumeric, '-', '_', '.', '@' allowed"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Generates the deterministic handoff Markdown file path (`<scratch_dir>/handoff-<session_id>.md`)
/// after hardening `scratch_dir` to `0700` and rejecting unsafe session IDs.
pub fn prepare_handoff_markdown_path(
    scratch_dir: &Path,
    session_id: &str,
) -> Result<PathBuf, MultiBoxError> {
    if session_id.is_empty()
        || session_id.len() > 128
        || session_id
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        || session_id.contains("..")
    {
        return Err(MultiBoxError::InvalidInput(format!(
            "unsafe session_id '{session_id}' for handoff markdown path"
        )));
    }
    let dir = ensure_hardened_dir(scratch_dir)?;
    Ok(dir.join(format!("handoff-{session_id}.md")))
}

/// Builds the concise agent handoff write prompt sent via `session.send` prior to Tier 2/3 stop.
#[must_use]
pub fn build_handoff_write_prompt(handoff_path: &Path, target_profile: &str) -> String {
    format!(
        "Write a concise Markdown handoff summary of current progress and next steps to {} before switching to profile '{}'.\n",
        handoff_path.display(),
        target_profile
    )
}

/// Builds the concise agent resume prompt sent via `session.send` after Tier 2/3 respawn.
#[must_use]
pub fn build_handoff_resume_prompt(handoff_path: &Path, target_profile: &str) -> String {
    format!(
        "Auth profile switched to '{}'. Read {} and continue seamlessly.\n",
        target_profile,
        handoff_path.display()
    )
}

fn verify_regular_file_sha256(
    path: &Path,
    host_id: &str,
    expected_sha256_lower: &str,
    expected_byte_len: Option<u64>,
    verify_owner_uid: bool,
) -> Result<u64, MultiBoxError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                MultiBoxError::Storage(DbError::SymlinkRefused(path.to_path_buf()))
            } else {
                MultiBoxError::io(format!("open artifact '{}'", path.display()), err)
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|err| MultiBoxError::io(format!("fstat artifact '{}'", path.display()), err))?;
    if !meta.is_file() {
        return Err(MultiBoxError::InvalidInput(format!(
            "artifact '{}' is not a regular file",
            path.display()
        )));
    }
    if verify_owner_uid {
        let expected_uid = current_euid();
        if meta.uid() != expected_uid {
            return Err(MultiBoxError::Storage(DbError::InsecurePermissions {
                path: path.to_path_buf(),
                mode: meta.mode() & 0o777,
                uid: meta.uid(),
                expected_uid,
                reason: "artifact file is not owned by current user".into(),
            }));
        }
    }
    if meta.len() > MAX_ARTIFACT_PULL_BYTES {
        return Err(MultiBoxError::InvalidInput(format!(
            "artifact '{}' ({} B) exceeds max size {MAX_ARTIFACT_PULL_BYTES} B",
            path.display(),
            meta.len()
        )));
    }
    let (actual, byte_len) = sha256_reader(&mut file)?;
    if actual != expected_sha256_lower {
        return Err(MultiBoxError::ChecksumMismatch {
            host_id: host_id.to_owned(),
            expected: expected_sha256_lower.to_owned(),
            actual,
        });
    }
    if let Some(exp_len) = expected_byte_len {
        if exp_len > 0 && byte_len != exp_len {
            return Err(MultiBoxError::TransferFailed {
                host_id: host_id.to_owned(),
                details: format!("artifact byte_len mismatch: expected {exp_len}, got {byte_len}"),
            });
        }
    }
    Ok(byte_len)
}

/// Computes lowercase hex FIPS 180-4 SHA-256 of an in-memory byte slice via `owo-ctl`.
#[must_use]
pub fn sha256_bytes(data: &[u8]) -> String {
    owo_ctl::sha256_hex(data)
}

fn sha256_reader<R: Read>(reader: &mut R) -> Result<(String, u64), MultiBoxError> {
    let mut hasher = owo_ctl::Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|err| MultiBoxError::io("read bytes for sha256", err))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_ARTIFACT_PULL_BYTES {
            return Err(MultiBoxError::InvalidInput(format!(
                "artifact stream exceeded max size {MAX_ARTIFACT_PULL_BYTES} B"
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok((hasher.finalize_hex(), total))
}
