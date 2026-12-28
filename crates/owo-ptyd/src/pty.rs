//! Real macOS POSIX PTY host (`posix_openpt` + `TIOCPTYGNAME` + `setsid` + `TIOCSCTTY`),
//! per-session bounded `4 MiB` / `5,000`-line [`ScrollbackRing`], non-blocking bounded
//! master writes, automatic zombie reaping, and bidirectional `stream.open` VT100
//! `socketpair` viewer fan-out that survives `OwO Mux` and `owod` restarts.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, OsStr, OsString};
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use owo_ctl::{
    set_current_thread_qos, set_fd_cloexec, set_nosigpipe, wait_ready, ErrorCode, FdPoller,
    FdPollerWaker, PollEvent, PollInterest, ThreadQos,
};
use serde_json::{json, Value};

use crate::agent_profile::{
    parse_osc_program_status, parse_osc_session_resume, parse_osc_telemetry_payload,
    probe_foreground_process_name, OscProgramStatus, OscSessionResume, SessionTelemetry,
    MAX_OSC_PAYLOAD_BYTES,
};
use crate::ring::{
    redact_log_chunk, ScrollbackRing, DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES,
};

/// Maximum buffered bytes per attached viewer before evicting the stalled viewer (`4 MiB`).
const VIEWER_QUEUE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// 4-byte magic prefix for replay-framed PTY `stream.open` socketpairs (`pty-framed.<session_id>`).
pub const PTY_REPLAY_HEADER_MAGIC: &[u8; 4] = b"OWOR";

/// Protocol version encoded in the 16-byte replay-framed PTY stream header.
pub const PTY_REPLAY_HEADER_VERSION: u32 = 1;

/// Fixed byte length of the replay-framed PTY stream header (`magic[4] || version_be[4] || replay_bytes_be[8]`).
pub const PTY_REPLAY_HEADER_LEN: usize = 16;

/// Attach framing mode for a `stream.open` PTY `socketpair`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayFraming {
    /// Raw VT100 bytes: historical scrollback snapshot followed immediately by live bytes.
    #[default]
    Raw,
    /// Fixed 16-byte `OWOR` header declaring exact `replay_bytes: u64`, followed by those
    /// `replay_bytes` of historical scrollback and then raw unframed live PTY bytes.
    Framed,
}

/// Encodes the 16-byte big-endian `OWOR` replay-boundary header for `pty-framed.<session_id>`.
#[must_use]
pub fn encode_replay_header(replay_bytes: u64) -> [u8; PTY_REPLAY_HEADER_LEN] {
    let mut out = [0u8; PTY_REPLAY_HEADER_LEN];
    out[0..4].copy_from_slice(PTY_REPLAY_HEADER_MAGIC);
    out[4..8].copy_from_slice(&PTY_REPLAY_HEADER_VERSION.to_be_bytes());
    out[8..16].copy_from_slice(&replay_bytes.to_be_bytes());
    out
}

/// Decodes and validates a 16-byte `OWOR` replay-boundary header, failing closed on bad magic/version.
pub fn decode_replay_header(header: &[u8; PTY_REPLAY_HEADER_LEN]) -> Result<u64, PtyError> {
    if &header[0..4] != PTY_REPLAY_HEADER_MAGIC {
        return Err(PtyError::InvalidParams(
            "invalid PTY replay header magic".into(),
        ));
    }
    let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if version != PTY_REPLAY_HEADER_VERSION {
        return Err(PtyError::InvalidParams(format!(
            "unsupported PTY replay header version {version}"
        )));
    }
    Ok(u64::from_be_bytes([
        header[8], header[9], header[10], header[11], header[12], header[13], header[14],
        header[15],
    ]))
}

/// Steady-state retained capacity cap for each viewer's drain scratch buffer (`64 KiB`).
const VIEWER_DRAIN_RETAIN_BYTES: usize = 64 * 1024;

/// Terminal program name advertised to spawned PTY child processes.
const DEFAULT_TERM_PROGRAM: &str = "OwO-Mux";

/// Fallback UTF-8 locale applied only when neither `LANG` nor `LC_ALL` is configured.
const DEFAULT_UTF8_LANG: &str = "en_US.UTF-8";

/// Bounded semantic PTY log queue capacity (`try_send`, never blocks PTY I/O).
pub const DEFAULT_PTY_LOG_QUEUE_CAPACITY: usize = 256;

/// Hard byte cap per emitted PTY log message so `log.emit` frames stay small.
pub const MAX_PTY_LOG_CHUNK_BYTES: usize = 16 * 1024;

/// Minimum interval between rate-limited semantic events (`bell`, `title_changed`, `agent_state`).
const SEMANTIC_EVENT_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Quiescence duration after last output before transitioning `agent_state` from `busy` to `idle`.
const IDLE_QUIESCENCE: Duration = Duration::from_secs(2);

/// Maximum OSC payload bytes buffered across PTY read chunks while scanning for OSC 0/2/7/133/7501/7577/21337.
const MAX_OSC_BUF_BYTES: usize = MAX_OSC_PAYLOAD_BYTES;

/// Maximum characters preserved in a redacted `title_changed` semantic event.
const MAX_SEMANTIC_TITLE_CHARS: usize = 128;

/// Burst allowance for OSC 133 `command_started` / `command_finished` edge events before
/// steady-state 1/s rate-limiting engages.
const COMMAND_EVENT_BURST_CAP: u32 = 8;

/// PTY master read buffer size (`16 KiB`).
const PTY_READ_BUF_BYTES: usize = 16 * 1024;

/// Bounded deadline for writing input bytes to a PTY master descriptor so a stalled child
/// can never deadlock `master_writer` or the `owo-ptyd` control loop.
const PTY_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// PTY error type mapping cleanly to `owo-ctl` [`ErrorCode`].
#[derive(Debug)]
#[non_exhaustive]
pub enum PtyError {
    InvalidParams(String),
    Io { context: String, source: io::Error },
    Exited(String),
    LockPoisoned,
}

impl PtyError {
    /// Maps this error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidParams(_) => ErrorCode::InvalidParams,
            Self::Exited(_) => ErrorCode::Unavailable,
            Self::Io { source, .. } if source.kind() == io::ErrorKind::TimedOut => {
                ErrorCode::Timeout
            }
            Self::Io { .. } | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg) => write!(f, "invalid PTY params: {msg}"),
            Self::Io { context, source } => write!(f, "PTY I/O error ({context}): {source}"),
            Self::Exited(msg) => write!(f, "PTY session exited: {msg}"),
            Self::LockPoisoned => write!(f, "PTY internal lock poisoned"),
        }
    }
}

impl std::error::Error for PtyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Zeroizing in-memory secret env-var bundle injected into `Command::env(...)` right before
/// PTY spawn and dropped immediately afterward. Never stored in `PtySpawnConfig`,
/// `spawn_configs`, `ptyd.db`, `StateTable`, or logs.
#[derive(Default)]
pub struct EphemeralSecretEnv {
    entries: Vec<(String, owo_ctl::keychain::CredentialBlob)>,
}

impl EphemeralSecretEnv {
    /// Creates an empty zeroizing secret env bundle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces an env var binding with a zeroizing [`CredentialBlob`].
    pub fn push(&mut self, env_name: String, cred: owo_ctl::keychain::CredentialBlob) {
        self.entries.retain(|(existing, _)| existing != &env_name);
        self.entries.push((env_name, cred));
    }
}

impl fmt::Debug for EphemeralSecretEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EphemeralSecretEnv(count={})", self.entries.len())
    }
}

/// Configuration for spawning a live POSIX PTY child process.
#[derive(Debug, Clone)]
pub struct PtySpawnConfig {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
    pub max_ring_bytes: usize,
    pub max_ring_lines: usize,
    pub initial_scrollback: Vec<u8>,
}

impl Default for PtySpawnConfig {
    fn default() -> Self {
        Self {
            program: "/bin/sh".to_owned(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            max_ring_bytes: DEFAULT_MAX_RING_BYTES,
            max_ring_lines: DEFAULT_MAX_RING_LINES,
            initial_scrollback: Vec::new(),
        }
    }
}

/// Canonical `owod` `log.emit` `kind` produced by PTY sessions.
///
/// Raw terminal input and raw terminal output (`pty_out`) are never streamed into `owo-log.db`
/// (#314, #315); `ScrollbackRing` owns raw replay while `owo-ptyd` emits bounded semantic
/// `Event` records instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyLogDirection {
    Event,
}

impl PtyLogDirection {
    /// Canonical `owod` `LogKind` wire string.
    #[must_use]
    pub const fn as_log_kind(self) -> &'static str {
        match self {
            Self::Event => "event",
        }
    }
}

/// Semantic PTY lifecycle/activity record queued for non-blocking `owod` `log.emit` delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyLogChunk {
    pub session_id: String,
    pub direction: PtyLogDirection,
    pub message: String,
    pub payload: Value,
}

/// Explicit Open Telemetry update extracted from live PTY OSC sequences
/// (`0`/`2`/`7`/`133`/`7501`/`7577`/`21337`) or natural child process exit.
#[derive(Debug, Clone, PartialEq)]
pub enum PtyTelemetryUpdate {
    Osc7Cwd { path: String, host: String },
    TerminalTitle(Option<String>),
    ActiveCommand(Option<String>),
    ProgramStatus(OscProgramStatus),
    SessionResume(OscSessionResume),
    CompactTelemetry(Box<SessionTelemetry>),
    ChildExited,
}

/// Non-blocking telemetry update emitted by a [`PtyIoPool`] shard for `owo-ptyd`.
#[derive(Debug, Clone, PartialEq)]
pub struct PtyTelemetryEvent {
    pub session_id: String,
    pub child_pid: u32,
    pub update: PtyTelemetryUpdate,
}

/// Snapshot of live PTY metrics (scrollback bounds, attached viewers, dropped log count).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyMetrics {
    pub child_pid: u32,
    pub alive: bool,
    pub cols: u16,
    pub rows: u16,
    pub ring_bytes: usize,
    pub ring_lines: usize,
    pub evicted_bytes: u64,
    pub evicted_lines: u64,
    pub attached_viewers: usize,
    pub dropped_log_chunks: u64,
}

/// Minimum and maximum `UserInteractive` `FdPoller` shard threads in [`PtyIoPool`].
const PTY_IO_SHARD_MIN: usize = 2;
const PTY_IO_SHARD_MAX: usize = 4;

/// Maximum master PTY reads processed per poll wakeup before yielding to sibling sessions/viewers.
const MAX_MASTER_READS_PER_EVENT: usize = 4;

/// Maximum viewer inbound reads processed per poll wakeup.
const MAX_VIEWER_READS_PER_EVENT: usize = 4;

/// Bounded per-session viewer->master non-blocking input queue high/low water marks (`64 KiB` / `32 KiB`).
const MASTER_IN_QUEUE_MAX_BYTES: usize = 64 * 1024;
const MASTER_IN_QUEUE_LOW_WATER: usize = MASTER_IN_QUEUE_MAX_BYTES / 2;

/// Non-blocking retry interval/count for reaping a naturally exited child after PTY EOF.
const NATURAL_REAP_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const NATURAL_REAP_MAX_RETRIES: u8 = 5;

struct StreamCloseGuard {
    stream_id: u32,
    tx: Sender<u32>,
}

impl Drop for StreamCloseGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(self.stream_id);
    }
}

enum ShardCmd {
    AddSession {
        session_key: u64,
        master_read_fd: OwnedFd,
        ring: Arc<Mutex<ScrollbackRing>>,
        attached_viewers: Arc<AtomicUsize>,
        child: Arc<Mutex<Child>>,
        alive: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
        log_sink: PtyLogSink,
        telemetry_sink: PtyTelemetrySink,
        reply: SyncSender<Result<(), PtyError>>,
    },
    AttachViewer {
        session_key: u64,
        viewer_id: u64,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
        framing: ReplayFraming,
        close_notify: Option<(u32, Sender<u32>)>,
        reply: SyncSender<Result<(), PtyError>>,
    },
    RemoveSession {
        session_key: u64,
        reply: SyncSender<()>,
    },
}

struct ShardHandle {
    cmd_tx: Mutex<Option<Sender<ShardCmd>>>,
    waker: FdPollerWaker,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ShardHandle {
    fn send(&self, cmd: ShardCmd) -> Result<(), PtyError> {
        {
            let guard = self.cmd_tx.lock().map_err(|_| PtyError::LockPoisoned)?;
            let tx = guard
                .as_ref()
                .ok_or_else(|| PtyError::Exited("PTY I/O pool shut down".into()))?;
            tx.send(cmd)
                .map_err(|_| PtyError::Exited("PTY I/O shard exited".into()))?;
        }
        let _ = self.waker.wake();
        Ok(())
    }

    fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        if let Ok(mut tx) = self.cmd_tx.lock() {
            *tx = None;
        }
        let _ = self.waker.wake();
    }
}

impl Drop for ShardHandle {
    fn drop(&mut self) {
        self.signal_shutdown();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

static GLOBAL_PTY_IO_POOL: Mutex<Option<Arc<PtyIoPool>>> = Mutex::new(None);

/// Fixed-size sharded `UserInteractive` `FdPoller` I/O pool multiplexing all live PTY master
/// descriptors, attached viewer `socketpair`s, on-demand `EVFILT_WRITE`, and on-demand
/// `EVFILT_TIMER` idle quiescence timers with `0%` idle CPU.
pub struct PtyIoPool {
    shards: Vec<ShardHandle>,
    next_shard: AtomicUsize,
    next_session_key: AtomicU64,
}

impl PtyIoPool {
    /// Returns the default shard count: `clamp(available_parallelism() / 2, 2, 4)`.
    #[must_use]
    pub fn default_shard_count() -> usize {
        thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .saturating_div(2)
            .clamp(PTY_IO_SHARD_MIN, PTY_IO_SHARD_MAX)
    }

    /// Creates a dedicated `PtyIoPool` with `shard_count.clamp(1, 4)` `UserInteractive` shards.
    pub fn new(shard_count: usize) -> Result<Arc<Self>, PtyError> {
        let count = shard_count.clamp(1, PTY_IO_SHARD_MAX);
        let mut shards = Vec::with_capacity(count);
        for idx in 0..count {
            let poller = FdPoller::new().map_err(|err| {
                PtyError::io(
                    format!("create FdPoller for shard {idx}"),
                    io::Error::other(err.to_string()),
                )
            })?;
            let waker = poller.waker();
            let (cmd_tx, cmd_rx) = mpsc::channel::<ShardCmd>();
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_clone = Arc::clone(&shutdown);
            let join = thread::Builder::new()
                .name(format!("ptyd-io-{idx}"))
                .spawn(move || {
                    if let Err(err) = set_current_thread_qos(ThreadQos::UserInteractive) {
                        eprintln!(
                            "owo-ptyd: failed to set UserInteractive QoS on ptyd-io-{idx}: {err}"
                        );
                    }
                    run_io_shard(poller, cmd_rx, shutdown_clone);
                })
                .map_err(|err| PtyError::io(format!("spawn PTY I/O shard {idx}"), err))?;
            shards.push(ShardHandle {
                cmd_tx: Mutex::new(Some(cmd_tx)),
                waker,
                shutdown,
                join: Some(join),
            });
        }
        Ok(Arc::new(Self {
            shards,
            next_shard: AtomicUsize::new(0),
            next_session_key: AtomicU64::new(1),
        }))
    }

    /// Creates a dedicated `PtyIoPool` using [`Self::default_shard_count`].
    pub fn with_default_shards() -> Result<Arc<Self>, PtyError> {
        Self::new(Self::default_shard_count())
    }

    fn global() -> Result<Arc<Self>, PtyError> {
        let mut guard = GLOBAL_PTY_IO_POOL
            .lock()
            .map_err(|_| PtyError::LockPoisoned)?;
        if let Some(pool) = guard.as_ref() {
            return Ok(Arc::clone(pool));
        }
        let pool = Self::with_default_shards()?;
        *guard = Some(Arc::clone(&pool));
        Ok(pool)
    }

    /// Number of `UserInteractive` `FdPoller` shard threads in this pool.
    #[must_use]
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    fn alloc_session_slot(&self) -> (usize, u64) {
        let shard_idx = self.next_shard.fetch_add(1, Ordering::Relaxed) % self.shards.len();
        let session_key = self.next_session_key.fetch_add(1, Ordering::Relaxed);
        (shard_idx, session_key)
    }
}

impl Drop for PtyIoPool {
    fn drop(&mut self) {
        // Wake all shards up front so they exit in parallel before `ShardHandle::drop` joins them.
        for shard in &self.shards {
            shard.signal_shutdown();
        }
    }
}

fn is_non_empty_env(val: Option<&std::ffi::OsStr>) -> bool {
    val.is_some_and(|v| !v.is_empty())
}

fn build_default_pty_env(
    parent_lang: Option<&OsStr>,
    parent_lc_all: Option<&OsStr>,
    caller_env: &[(String, String)],
) -> Vec<(&'static str, &'static str)> {
    let mut defaults = vec![
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", DEFAULT_TERM_PROGRAM),
        ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
        ("PI_PROGRAM_STATUS", "1"),
    ];
    let caller_sets_locale = caller_env
        .iter()
        .any(|(k, _)| k == "LANG" || k == "LC_ALL");
    if !is_non_empty_env(parent_lang) && !is_non_empty_env(parent_lc_all) && !caller_sets_locale {
        defaults.push(("LANG", DEFAULT_UTF8_LANG));
    }
    defaults
}

fn has_parent_traversal(path: &Path) -> bool {
    path.components()
        .any(|comp| matches!(comp, Component::ParentDir))
}

fn resolve_active_release_bin_dir(
    owo_home: Option<&OsStr>,
    home: Option<&OsStr>,
    current_exe: Option<&Path>,
) -> Option<PathBuf> {
    let owo_root = owo_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|v| !v.is_empty())
                .map(|h| Path::new(h).join(".owo"))
        });

    if let Some(root) = owo_root {
        let release_dir = root.join("global").join("releases").join("current");
        let symlink_safe = match std::fs::read_link(&release_dir) {
            Ok(target) => !target.is_absolute() && !has_parent_traversal(&target),
            Err(_) => true,
        };
        if release_dir.is_absolute()
            && !has_parent_traversal(&release_dir)
            && symlink_safe
            && release_dir.is_dir()
        {
            let expected_uid = owo_ctl::transport::current_euid();
            // Canonical releases place `owo` in a real non-symlink `releases/current/bin/owo`;
            // verify ownership and non-group/world-writability before prepending to PTY PATH.
            let canonical_bin = release_dir.join("bin");
            let canonical_bin_trusted = std::fs::symlink_metadata(&canonical_bin)
                .ok()
                .is_some_and(|meta| {
                    !meta.file_type().is_symlink()
                        && meta.is_dir()
                        && meta.uid() == expected_uid
                        && (meta.permissions().mode() & 0o022) == 0
                });
            let canonical_owo_regular = std::fs::symlink_metadata(canonical_bin.join("owo"))
                .ok()
                .is_some_and(|meta| !meta.file_type().is_symlink() && meta.is_file());
            if canonical_bin_trusted && canonical_owo_regular {
                return Some(canonical_bin);
            }
            let legacy_owo_regular = std::fs::symlink_metadata(release_dir.join("owo"))
                .ok()
                .is_some_and(|meta| !meta.file_type().is_symlink() && meta.is_file());
            if legacy_owo_regular {
                return Some(release_dir);
            }
        }
    }

    if let Some(exe_dir) = current_exe.and_then(Path::parent) {
        if exe_dir.is_absolute()
            && !has_parent_traversal(exe_dir)
            && exe_dir.join("owo").is_file()
        {
            return Some(exe_dir.to_path_buf());
        }
    }

    None
}

fn prepend_path_dir(existing_path: Option<&OsStr>, bin_dir: &Path) -> Option<OsString> {
    let existing: Vec<PathBuf> = existing_path
        .filter(|p| !p.is_empty())
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    if existing.iter().any(|entry| entry == bin_dir) {
        return None;
    }
    std::env::join_paths(std::iter::once(bin_dir.to_path_buf()).chain(existing)).ok()
}

fn last_caller_env<'a>(caller_env: &'a [(String, String)], key: &str) -> Option<&'a OsStr> {
    caller_env
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| OsStr::new(v.as_str()))
}

struct PtyPathInputs<'a> {
    parent_owo_home: Option<&'a OsStr>,
    parent_home: Option<&'a OsStr>,
    parent_path: Option<&'a OsStr>,
    current_exe: Option<&'a Path>,
}

/// Computes an updated `PATH` with the active `owo` release bin directory prepended once without
/// clobbering or duplicating existing entries.
fn build_pty_path_with_release_bin(
    inputs: &PtyPathInputs<'_>,
    caller_env: &[(String, String)],
) -> Option<OsString> {
    let effective_owo_home =
        last_caller_env(caller_env, "OWO_HOME").or(inputs.parent_owo_home);
    let effective_home = last_caller_env(caller_env, "HOME").or(inputs.parent_home);
    let effective_path = last_caller_env(caller_env, "PATH").or(inputs.parent_path);

    resolve_active_release_bin_dir(effective_owo_home, effective_home, inputs.current_exe)
        .and_then(|bin_dir| prepend_path_dir(effective_path, &bin_dir))
}

fn is_login_shell_program(program: &str) -> bool {
    matches!(
        Path::new(program).file_name().and_then(|name| name.to_str()),
        Some("zsh" | "bash" | "fish" | "ksh" | "tcsh")
    )
}

struct PtyLogSink {
    session_id: String,
    tx: Option<SyncSender<PtyLogChunk>>,
    dropped: Arc<AtomicU64>,
}

impl PtyLogSink {
    fn emit_event(&self, event_name: &'static str, payload: Value) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        let chunk = PtyLogChunk {
            session_id: self.session_id.clone(),
            direction: PtyLogDirection::Event,
            message: event_name.to_owned(),
            payload,
        };
        if tx.try_send(chunk).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct PtyTelemetrySink {
    session_id: String,
    child_pid: u32,
    tx: Option<SyncSender<PtyTelemetryEvent>>,
    dropped: Arc<AtomicU64>,
}

impl PtyTelemetrySink {
    fn emit(&self, update: PtyTelemetryUpdate) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        if tx
            .try_send(PtyTelemetryEvent {
                session_id: self.session_id.clone(),
                child_pid: self.child_pid,
                update,
            })
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscState {
    Normal,
    Esc,
    Osc,
    OscEsc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentState {
    Unknown,
    Idle,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemanticEvent {
    name: &'static str,
    payload: Value,
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn clamp_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn is_sensitive_env_or_flag_key(raw_key: &str) -> bool {
    let key = raw_key
        .trim_start_matches('-')
        .to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    const SENSITIVE_SUBSTRS: &[&str] = &[
        "secret",
        "token",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "private-key",
        "credential",
        "auth_key",
        "access_key",
    ];
    SENSITIVE_SUBSTRS.iter().any(|needle| key.contains(needle))
}

fn redact_command_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_was_basic = false;
    for (idx, tok) in text.split(' ').enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if prev_was_basic && !tok.is_empty() {
            out.push_str("[REDACTED]");
            prev_was_basic = false;
            continue;
        }
        if tok.eq_ignore_ascii_case("basic") {
            out.push_str(tok);
            prev_was_basic = true;
            continue;
        }
        prev_was_basic = false;
        if let Some((k, v)) = tok.split_once('=') {
            if !v.is_empty() && is_sensitive_env_or_flag_key(k) {
                out.push_str(k);
                out.push_str("=[REDACTED]");
                continue;
            }
        }
        out.push_str(tok);
    }
    out
}

/// Strips control and Unicode bidi characters **before** redacting secrets (defeating bidi-split
/// token reconstitution), scrubs sensitive `KEY=value` / `Basic` tokens and known credential
/// formats, collapses whitespace, and caps output length for OSC 0/2/133/7501 titles and commands.
pub(crate) fn sanitize_osc_title_text(raw: &str, max_chars: usize) -> Option<String> {
    if raw.trim().is_empty() || max_chars == 0 {
        return None;
    }
    let bounded = clamp_utf8_prefix(raw, MAX_OSC_BUF_BYTES);
    let mut normalized = String::with_capacity(bounded.len().min(MAX_OSC_BUF_BYTES));
    let mut prev_space = true;
    for ch in bounded.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
            continue;
        }
        normalized.push(ch);
        prev_space = false;
    }
    let normalized_trimmed = normalized.trim();
    if normalized_trimmed.is_empty() {
        return None;
    }
    let redacted = redact_log_chunk(normalized_trimmed.as_bytes());
    let scrubbed = redact_command_secrets(&redacted);
    let capped: String = scrubbed.chars().take(max_chars).collect();
    let trimmed = capped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn percent_decode_osc_param(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(MAX_OSC_BUF_BYTES));
    let mut i = 0usize;
    while i < bytes.len() && out.len() < MAX_OSC_BUF_BYTES {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_osc133_command(parts: std::str::Split<'_, char>) -> Option<String> {
    for param in parts {
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        if key.eq_ignore_ascii_case("cmdline_url") {
            let decoded = percent_decode_osc_param(val);
            if let Some(clean) = sanitize_osc_title_text(&decoded, MAX_SEMANTIC_TITLE_CHARS) {
                return Some(clean);
            }
        } else if key.eq_ignore_ascii_case("cmdline") || key.eq_ignore_ascii_case("command") {
            if let Some(clean) = sanitize_osc_title_text(val, MAX_SEMANTIC_TITLE_CHARS) {
                return Some(clean);
            }
        }
    }
    None
}

/// Streaming parser turning raw PTY output chunks into rate-limited semantic session events
/// (`command_started`, `command_finished`, `bell`, `title_changed`, `agent_state`) with zero
/// raw terminal byte payloads emitted into `owo-log.db` (#315).
struct SemanticEventExtractor {
    osc_state: OscState,
    osc_buf: Vec<u8>,
    osc_overflow: bool,
    agent_state: AgentState,
    last_output_at: Option<Instant>,
    last_state_emit_at: Option<Instant>,
    last_bell_emit_at: Option<Instant>,
    last_title_emit_at: Option<Instant>,
    last_title: Option<String>,
    last_dynamic_title: Option<String>,
    last_active_command: Option<String>,
    last_osc7: Option<(String, String)>,
    cmd_tokens: u32,
    cmd_last_refill: Option<Instant>,
}

impl SemanticEventExtractor {
    fn new() -> Self {
        Self {
            osc_state: OscState::Normal,
            osc_buf: Vec::with_capacity(64),
            osc_overflow: false,
            agent_state: AgentState::Unknown,
            last_output_at: None,
            last_state_emit_at: None,
            last_bell_emit_at: None,
            last_title_emit_at: None,
            last_title: None,
            last_dynamic_title: None,
            last_active_command: None,
            last_osc7: None,
            cmd_tokens: COMMAND_EVENT_BURST_CAP,
            cmd_last_refill: None,
        }
    }

    fn feed_chunk(
        &mut self,
        chunk: &[u8],
        now: Instant,
        out: &mut Vec<SemanticEvent>,
        telemetry_out: &mut Vec<PtyTelemetryUpdate>,
    ) {
        let mut saw_non_osc_visible = false;
        let mut chunk_title: Option<Option<String>> = None;
        let mut chunk_cmd: Option<Option<String>> = None;

        for &b in chunk {
            match self.osc_state {
                OscState::Normal => match b {
                    0x1b => self.osc_state = OscState::Esc,
                    0x07 => self.maybe_emit_bell(now, out),
                    b if b >= 0x20 || b == b'\n' || b == b'\r' || b == b'\t' => {
                        saw_non_osc_visible = true;
                    }
                    _ => {}
                },
                OscState::Esc => {
                    if b == b']' {
                        self.osc_buf.clear();
                        self.osc_overflow = false;
                        self.osc_state = OscState::Osc;
                    } else {
                        self.osc_state = OscState::Normal;
                        if b == 0x07 {
                            self.maybe_emit_bell(now, out);
                        }
                    }
                }
                OscState::Osc => match b {
                    0x07 => {
                        self.finish_osc(
                            now,
                            out,
                            telemetry_out,
                            &mut chunk_title,
                            &mut chunk_cmd,
                        );
                        self.osc_state = OscState::Normal;
                    }
                    0x1b => {
                        self.osc_state = OscState::OscEsc;
                    }
                    _ => {
                        if self.osc_buf.len() < MAX_OSC_BUF_BYTES {
                            self.osc_buf.push(b);
                        } else {
                            self.osc_overflow = true;
                        }
                    }
                },
                OscState::OscEsc => {
                    if b == b'\\' {
                        self.finish_osc(
                            now,
                            out,
                            telemetry_out,
                            &mut chunk_title,
                            &mut chunk_cmd,
                        );
                        self.osc_state = OscState::Normal;
                    } else {
                        self.osc_buf.clear();
                        self.osc_overflow = false;
                        self.osc_state = if b == b']' {
                            OscState::Osc
                        } else {
                            OscState::Normal
                        };
                    }
                }
            }
        }

        // Coalesce passive title/command bursts to at most 1 final update each per chunk
        // so high-frequency spinner titles cannot saturate the shared `telemetry_tx` channel.
        if let Some(final_title) = chunk_title {
            if self.last_dynamic_title != final_title {
                self.last_dynamic_title = final_title.clone();
                telemetry_out.push(PtyTelemetryUpdate::TerminalTitle(final_title));
            }
        }
        if let Some(final_cmd) = chunk_cmd {
            if self.last_active_command != final_cmd {
                self.last_active_command = final_cmd.clone();
                telemetry_out.push(PtyTelemetryUpdate::ActiveCommand(final_cmd));
            }
        }

        if saw_non_osc_visible {
            self.last_output_at = Some(now);
            if self.agent_state != AgentState::Busy {
                self.transition_agent_state(AgentState::Busy, now, out);
            }
        }
    }

    fn on_tick(&mut self, now: Instant, out: &mut Vec<SemanticEvent>) {
        if self.agent_state == AgentState::Busy
            && self
                .last_output_at
                .is_some_and(|last| now.saturating_duration_since(last) >= IDLE_QUIESCENCE)
        {
            self.transition_agent_state(AgentState::Idle, now, out);
        }
    }

    const fn is_busy(&self) -> bool {
        matches!(self.agent_state, AgentState::Busy)
    }

    fn idle_remaining(&self, now: Instant) -> Option<Duration> {
        if self.agent_state != AgentState::Busy {
            return None;
        }
        let deadline = self.last_output_at? + IDLE_QUIESCENCE;
        Some(deadline.saturating_duration_since(now))
    }

    fn take_cmd_token(&mut self, now: Instant) -> bool {
        let last = self.cmd_last_refill.get_or_insert(now);
        let elapsed_secs = now.saturating_duration_since(*last).as_secs();
        if elapsed_secs > 0 {
            let add = u32::try_from(elapsed_secs).unwrap_or(u32::MAX);
            self.cmd_tokens = self
                .cmd_tokens
                .saturating_add(add)
                .min(COMMAND_EVENT_BURST_CAP);
            *last = now;
        }
        if self.cmd_tokens > 0 {
            self.cmd_tokens -= 1;
            true
        } else {
            false
        }
    }

    fn transition_agent_state(
        &mut self,
        next: AgentState,
        now: Instant,
        out: &mut Vec<SemanticEvent>,
    ) {
        if self.agent_state == next {
            return;
        }
        self.agent_state = next;
        let state_str = match next {
            AgentState::Busy => "busy",
            AgentState::Idle => "idle",
            AgentState::Unknown => return,
        };
        if self
            .last_state_emit_at
            .is_none_or(|t| now.saturating_duration_since(t) >= SEMANTIC_EVENT_MIN_INTERVAL)
        {
            self.last_state_emit_at = Some(now);
            out.push(SemanticEvent {
                name: "agent_state",
                payload: json!({ "event": "agent_state", "state": state_str }),
            });
        }
    }

    fn maybe_emit_bell(&mut self, now: Instant, out: &mut Vec<SemanticEvent>) {
        if self
            .last_bell_emit_at
            .is_none_or(|t| now.saturating_duration_since(t) >= SEMANTIC_EVENT_MIN_INTERVAL)
        {
            self.last_bell_emit_at = Some(now);
            out.push(SemanticEvent {
                name: "bell",
                payload: json!({ "event": "bell" }),
            });
        }
    }

    fn finish_osc(
        &mut self,
        now: Instant,
        out: &mut Vec<SemanticEvent>,
        telemetry_out: &mut Vec<PtyTelemetryUpdate>,
        chunk_title: &mut Option<Option<String>>,
        chunk_cmd: &mut Option<Option<String>>,
    ) {
        if self.osc_overflow || self.osc_buf.is_empty() {
            self.osc_buf.clear();
            self.osc_overflow = false;
            return;
        }
        let buf = std::mem::take(&mut self.osc_buf);
        let raw_lossy = String::from_utf8_lossy(&buf);
        let Some((code, body)) = raw_lossy.split_once(';') else {
            return;
        };
        match code {
            "133" => {
                let mut parts = body.split(';');
                match parts.next() {
                    Some("A") => {
                        *chunk_cmd = Some(None);
                        if self.agent_state == AgentState::Busy {
                            self.transition_agent_state(AgentState::Idle, now, out);
                        }
                    }
                    Some(kind @ ("B" | "C")) => {
                        if let Some(cmd) = parse_osc133_command(parts) {
                            *chunk_cmd = Some(Some(cmd));
                        }
                        if kind == "C" {
                            self.last_output_at = Some(now);
                            self.agent_state = AgentState::Busy;
                            if self.take_cmd_token(now) {
                                out.push(SemanticEvent {
                                    name: "command_started",
                                    payload: json!({ "event": "command_started" }),
                                });
                            }
                        }
                    }
                    Some("D") => {
                        *chunk_cmd = Some(None);
                        let exit_code = parts
                            .next()
                            .filter(|s| !s.is_empty())
                            .and_then(|s| s.parse::<i32>().ok());
                        if self.take_cmd_token(now) {
                            let payload = match exit_code {
                                Some(code) => {
                                    json!({ "event": "command_finished", "exit_code": code })
                                }
                                None => json!({ "event": "command_finished" }),
                            };
                            out.push(SemanticEvent {
                                name: "command_finished",
                                payload,
                            });
                        }
                    }
                    _ => {}
                }
            }
            "0" | "2" => {
                let clean = sanitize_osc_title_text(body, MAX_SEMANTIC_TITLE_CHARS);
                *chunk_title = Some(clean.clone());
                let Some(trimmed) = clean.as_deref() else {
                    return;
                };
                if self.last_title.as_deref() == Some(trimmed) {
                    return;
                }
                if self.last_title_emit_at.is_none_or(|t| {
                    now.saturating_duration_since(t) >= SEMANTIC_EVENT_MIN_INTERVAL
                }) {
                    self.last_title = Some(trimmed.to_owned());
                    self.last_title_emit_at = Some(now);
                    out.push(SemanticEvent {
                        name: "title_changed",
                        payload: json!({ "event": "title_changed", "title": trimmed }),
                    });
                }
            }
            "7" => {
                if let Ok(strict) = std::str::from_utf8(&buf) {
                    if let Some(raw_uri) = strict.strip_prefix("7;") {
                        if let Some((path, host)) = parse_osc7_cwd(raw_uri) {
                            let next = (path, host);
                            if self.last_osc7.as_ref() != Some(&next) {
                                self.last_osc7 = Some(next.clone());
                                telemetry_out.push(PtyTelemetryUpdate::Osc7Cwd {
                                    path: next.0,
                                    host: next.1,
                                });
                            }
                        }
                    }
                }
            }
            "7501" => {
                if let Ok(strict) = std::str::from_utf8(&buf) {
                    if let Some(status) = parse_osc_program_status(strict) {
                        telemetry_out.push(PtyTelemetryUpdate::ProgramStatus(status));
                    }
                }
            }
            "7577" => {
                if let Ok(strict) = std::str::from_utf8(&buf) {
                    if let Some(resume) = parse_osc_session_resume(strict) {
                        telemetry_out.push(PtyTelemetryUpdate::SessionResume(resume));
                    }
                }
            }
            "21337" => {
                let Ok(strict) = std::str::from_utf8(&buf) else {
                    return;
                };
                let is_versioned = strict
                    .strip_prefix("21337;")
                    .and_then(|rest| rest.split(';').next())
                    .and_then(|seg| seg.split_once('='))
                    .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("v"));
                if is_versioned {
                    if let Some(telemetry) = parse_osc_telemetry_payload(strict) {
                        telemetry_out
                            .push(PtyTelemetryUpdate::CompactTelemetry(Box::new(telemetry)));
                    }
                } else if let Some(status) = parse_osc_program_status(strict) {
                    telemetry_out.push(PtyTelemetryUpdate::ProgramStatus(status));
                }
            }
            _ => {}
        }
    }
}

/// Live POSIX PTY session owning a detached child process (`setsid`), bounded scrollback ring,
/// and zero or more attached `stream.open` `socketpair` viewers multiplexed on a shared
/// [`PtyIoPool`] shard.
pub struct LivePtySession {
    session_id: String,
    child_pid: u32,
    child: Arc<Mutex<Child>>,
    master_writer: Arc<Mutex<OwnedFd>>,
    ring: Arc<Mutex<ScrollbackRing>>,
    attached_viewers: Arc<AtomicUsize>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    size: Mutex<(u16, u16)>,
    next_viewer_id: AtomicU64,
    dropped_log_chunks: Arc<AtomicU64>,
    io_pool: Arc<PtyIoPool>,
    shard_idx: usize,
    pool_session_key: u64,
}

impl LivePtySession {
    /// Spawns a new real POSIX PTY child process in its own session (`setsid`) with
    /// `FD_CLOEXEC` + `O_NONBLOCK` master descriptors multiplexed on [`PtyIoPool::global`].
    pub fn spawn(session_id: impl Into<String>, config: &PtySpawnConfig) -> Result<Self, PtyError> {
        Self::spawn_with_log_sink(session_id, config, None)
    }

    /// Spawns a new real POSIX PTY child process inside an explicit [`PtyIoPool`].
    pub fn spawn_in_pool(
        pool: Arc<PtyIoPool>,
        session_id: impl Into<String>,
        config: &PtySpawnConfig,
    ) -> Result<Self, PtyError> {
        Self::spawn_with_sinks_and_ephemeral_env_in_pool(
            pool,
            session_id,
            config,
            &[],
            EphemeralSecretEnv::new(),
            None,
            None,
        )
    }

    /// Spawns a new real POSIX PTY child process and optionally streams rate-limited semantic
    /// session events (`kind = "event"`) to a bounded non-blocking [`SyncSender<PtyLogChunk>`].
    pub fn spawn_with_log_sink(
        session_id: impl Into<String>,
        config: &PtySpawnConfig,
        log_tx: Option<SyncSender<PtyLogChunk>>,
    ) -> Result<Self, PtyError> {
        Self::spawn_with_sinks(session_id, config, log_tx, None)
    }

    /// Spawns a new real POSIX PTY child process with optional non-blocking semantic log and
    /// explicit OSC telemetry sinks (`OSC 7501` / `OSC 7577` / `OSC 21337;v=2` + child exit).
    pub fn spawn_with_sinks(
        session_id: impl Into<String>,
        config: &PtySpawnConfig,
        log_tx: Option<SyncSender<PtyLogChunk>>,
        telemetry_tx: Option<SyncSender<PtyTelemetryEvent>>,
    ) -> Result<Self, PtyError> {
        Self::spawn_with_sinks_and_ephemeral_env(
            session_id,
            config,
            &[],
            EphemeralSecretEnv::new(),
            log_tx,
            telemetry_tx,
        )
    }

    /// Spawns a new real POSIX PTY child process, injecting transient `ephemeral_non_secret_env`
    /// and zeroizing [`EphemeralSecretEnv`] directly into `Command::env(...)` right before
    /// `spawn()` and dropping/zeroizing all secret blobs immediately after spawn without storing
    /// them in `PtySpawnConfig`.
    pub fn spawn_with_sinks_and_ephemeral_env(
        session_id: impl Into<String>,
        config: &PtySpawnConfig,
        ephemeral_non_secret_env: &[(String, String)],
        ephemeral_secrets: EphemeralSecretEnv,
        log_tx: Option<SyncSender<PtyLogChunk>>,
        telemetry_tx: Option<SyncSender<PtyTelemetryEvent>>,
    ) -> Result<Self, PtyError> {
        let pool = PtyIoPool::global()?;
        Self::spawn_with_sinks_and_ephemeral_env_in_pool(
            pool,
            session_id,
            config,
            ephemeral_non_secret_env,
            ephemeral_secrets,
            log_tx,
            telemetry_tx,
        )
    }

    /// Spawns a new real POSIX PTY child process multiplexed onto `io_pool` with transient
    /// `ephemeral_non_secret_env`, zeroizing [`EphemeralSecretEnv`], and optional sinks.
    pub fn spawn_with_sinks_and_ephemeral_env_in_pool(
        io_pool: Arc<PtyIoPool>,
        session_id: impl Into<String>,
        config: &PtySpawnConfig,
        ephemeral_non_secret_env: &[(String, String)],
        ephemeral_secrets: EphemeralSecretEnv,
        log_tx: Option<SyncSender<PtyLogChunk>>,
        telemetry_tx: Option<SyncSender<PtyTelemetryEvent>>,
    ) -> Result<Self, PtyError> {
        let session_id = session_id.into();
        if config.program.trim().is_empty() {
            return Err(PtyError::InvalidParams(
                "PTY program must not be empty".into(),
            ));
        }
        let cols = config.cols.max(1);
        let rows = config.rows.max(1);

        let (master_fd, slave_fd) = open_pty_pair(cols, rows)?;
        let master_read_fd = dup_fd_cloexec(master_fd.as_raw_fd())?;

        let mut cmd = Command::new(&config.program);
        if config.args.is_empty() && is_login_shell_program(&config.program) {
            cmd.arg("-l");
        } else {
            cmd.args(&config.args);
        }
        if let Some(ref cwd) = config.cwd {
            cmd.current_dir(cwd);
        }
        let parent_lang = std::env::var_os("LANG");
        let parent_lc_all = std::env::var_os("LC_ALL");
        let parent_owo_home = std::env::var_os("OWO_HOME");
        let parent_home = std::env::var_os("HOME");
        let parent_path = std::env::var_os("PATH");
        let current_exe = std::env::current_exe().ok();
        for (k, v) in build_default_pty_env(
            parent_lang.as_deref(),
            parent_lc_all.as_deref(),
            &config.env,
        ) {
            cmd.env(k, v);
        }
        // `Command::new` inherits parent `OWO_HOME` / `OWO_CTL_SOCK`; caller overrides apply here.
        for (k, v) in &config.env {
            cmd.env(k, v);
        }
        for (k, v) in ephemeral_non_secret_env {
            cmd.env(k, v);
        }
        for (env_name, cred_blob) in &ephemeral_secrets.entries {
            let val = cred_blob
                .as_str()
                .map_err(|_| PtyError::InvalidParams("credential payload is not valid UTF-8".into()))?;
            cmd.env(env_name, val);
        }
        // Authoritative session ID always wins over any inherited or caller-forwarded stale value.
        if !session_id.is_empty() {
            cmd.env("OWO_SESSION_ID", &session_id);
        }
        if let Some(path_val) = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: parent_owo_home.as_deref(),
                parent_home: parent_home.as_deref(),
                parent_path: parent_path.as_deref(),
                current_exe: current_exe.as_deref(),
            },
            &config.env,
        ) {
            cmd.env("PATH", path_val);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let slave_raw = slave_fd.as_raw_fd();
        // SAFETY: `pre_exec` executes only async-signal-safe POSIX/Darwin syscalls (`setpriority`,
        // `signal`, `setsid`, `ioctl`, `dup2`, `fcntl`, `close`) between `fork` and `exec`.
        unsafe {
            cmd.pre_exec(move || {
                #[cfg(target_os = "macos")]
                {
                    // Clear any inherited Darwin background throttling (`PRIO_DARWIN_BG`) on both
                    // process and thread so child shells, agents, and builds are P-core eligible.
                    let _ = libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, 0);
                    let _ = libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, 0);
                }
                // Restore default signal dispositions so children never inherit `SIGHUP = SIG_IGN`.
                let _ = libc::signal(libc::SIGHUP, libc::SIG_DFL);
                let _ = libc::signal(libc::SIGINT, libc::SIG_DFL);
                let _ = libc::signal(libc::SIGTERM, libc::SIG_DFL);
                let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);

                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(
                    slave_raw,
                    libc::TIOCSCTTY as libc::c_ulong,
                    0 as libc::c_int,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                for target_fd in 0..=2 {
                    if slave_raw == target_fd {
                        // `dup2(fd, fd)` is a no-op that preserves `O_CLOEXEC`; clear it explicitly.
                        if libc::fcntl(target_fd, libc::F_SETFD, 0) < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    } else if libc::dup2(slave_raw, target_fd) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if slave_raw > 2 {
                    let _ = libc::close(slave_raw);
                }
                Ok(())
            });
        }

        let spawn_result = cmd
            .spawn()
            .map_err(|err| PtyError::io(format!("spawn PTY '{}'", config.program), err));
        // Drop `Command` env copies and volatile-zeroize all Keychain `CredentialBlob`s immediately.
        drop(cmd);
        drop(ephemeral_secrets);
        let child = spawn_result?;
        let child_pid = child.id();

        // Close parent's copy of the slave PTY so child exit produces prompt EOF on master.
        drop(slave_fd);

        let mut ring = ScrollbackRing::new(config.max_ring_bytes, config.max_ring_lines);
        if !config.initial_scrollback.is_empty() {
            ring.push(&config.initial_scrollback);
        }

        let child_arc = Arc::new(Mutex::new(child));
        let master_writer = Arc::new(Mutex::new(master_fd));
        let ring_arc = Arc::new(Mutex::new(ring));
        let attached_viewers = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));
        let dropped_log_chunks = Arc::new(AtomicU64::new(0));

        let (shard_idx, pool_session_key) = io_pool.alloc_session_slot();
        let reader_sink = PtyLogSink {
            session_id: session_id.clone(),
            tx: log_tx,
            dropped: Arc::clone(&dropped_log_chunks),
        };
        let telemetry_sink = PtyTelemetrySink {
            session_id: session_id.clone(),
            child_pid,
            tx: telemetry_tx,
            dropped: Arc::clone(&dropped_log_chunks),
        };

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let reg_res = io_pool.shards[shard_idx]
            .send(ShardCmd::AddSession {
                session_key: pool_session_key,
                master_read_fd,
                ring: Arc::clone(&ring_arc),
                attached_viewers: Arc::clone(&attached_viewers),
                child: Arc::clone(&child_arc),
                alive: Arc::clone(&alive),
                shutdown: Arc::clone(&shutdown),
                log_sink: reader_sink,
                telemetry_sink,
                reply: reply_tx,
            })
            .and_then(|()| {
                reply_rx
                    .recv()
                    .map_err(|_| PtyError::Exited("PTY I/O shard stopped during attach".into()))?
            });
        if let Err(err) = reg_res {
            if let Ok(mut ch) = child_arc.lock() {
                if let Err(kill_err) = ch.kill() {
                    eprintln!("ptyd: cannot stop child after shard attach failure: {kill_err}");
                }
                drop(ch);
                reap_after_kill(&child_arc);
            }
            return Err(err);
        }

        Ok(Self {
            session_id,
            child_pid,
            child: child_arc,
            master_writer,
            ring: ring_arc,
            attached_viewers,
            alive,
            shutdown,
            size: Mutex::new((cols, rows)),
            next_viewer_id: AtomicU64::new(1),
            dropped_log_chunks,
            io_pool,
            shard_idx,
            pool_session_key,
        })
    }

    /// Session identifier owning this PTY.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// OS PID of the spawned child process.
    #[must_use]
    pub const fn child_pid(&self) -> u32 {
        self.child_pid
    }

    /// Returns `true` if the child process has not yet exited and reaps exited children promptly.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        if self.shutdown.load(Ordering::Acquire) {
            return false;
        }
        if let Ok(mut child) = self.child.lock() {
            if let Ok(Some(_status)) = child.try_wait() {
                self.alive.store(false, Ordering::Release);
                return false;
            }
        }
        self.alive.load(Ordering::Acquire)
    }

    /// Probes the current foreground process name on this PTY master descriptor (`tcgetpgrp`).
    #[must_use]
    pub fn foreground_process_name(&self) -> Option<String> {
        if !self.is_alive() {
            return None;
        }
        let guard = self.master_writer.lock().ok()?;
        probe_foreground_process_name(guard.as_raw_fd())
    }

    /// Probes the live working directory of the foreground process group attached to this PTY
    /// (`tcgetpgrp`), falling back to the spawned shell `child_pid`, via OS process inspection
    /// (`PROC_PIDVNODEPATHINFO` on macOS, `/proc/<pid>/cwd` on Linux).
    #[must_use]
    pub fn live_cwd(&self) -> Option<PathBuf> {
        if !self.is_alive() {
            return None;
        }
        let fg_pid = self.master_writer.lock().ok().and_then(|guard| {
            let fd = guard.as_raw_fd();
            if fd < 0 {
                return None;
            }
            // SAFETY: `tcgetpgrp` is a POSIX call on an open PTY master descriptor.
            let pgrp = unsafe { libc::tcgetpgrp(fd) };
            u32::try_from(pgrp).ok().filter(|&pid| pid > 0)
        });
        if let Some(pid) = fg_pid.filter(|&pid| pid != self.child_pid) {
            if let Some(cwd) = probe_process_cwd(pid) {
                return Some(cwd);
            }
        }
        probe_process_cwd(self.child_pid)
    }

    /// Writes raw input bytes to the non-blocking PTY master descriptor with a bounded timeout.
    pub fn write_input(&self, bytes: &[u8]) -> Result<usize, PtyError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if !self.is_alive() {
            return Err(PtyError::Exited(self.session_id.clone()));
        }
        let guard = self
            .master_writer
            .lock()
            .map_err(|_| PtyError::LockPoisoned)?;
        write_all_fd_timeout(guard.as_raw_fd(), bytes, PTY_WRITE_TIMEOUT)?;
        drop(guard);
        Ok(bytes.len())
    }

    /// Updates the PTY terminal window size via `ioctl(TIOCSWINSZ)` with zero pixel dimensions.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.resize_with_pixels(cols, rows, 0, 0)
    }

    /// Updates the PTY terminal window size and pixel dimensions via `ioctl(TIOCSWINSZ)`.
    pub fn resize_with_pixels(
        &self,
        cols: u16,
        rows: u16,
        xpixel: u16,
        ypixel: u16,
    ) -> Result<(), PtyError> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let guard = self
            .master_writer
            .lock()
            .map_err(|_| PtyError::LockPoisoned)?;
        apply_winsize(guard.as_raw_fd(), cols, rows, xpixel, ypixel)?;
        if let Ok(mut sz) = self.size.lock() {
            *sz = (cols, rows);
        }
        Ok(())
    }

    /// Returns a contiguous snapshot of the bounded scrollback ring.
    pub fn scrollback_snapshot(&self) -> Result<Vec<u8>, PtyError> {
        let guard = self.ring.lock().map_err(|_| PtyError::LockPoisoned)?;
        Ok(guard.snapshot_bytes())
    }

    /// Returns the trailing `max_lines` logical lines of scrollback.
    pub fn scrollback_tail(&self, max_lines: usize) -> Result<Vec<u8>, PtyError> {
        let guard = self.ring.lock().map_err(|_| PtyError::LockPoisoned)?;
        Ok(guard.tail_lines(max_lines))
    }

    /// Returns current PTY metrics (scrollback usage, evictions, attached viewers, liveness).
    pub fn metrics(&self) -> Result<PtyMetrics, PtyError> {
        let (cols, rows) = self.size.lock().map_or((80, 24), |g| *g);
        let alive = self.is_alive();
        let ring = self.ring.lock().map_err(|_| PtyError::LockPoisoned)?;
        Ok(PtyMetrics {
            child_pid: self.child_pid,
            alive,
            cols,
            rows,
            ring_bytes: ring.len_bytes(),
            ring_lines: ring.len_lines(),
            evicted_bytes: ring.evicted_bytes(),
            evicted_lines: ring.evicted_lines(),
            attached_viewers: self.attached_viewers.load(Ordering::Acquire),
            dropped_log_chunks: self.dropped_log_chunks.load(Ordering::Acquire),
        })
    }

    /// Attaches a `stream.open` `socketpair` FD directly to this live PTY for bidirectional
    /// raw VT100 I/O, optionally replaying the retained scrollback ring first.
    ///
    /// Disconnecting the viewer closes only this `socketpair` and leaves the PTY + scrollback
    /// ring completely intact.
    pub fn attach_stream(
        &self,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
    ) -> Result<u64, PtyError> {
        self.attach_stream_with_close(stream_fd, replay_scrollback, None)
    }

    /// Attaches a `stream.open` `socketpair` FD and invokes `close_notify` (`stream_id` over
    /// `tx`) once the viewer detaches so `owo-ptyd` can emit `stream.close` to `owod`
    /// and release its per-peer stream quota slot (`A2.2`).
    pub fn attach_stream_with_close(
        &self,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
        close_notify: Option<(u32, Sender<u32>)>,
    ) -> Result<u64, PtyError> {
        self.attach_stream_with_options(
            stream_fd,
            replay_scrollback,
            ReplayFraming::Raw,
            close_notify,
        )
    }

    /// Attaches a `stream.open` `socketpair` FD with explicit [`ReplayFraming`].
    pub(crate) fn attach_stream_with_options(
        &self,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
        framing: ReplayFraming,
        close_notify: Option<(u32, Sender<u32>)>,
    ) -> Result<u64, PtyError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(PtyError::Exited(self.session_id.clone()));
        }
        set_fd_cloexec(stream_fd.as_raw_fd())
            .map_err(|err| PtyError::InvalidParams(format!("set FD_CLOEXEC on stream: {err}")))?;
        let _ = set_nosigpipe(stream_fd.as_raw_fd());
        set_fd_nonblocking(stream_fd.as_raw_fd())?;

        let viewer_id = self.next_viewer_id.fetch_add(1, Ordering::AcqRel);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.io_pool.shards[self.shard_idx].send(ShardCmd::AttachViewer {
            session_key: self.pool_session_key,
            viewer_id,
            stream_fd,
            replay_scrollback,
            framing,
            close_notify,
            reply: reply_tx,
        })?;
        reply_rx
            .recv()
            .map_err(|_| PtyError::Exited("PTY I/O shard stopped during viewer attach".into()))??;
        Ok(viewer_id)
    }

    /// Cleanly detaches from the [`PtyIoPool`] shard and terminates/reaps the PTY process group.
    pub fn terminate(&mut self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        self.alive.store(false, Ordering::Release);

        // Detach master FD and abort all attached viewers on the shard thread first so
        // no shard references to the child or viewer sockets outlive termination.
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self.io_pool.shards[self.shard_idx]
            .send(ShardCmd::RemoveSession {
                session_key: self.pool_session_key,
                reply: reply_tx,
            })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }

        let mut escalated = false;
        if let Ok(mut child) = self.child.lock() {
            if matches!(child.try_wait(), Ok(None)) {
                let pgrp = i32::try_from(child.id()).ok().filter(|&pid| pid > 1);
                if let Some(pid_i32) = pgrp {
                    // SAFETY: `pid_i32 > 1` is our detached child process group leader (`setsid`).
                    // Interactive POSIX shells ignore `SIGTERM`; send `SIGHUP` (terminal hangup)
                    // alongside `SIGTERM` so shells exit promptly without waiting for `SIGKILL`.
                    unsafe {
                        let _ = libc::kill(-pid_i32, libc::SIGHUP);
                        let _ = libc::kill(-pid_i32, libc::SIGTERM);
                    }
                }
                let grace_deadline = Instant::now() + Duration::from_millis(100);
                while Instant::now() < grace_deadline {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                if matches!(child.try_wait(), Ok(None)) {
                    if let Some(pid_i32) = pgrp {
                        // SAFETY: `pid_i32 > 1` is our detached child process group leader.
                        unsafe {
                            let _ = libc::kill(-pid_i32, libc::SIGKILL);
                        }
                    }
                    if let Err(err) = child.kill() {
                        eprintln!("ptyd: cannot stop child {}: {err}", self.child_pid);
                    }
                    escalated = true;
                }
            }
        }

        if escalated {
            reap_after_kill(&self.child);
        }
    }
}

impl Drop for LivePtySession {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn percent_decode_osc7_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' {
            let hi = char::from(*bytes.get(i + 1)?).to_digit(16)? as u8;
            let lo = char::from(*bytes.get(i + 2)?).to_digit(16)? as u8;
            i += 3;
            (hi << 4) | lo
        } else {
            let b = bytes[i];
            i += 1;
            b
        };
        if decoded < 0x20 || decoded == 0x7f {
            return None;
        }
        out.push(decoded);
    }
    String::from_utf8(out).ok()
}

/// Parses an OSC 7 `file://host/path` URI (or bare absolute path) into `(decoded_path, host)`.
fn parse_osc7_cwd(raw: &str) -> Option<(String, String)> {
    if raw.is_empty() || raw.len() > MAX_OSC_BUF_BYTES {
        return None;
    }
    let (path, host) = if raw
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        let after_scheme = raw.get(7..)?;
        let slash_idx = after_scheme.find('/')?;
        let host = after_scheme.get(..slash_idx)?;
        if host.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return None;
        }
        let path = percent_decode_osc7_path(after_scheme.get(slash_idx..)?)?;
        (path, host.to_owned())
    } else if raw.starts_with('/') && !raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        (raw.to_owned(), String::new())
    } else {
        return None;
    };
    if Path::new(&path)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    Some((path, host))
}

/// Queries a local process's live current working directory via OS process inspection
/// (`PROC_PIDVNODEPATHINFO` on macOS, `/proc/<pid>/cwd` on Linux).
#[cfg(target_os = "macos")]
#[must_use]
fn probe_process_cwd(pid: u32) -> Option<PathBuf> {
    let pid_i32 = libc::c_int::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    // SAFETY: `libc::proc_vnodepathinfo` is a C POD struct; zero-initialization is valid.
    let mut vnode_info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let vnode_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: `vnode_info` points to `vnode_size` writable bytes for `PROC_PIDVNODEPATHINFO`.
    let vnode_ret = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut vnode_info as *mut libc::proc_vnodepathinfo).cast::<libc::c_void>(),
            vnode_size,
        )
    };
    if vnode_ret != vnode_size {
        return None;
    }
    let bytes: Vec<u8> = vnode_info
        .pvi_cdir
        .vip_path
        .iter()
        .flatten()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    if bytes.is_empty() {
        return None;
    }
    String::from_utf8(bytes)
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[cfg(target_os = "linux")]
#[must_use]
fn probe_process_cwd(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .filter(|p| p.is_absolute())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[must_use]
fn probe_process_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

fn shutdown_fd_both(fd: RawFd) {
    // SAFETY: `shutdown(fd, SHUT_RDWR)` on an open Unix domain socket is safe and avoids `std::net`.
    unsafe {
        let _ = libc::shutdown(fd, libc::SHUT_RDWR);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenOwner {
    Master { session_key: u64 },
    Viewer { session_key: u64, viewer_id: u64 },
    IdleTimer { session_key: u64 },
    ReapTimer { session_key: u64 },
    StallTimer { session_key: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushOutcome {
    Emptied,
    WouldBlock,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MasterInputOutcome {
    Accepted,
    Paused,
    MasterClosed,
}

struct ShardViewer {
    viewer_id: u64,
    token: usize,
    fd: OwnedFd,
    out_buf: VecDeque<u8>,
    replay_remaining: usize,
    read_armed: bool,
    write_armed: bool,
    close_after_flush: bool,
    write_stalled_since: Option<Instant>,
    _close_guard: Option<StreamCloseGuard>,
}

struct ShardSession {
    master_fd: Option<OwnedFd>,
    master_token: usize,
    master_write_armed: bool,
    master_in_buf: VecDeque<u8>,
    master_eof: bool,
    viewer_reads_paused: bool,
    ring: Arc<Mutex<ScrollbackRing>>,
    attached_viewers: Arc<AtomicUsize>,
    child: Arc<Mutex<Child>>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    log_sink: PtyLogSink,
    telemetry_sink: PtyTelemetrySink,
    extractor: SemanticEventExtractor,
    idle_timer_token: usize,
    idle_timer_armed: bool,
    reap_timer_token: usize,
    reap_retries_left: u8,
    reap_emitted: bool,
    stall_timer_token: usize,
    stall_timer_armed: bool,
    viewers: HashMap<u64, ShardViewer>,
}

struct ShardState {
    poller: FdPoller,
    next_token: usize,
    token_map: HashMap<usize, TokenOwner>,
    sessions: HashMap<u64, ShardSession>,
    read_buf: [u8; PTY_READ_BUF_BYTES],
    semantic_events: Vec<SemanticEvent>,
    telemetry_updates: Vec<PtyTelemetryUpdate>,
}

impl ShardState {
    fn new(poller: FdPoller) -> Self {
        Self {
            poller,
            next_token: 1,
            token_map: HashMap::new(),
            sessions: HashMap::new(),
            read_buf: [0u8; PTY_READ_BUF_BYTES],
            semantic_events: Vec::new(),
            telemetry_updates: Vec::new(),
        }
    }

    fn alloc_token(&mut self) -> usize {
        loop {
            let tok = self.next_token;
            self.next_token = self.next_token.wrapping_add(1).max(1);
            if tok != 0 && !self.token_map.contains_key(&tok) {
                return tok;
            }
        }
    }

    fn drain_commands(&mut self, cmd_rx: &Receiver<ShardCmd>) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ShardCmd::AddSession {
                    session_key,
                    master_read_fd,
                    ring,
                    attached_viewers,
                    child,
                    alive,
                    shutdown,
                    log_sink,
                    telemetry_sink,
                    reply,
                } => {
                    let master_token = self.alloc_token();
                    let idle_timer_token = self.alloc_token();
                    let reap_timer_token = self.alloc_token();
                    let stall_timer_token = self.alloc_token();
                    let reg = self.poller.register(
                        master_read_fd.as_raw_fd(),
                        master_token,
                        PollInterest::Readable,
                    );
                    match reg {
                        Ok(()) => {
                            self.token_map
                                .insert(master_token, TokenOwner::Master { session_key });
                            self.token_map
                                .insert(idle_timer_token, TokenOwner::IdleTimer { session_key });
                            self.token_map
                                .insert(reap_timer_token, TokenOwner::ReapTimer { session_key });
                            self.token_map
                                .insert(stall_timer_token, TokenOwner::StallTimer { session_key });
                            self.sessions.insert(
                                session_key,
                                ShardSession {
                                    master_fd: Some(master_read_fd),
                                    master_token,
                                    master_write_armed: false,
                                    master_in_buf: VecDeque::new(),
                                    master_eof: false,
                                    viewer_reads_paused: false,
                                    ring,
                                    attached_viewers,
                                    child,
                                    alive,
                                    shutdown,
                                    log_sink,
                                    telemetry_sink,
                                    extractor: SemanticEventExtractor::new(),
                                    idle_timer_token,
                                    idle_timer_armed: false,
                                    reap_timer_token,
                                    reap_retries_left: 0,
                                    reap_emitted: false,
                                    stall_timer_token,
                                    stall_timer_armed: false,
                                    viewers: HashMap::new(),
                                },
                            );
                            let _ = reply.send(Ok(()));
                        }
                        Err(err) => {
                            let _ = reply.send(Err(PtyError::io(
                                "register PTY master fd",
                                io::Error::other(err.to_string()),
                            )));
                        }
                    }
                }
                ShardCmd::AttachViewer {
                    session_key,
                    viewer_id,
                    stream_fd,
                    replay_scrollback,
                    framing,
                    close_notify,
                    reply,
                } => {
                    let res = self.attach_viewer(
                        session_key,
                        viewer_id,
                        stream_fd,
                        replay_scrollback,
                        framing,
                        close_notify,
                    );
                    let _ = reply.send(res);
                }
                ShardCmd::RemoveSession { session_key, reply } => {
                    self.remove_session(session_key);
                    let _ = reply.send(());
                }
            }
        }
    }

    fn attach_viewer(
        &mut self,
        session_key: u64,
        viewer_id: u64,
        stream_fd: OwnedFd,
        replay_scrollback: bool,
        framing: ReplayFraming,
        close_notify: Option<(u32, Sender<u32>)>,
    ) -> Result<(), PtyError> {
        let (initial_snapshot, close_after_flush, reads_paused) = {
            let Some(session) = self.sessions.get(&session_key) else {
                return Err(PtyError::Exited("PTY session closed".into()));
            };
            let snap = if replay_scrollback {
                let guard = session.ring.lock().map_err(|_| PtyError::LockPoisoned)?;
                guard.snapshot_bytes()
            } else {
                Vec::new()
            };
            (snap, session.master_eof, session.viewer_reads_paused)
        };

        let mut out_buf = VecDeque::new();
        if framing == ReplayFraming::Framed {
            let hdr = encode_replay_header(initial_snapshot.len() as u64);
            out_buf.extend(hdr);
        }
        out_buf.extend(&initial_snapshot);
        let replay_remaining = out_buf.len();

        let token = self.alloc_token();
        let mut viewer = ShardViewer {
            viewer_id,
            token,
            fd: stream_fd,
            out_buf,
            replay_remaining,
            read_armed: false,
            write_armed: false,
            close_after_flush,
            write_stalled_since: None,
            _close_guard: None,
        };

        if !viewer.out_buf.is_empty() {
            match flush_viewer_out(&mut viewer).0 {
                FlushOutcome::Emptied | FlushOutcome::WouldBlock => {}
                FlushOutcome::Closed => {
                    shutdown_fd_both(viewer.fd.as_raw_fd());
                    // Returning Ok(()) commits ownership: emit close notification once on drop.
                    viewer._close_guard = close_notify
                        .map(|(stream_id, tx)| StreamCloseGuard { stream_id, tx });
                    return Ok(());
                }
            }
        }

        if viewer.close_after_flush && viewer.out_buf.is_empty() {
            viewer._close_guard =
                close_notify.map(|(stream_id, tx)| StreamCloseGuard { stream_id, tx });
            return Ok(());
        }

        let want_read = !viewer.close_after_flush && !reads_paused;
        let want_write = !viewer.out_buf.is_empty();
        sync_viewer_interest(&mut self.poller, &mut viewer, want_read, want_write)
            .map_err(|err| PtyError::io("register viewer fd", io::Error::other(err.to_string())))?;

        // Registration committed: attach the close guard only after all fallible steps succeed.
        viewer._close_guard =
            close_notify.map(|(stream_id, tx)| StreamCloseGuard { stream_id, tx });

        let need_stall_timer = if want_write {
            viewer.write_stalled_since = Some(Instant::now());
            true
        } else {
            false
        };

        self.token_map.insert(
            token,
            TokenOwner::Viewer {
                session_key,
                viewer_id,
            },
        );
        if let Some(session) = self.sessions.get_mut(&session_key) {
            session.viewers.insert(viewer_id, viewer);
            session
                .attached_viewers
                .store(session.viewers.len(), Ordering::Release);
            if need_stall_timer {
                arm_stall_timer(&mut self.poller, session);
            }
        }
        Ok(())
    }

    fn remove_session(&mut self, session_key: u64) {
        let Some(mut session) = self.sessions.remove(&session_key) else {
            return;
        };
        if let Some(master_fd) = session.master_fd.take() {
            let _ = self.poller.deregister(master_fd.as_raw_fd());
            drop(master_fd);
        }
        if session.idle_timer_armed {
            let _ = self.poller.disarm_timer(session.idle_timer_token);
        }
        if session.reap_retries_left > 0 {
            let _ = self.poller.disarm_timer(session.reap_timer_token);
        }
        if session.stall_timer_armed {
            let _ = self.poller.disarm_timer(session.stall_timer_token);
        }
        self.token_map.remove(&session.master_token);
        self.token_map.remove(&session.idle_timer_token);
        self.token_map.remove(&session.reap_timer_token);
        self.token_map.remove(&session.stall_timer_token);

        for (_, viewer) in session.viewers.drain() {
            let _ = self.poller.deregister(viewer.fd.as_raw_fd());
            self.token_map.remove(&viewer.token);
            shutdown_fd_both(viewer.fd.as_raw_fd());
            drop(viewer);
        }
        session.attached_viewers.store(0, Ordering::Release);
    }

    fn cleanup_all(&mut self) {
        let keys: Vec<u64> = self.sessions.keys().copied().collect();
        for key in keys {
            self.remove_session(key);
        }
    }

    fn handle_event(&mut self, ev: PollEvent) {
        let Some(&owner) = self.token_map.get(&ev.token) else {
            return;
        };
        match owner {
            TokenOwner::Master { session_key } => {
                // Drain master reads before writes so final child output is never lost on exit.
                if ev.readable || ev.hangup {
                    self.handle_master_read(session_key);
                }
                if ev.writable {
                    self.handle_master_write(session_key);
                }
            }
            TokenOwner::Viewer {
                session_key,
                viewer_id,
            } => {
                if ev.writable {
                    self.handle_viewer_write(session_key, viewer_id);
                }
                if ev.readable || ev.hangup {
                    self.handle_viewer_read(session_key, viewer_id);
                }
            }
            TokenOwner::IdleTimer { session_key } => {
                self.handle_idle_timer(session_key);
            }
            TokenOwner::ReapTimer { session_key } => {
                self.poll_natural_reap(session_key);
            }
            TokenOwner::StallTimer { session_key } => {
                self.handle_stall_timer(session_key);
            }
        }
    }

    fn handle_master_read(&mut self, session_key: u64) {
        let Some(raw_fd) = self
            .sessions
            .get(&session_key)
            .and_then(|s| s.master_fd.as_ref().map(AsRawFd::as_raw_fd))
        else {
            return;
        };

        let mut hit_eof = false;
        let mut dead_viewers: Vec<u64> = Vec::new();
        for _ in 0..MAX_MASTER_READS_PER_EVENT {
            // SAFETY: `raw_fd` is owned by the session's `master_fd` and `read_buf` is writable.
            let n = unsafe {
                libc::read(
                    raw_fd,
                    self.read_buf.as_mut_ptr().cast::<libc::c_void>(),
                    self.read_buf.len(),
                )
            };
            if n > 0 {
                let chunk = &self.read_buf[..(n as usize)];
                let now = Instant::now();
                dead_viewers.clear();
                self.semantic_events.clear();
                self.telemetry_updates.clear();

                if let Some(session) = self.sessions.get_mut(&session_key) {
                    if let Ok(mut ring) = session.ring.lock() {
                        ring.push(chunk);
                    }
                    let mut arm_stall = false;
                    for viewer in session.viewers.values_mut() {
                        match push_chunk_to_viewer(viewer, chunk, now) {
                            PushViewerOutcome::Ok { need_write_arm } => {
                                if need_write_arm {
                                    arm_stall = true;
                                }
                                if need_write_arm != viewer.write_armed {
                                    let _ = sync_viewer_interest(
                                        &mut self.poller,
                                        viewer,
                                        viewer.read_armed,
                                        need_write_arm,
                                    );
                                }
                            }
                            PushViewerOutcome::Evict => {
                                dead_viewers.push(viewer.viewer_id);
                            }
                        }
                    }
                    if arm_stall {
                        arm_stall_timer(&mut self.poller, session);
                    }
                    session.extractor.feed_chunk(
                        chunk,
                        now,
                        &mut self.semantic_events,
                        &mut self.telemetry_updates,
                    );
                    for ev in self.semantic_events.drain(..) {
                        session.log_sink.emit_event(ev.name, ev.payload);
                    }
                    for upd in self.telemetry_updates.drain(..) {
                        session.telemetry_sink.emit(upd);
                    }
                }

                for vid in dead_viewers.drain(..) {
                    self.evict_viewer(session_key, vid, true);
                }
            } else if n == 0 {
                hit_eof = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                // Darwin & Linux return `EIO` when the slave side of a PTY closes.
                hit_eof = true;
                break;
            }
        }

        if hit_eof {
            self.on_master_eof(session_key);
        } else if let Some(session) = self.sessions.get_mut(&session_key) {
            if session.extractor.is_busy() {
                if !session.idle_timer_armed
                    && self
                        .poller
                        .arm_timer(session.idle_timer_token, IDLE_QUIESCENCE)
                        .is_ok()
                {
                    session.idle_timer_armed = true;
                }
            } else if session.idle_timer_armed {
                let _ = self.poller.disarm_timer(session.idle_timer_token);
                session.idle_timer_armed = false;
            }
        }
    }

    fn on_master_eof(&mut self, session_key: u64) {
        let Some(session) = self.sessions.get_mut(&session_key) else {
            return;
        };
        if session.master_eof {
            return;
        }
        session.master_eof = true;
        session.alive.store(false, Ordering::Release);
        session.master_in_buf.clear();
        session.master_write_armed = false;
        session.viewer_reads_paused = false;
        if let Some(master_fd) = session.master_fd.take() {
            let _ = self.poller.deregister(master_fd.as_raw_fd());
            drop(master_fd);
        }
        if session.idle_timer_armed {
            let _ = self.poller.disarm_timer(session.idle_timer_token);
            session.idle_timer_armed = false;
        }

        let now = Instant::now();
        let mut ready_to_close = Vec::new();
        let mut arm_stall = false;
        for viewer in session.viewers.values_mut() {
            viewer.close_after_flush = true;
            if viewer.out_buf.is_empty() {
                ready_to_close.push(viewer.viewer_id);
            } else {
                viewer.write_stalled_since.get_or_insert(now);
                arm_stall = true;
                // Stop reading viewer input so automatic terminal replies or SHUT_WR never
                // truncate remaining buffered output before EOF.
                if sync_viewer_interest(&mut self.poller, viewer, false, true).is_err() {
                    ready_to_close.push(viewer.viewer_id);
                }
            }
        }
        if arm_stall {
            arm_stall_timer(&mut self.poller, session);
        }
        session.reap_retries_left = NATURAL_REAP_MAX_RETRIES + 1;
        for vid in ready_to_close {
            self.evict_viewer(session_key, vid, false);
        }

        self.poll_natural_reap(session_key);
    }

    fn poll_natural_reap(&mut self, session_key: u64) {
        let Some(session) = self.sessions.get_mut(&session_key) else {
            return;
        };
        if session.reap_emitted || session.shutdown.load(Ordering::Acquire) {
            session.reap_retries_left = 0;
            return;
        }
        let mut exit_code = None;
        let mut done = false;
        if let Ok(mut ch) = session.child.lock() {
            match ch.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code();
                    done = true;
                }
                Ok(None) => {}
                Err(_) => done = true,
            }
        } else {
            done = true;
        }
        if done || session.reap_retries_left <= 1 {
            session.reap_retries_left = 0;
            session.reap_emitted = true;
            emit_natural_exit(session, exit_code);
        } else {
            session.reap_retries_left -= 1;
            if self
                .poller
                .arm_timer(session.reap_timer_token, NATURAL_REAP_RETRY_INTERVAL)
                .is_err()
            {
                session.reap_retries_left = 0;
                session.reap_emitted = true;
                emit_natural_exit(session, None);
            }
        }
    }

    fn handle_idle_timer(&mut self, session_key: u64) {
        let Some(session) = self.sessions.get_mut(&session_key) else {
            return;
        };
        session.idle_timer_armed = false;
        let now = Instant::now();
        self.semantic_events.clear();
        session.extractor.on_tick(now, &mut self.semantic_events);
        for ev in self.semantic_events.drain(..) {
            session.log_sink.emit_event(ev.name, ev.payload);
        }
        if let Some(remaining) = session.extractor.idle_remaining(now) {
            let delay = remaining.max(Duration::from_millis(10));
            if self.poller.arm_timer(session.idle_timer_token, delay).is_ok() {
                session.idle_timer_armed = true;
            }
        }
    }

    fn handle_stall_timer(&mut self, session_key: u64) {
        let now = Instant::now();
        let mut timed_out = Vec::new();
        let mut next_delay: Option<Duration> = None;
        if let Some(session) = self.sessions.get_mut(&session_key) {
            session.stall_timer_armed = false;
            for viewer in session.viewers.values() {
                let Some(since) = viewer.write_stalled_since else {
                    continue;
                };
                let elapsed = now.saturating_duration_since(since);
                if elapsed >= PTY_WRITE_TIMEOUT {
                    timed_out.push(viewer.viewer_id);
                } else {
                    let rem = PTY_WRITE_TIMEOUT.saturating_sub(elapsed);
                    next_delay = Some(match next_delay {
                        Some(cur) => cur.min(rem),
                        None => rem,
                    });
                }
            }
        }
        for vid in timed_out {
            self.evict_viewer(session_key, vid, true);
        }
        if let (Some(delay), Some(session)) = (next_delay, self.sessions.get_mut(&session_key)) {
            if !session.stall_timer_armed
                && self
                    .poller
                    .arm_timer(session.stall_timer_token, delay.max(Duration::from_millis(20)))
                    .is_ok()
            {
                session.stall_timer_armed = true;
            }
        }
    }

    fn set_session_viewer_reads_paused(&mut self, session_key: u64, paused: bool) {
        let Some(session) = self.sessions.get_mut(&session_key) else {
            return;
        };
        if session.viewer_reads_paused == paused {
            return;
        }
        session.viewer_reads_paused = paused;
        let want_read = !paused;
        for viewer in session.viewers.values_mut() {
            if viewer.close_after_flush {
                continue;
            }
            let _ = sync_viewer_interest(&mut self.poller, viewer, want_read, viewer.write_armed);
        }
    }

    fn handle_master_write(&mut self, session_key: u64) {
        enum MasterWriteNext {
            None,
            ResumeViewerReads,
            DrainMasterReads,
        }
        let next = {
            let Some(session) = self.sessions.get_mut(&session_key) else {
                return;
            };
            let Some(master_fd) = session.master_fd.as_ref().map(AsRawFd::as_raw_fd) else {
                return;
            };
            match flush_deque_to_fd(master_fd, &mut session.master_in_buf) {
                FlushOutcome::Emptied => {
                    if session.master_write_armed
                        && self
                            .poller
                            .modify(master_fd, session.master_token, PollInterest::Readable)
                            .is_ok()
                    {
                        session.master_write_armed = false;
                    }
                    if session.viewer_reads_paused {
                        MasterWriteNext::ResumeViewerReads
                    } else {
                        MasterWriteNext::None
                    }
                }
                FlushOutcome::WouldBlock => {
                    if session.viewer_reads_paused
                        && session.master_in_buf.len() <= MASTER_IN_QUEUE_LOW_WATER
                    {
                        MasterWriteNext::ResumeViewerReads
                    } else {
                        MasterWriteNext::None
                    }
                }
                FlushOutcome::Closed => {
                    session.master_in_buf.clear();
                    if session.master_write_armed
                        && self
                            .poller
                            .modify(master_fd, session.master_token, PollInterest::Readable)
                            .is_ok()
                    {
                        session.master_write_armed = false;
                    }
                    MasterWriteNext::DrainMasterReads
                }
            }
        };
        match next {
            MasterWriteNext::None => {}
            MasterWriteNext::ResumeViewerReads => {
                self.set_session_viewer_reads_paused(session_key, false);
            }
            MasterWriteNext::DrainMasterReads => {
                self.handle_master_read(session_key);
            }
        }
    }

    fn handle_viewer_write(&mut self, session_key: u64, viewer_id: u64) {
        let mut close: Option<bool> = None;
        if let Some(session) = self.sessions.get_mut(&session_key) {
            if let Some(viewer) = session.viewers.get_mut(&viewer_id) {
                let (outcome, written) = flush_viewer_out(viewer);
                match outcome {
                    FlushOutcome::Emptied => {
                        viewer.write_stalled_since = None;
                        if viewer.close_after_flush {
                            close = Some(false);
                        } else if viewer.write_armed {
                            let _ = sync_viewer_interest(
                                &mut self.poller,
                                viewer,
                                viewer.read_armed,
                                false,
                            );
                        }
                    }
                    FlushOutcome::WouldBlock => {
                        if written > 0 {
                            viewer.write_stalled_since = Some(Instant::now());
                        }
                    }
                    FlushOutcome::Closed => {
                        close = Some(true);
                    }
                }
            }
        }
        if let Some(shutdown_sock) = close {
            self.evict_viewer(session_key, viewer_id, shutdown_sock);
        }
    }

    fn handle_viewer_read(&mut self, session_key: u64, viewer_id: u64) {
        let Some(viewer_fd) = self
            .sessions
            .get(&session_key)
            .and_then(|s| s.viewers.get(&viewer_id))
            .map(|v| v.fd.as_raw_fd())
        else {
            return;
        };

        let mut buf = [0u8; 4096];
        let mut peer_eof = false;
        let mut peer_err = false;
        for _ in 0..MAX_VIEWER_READS_PER_EVENT {
            if self
                .sessions
                .get(&session_key)
                .is_none_or(|s| s.viewer_reads_paused)
            {
                break;
            }
            // SAFETY: `viewer_fd` is owned by the active viewer and `buf` is writable.
            let n = unsafe {
                libc::read(
                    viewer_fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n > 0 {
                let bytes = &buf[..(n as usize)];
                match self.enqueue_master_input(session_key, bytes) {
                    MasterInputOutcome::Accepted => {}
                    MasterInputOutcome::Paused => {
                        self.set_session_viewer_reads_paused(session_key, true);
                        break;
                    }
                    MasterInputOutcome::MasterClosed => {
                        self.handle_master_read(session_key);
                        return;
                    }
                }
            } else if n == 0 {
                peer_eof = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                peer_err = true;
                break;
            }
        }
        if peer_err {
            self.evict_viewer(session_key, viewer_id, false);
        } else if peer_eof {
            // If buffered replay/output remains (e.g. peer called SHUT_WR), finish flushing
            // on EVFILT_WRITE instead of truncating `out_buf`; a fully closed peer fails with EPIPE.
            let mut evict_now = true;
            if let Some(session) = self.sessions.get_mut(&session_key) {
                if let Some(viewer) = session.viewers.get_mut(&viewer_id) {
                    if !viewer.out_buf.is_empty()
                        && sync_viewer_interest(&mut self.poller, viewer, false, true).is_ok()
                    {
                        viewer.close_after_flush = true;
                        viewer.write_stalled_since.get_or_insert_with(Instant::now);
                        arm_stall_timer(&mut self.poller, session);
                        evict_now = false;
                    }
                }
            }
            if evict_now {
                self.evict_viewer(session_key, viewer_id, false);
            }
        }
    }

    fn enqueue_master_input(&mut self, session_key: u64, bytes: &[u8]) -> MasterInputOutcome {
        let Some(session) = self.sessions.get_mut(&session_key) else {
            return MasterInputOutcome::MasterClosed;
        };
        if session.master_eof || session.shutdown.load(Ordering::Acquire) {
            return MasterInputOutcome::MasterClosed;
        }
        let Some(master_fd) = session.master_fd.as_ref().map(AsRawFd::as_raw_fd) else {
            return MasterInputOutcome::MasterClosed;
        };

        if !session.master_in_buf.is_empty() {
            match flush_deque_to_fd(master_fd, &mut session.master_in_buf) {
                FlushOutcome::Closed => {
                    session.master_in_buf.clear();
                    if session.master_write_armed
                        && self
                            .poller
                            .modify(master_fd, session.master_token, PollInterest::Readable)
                            .is_ok()
                    {
                        session.master_write_armed = false;
                    }
                    return MasterInputOutcome::MasterClosed;
                }
                FlushOutcome::Emptied | FlushOutcome::WouldBlock => {}
            }
        }

        if session.master_in_buf.is_empty() {
            let Some(written) = write_nonblocking_slice(master_fd, bytes) else {
                return MasterInputOutcome::MasterClosed;
            };
            if written == bytes.len() {
                if session.master_write_armed
                    && self
                        .poller
                        .modify(master_fd, session.master_token, PollInterest::Readable)
                        .is_ok()
                {
                    session.master_write_armed = false;
                }
                return MasterInputOutcome::Accepted;
            }
            session.master_in_buf.extend(&bytes[written..]);
        } else {
            session.master_in_buf.extend(bytes);
        }

        if !session.master_write_armed
            && self
                .poller
                .modify(master_fd, session.master_token, PollInterest::ReadWrite)
                .is_ok()
        {
            session.master_write_armed = true;
        }

        if session.master_in_buf.len() >= MASTER_IN_QUEUE_MAX_BYTES {
            MasterInputOutcome::Paused
        } else {
            MasterInputOutcome::Accepted
        }
    }

    fn evict_viewer(&mut self, session_key: u64, viewer_id: u64, shutdown_sock: bool) {
        let Some(session) = self.sessions.get_mut(&session_key) else {
            return;
        };
        let Some(viewer) = session.viewers.remove(&viewer_id) else {
            return;
        };
        let raw_fd = viewer.fd.as_raw_fd();
        let _ = self.poller.deregister(raw_fd);
        self.token_map.remove(&viewer.token);
        if shutdown_sock {
            shutdown_fd_both(raw_fd);
        }
        session
            .attached_viewers
            .store(session.viewers.len(), Ordering::Release);
        drop(viewer);
    }
}

fn arm_stall_timer(poller: &mut FdPoller, session: &mut ShardSession) {
    if !session.stall_timer_armed
        && poller
            .arm_timer(session.stall_timer_token, PTY_WRITE_TIMEOUT)
            .is_ok()
    {
        session.stall_timer_armed = true;
    }
}

fn sync_viewer_interest(
    poller: &mut FdPoller,
    viewer: &mut ShardViewer,
    want_read: bool,
    want_write: bool,
) -> Result<(), owo_ctl::CtlError> {
    let fd = viewer.fd.as_raw_fd();
    match (want_read, want_write) {
        (true, true) => poller.modify(fd, viewer.token, PollInterest::ReadWrite)?,
        (true, false) => poller.modify(fd, viewer.token, PollInterest::Readable)?,
        (false, true) => poller.modify(fd, viewer.token, PollInterest::Writable)?,
        (false, false) => poller.deregister(fd)?,
    }
    viewer.read_armed = want_read;
    viewer.write_armed = want_write;
    Ok(())
}

fn emit_natural_exit(session: &ShardSession, exit_code: Option<i32>) {
    let payload = match exit_code {
        Some(code) => json!({ "event": "session_exited", "exit_code": code }),
        None => json!({ "event": "session_exited" }),
    };
    session.log_sink.emit_event("session_exited", payload);
    session.telemetry_sink.emit(PtyTelemetryUpdate::ChildExited);
}

/// Attempts a non-blocking write of `bytes` to `fd`. Returns `Some(written)` on complete or
/// partial write (including `0` on immediate `WouldBlock`), or `None` on closed/fatal error.
fn write_nonblocking_slice(fd: RawFd, bytes: &[u8]) -> Option<usize> {
    let mut offset = 0;
    while offset < bytes.len() {
        // SAFETY: `fd` is an open non-blocking descriptor and `&bytes[offset..]` is readable.
        let n = unsafe {
            libc::write(
                fd,
                bytes[offset..].as_ptr().cast::<libc::c_void>(),
                bytes.len() - offset,
            )
        };
        if n > 0 {
            offset += n as usize;
        } else if n == 0 {
            return None;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                break;
            }
            return None;
        }
    }
    Some(offset)
}

enum PushViewerOutcome {
    Ok { need_write_arm: bool },
    Evict,
}

fn push_chunk_to_viewer(viewer: &mut ShardViewer, chunk: &[u8], now: Instant) -> PushViewerOutcome {
    if chunk.is_empty() {
        return PushViewerOutcome::Ok {
            need_write_arm: !viewer.out_buf.is_empty(),
        };
    }

    if !viewer.out_buf.is_empty() {
        let (outcome, written) = flush_viewer_out(viewer);
        match outcome {
            FlushOutcome::Closed => return PushViewerOutcome::Evict,
            FlushOutcome::Emptied => viewer.write_stalled_since = None,
            FlushOutcome::WouldBlock => {
                if written > 0 {
                    viewer.write_stalled_since = Some(now);
                }
            }
        }
    }

    if viewer.out_buf.is_empty() {
        let Some(written) = write_nonblocking_slice(viewer.fd.as_raw_fd(), chunk) else {
            return PushViewerOutcome::Evict;
        };
        if written == chunk.len() {
            viewer.write_stalled_since = None;
            return PushViewerOutcome::Ok {
                need_write_arm: false,
            };
        }
        viewer.out_buf.extend(&chunk[written..]);
        viewer.write_stalled_since = Some(now);
        return PushViewerOutcome::Ok {
            need_write_arm: true,
        };
    }

    let live_queued = viewer.out_buf.len().saturating_sub(viewer.replay_remaining);
    if live_queued > 0 && live_queued.saturating_add(chunk.len()) > VIEWER_QUEUE_MAX_BYTES {
        return PushViewerOutcome::Evict;
    }
    viewer.out_buf.extend(chunk);
    viewer.write_stalled_since.get_or_insert(now);
    PushViewerOutcome::Ok {
        need_write_arm: true,
    }
}

fn flush_viewer_out(viewer: &mut ShardViewer) -> (FlushOutcome, usize) {
    let before = viewer.out_buf.len();
    let outcome = flush_deque_to_fd(viewer.fd.as_raw_fd(), &mut viewer.out_buf);
    let written = before.saturating_sub(viewer.out_buf.len());
    viewer.replay_remaining = viewer.replay_remaining.saturating_sub(written);
    if outcome == FlushOutcome::Emptied && viewer.out_buf.capacity() > VIEWER_DRAIN_RETAIN_BYTES {
        viewer.out_buf.shrink_to(VIEWER_DRAIN_RETAIN_BYTES);
    }
    (outcome, written)
}

fn flush_deque_to_fd(fd: RawFd, buf: &mut VecDeque<u8>) -> FlushOutcome {
    while !buf.is_empty() {
        let (front, _) = buf.as_slices();
        if front.is_empty() {
            buf.make_contiguous();
            continue;
        }
        // SAFETY: `fd` is an open non-blocking descriptor and `front` is readable.
        let n = unsafe { libc::write(fd, front.as_ptr().cast::<libc::c_void>(), front.len()) };
        if n > 0 {
            buf.drain(..(n as usize));
        } else if n == 0 {
            return FlushOutcome::Closed;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return FlushOutcome::WouldBlock;
            }
            return FlushOutcome::Closed;
        }
    }
    FlushOutcome::Emptied
}

fn run_io_shard(poller: FdPoller, cmd_rx: Receiver<ShardCmd>, shutdown: Arc<AtomicBool>) {
    let mut state = ShardState::new(poller);
    let mut events: Vec<PollEvent> = Vec::with_capacity(64);
    while !shutdown.load(Ordering::Acquire) {
        state.drain_commands(&cmd_rx);
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match state.poller.wait(&mut events, None) {
            Ok(0) => continue,
            Ok(_) => {
                for &ev in &events {
                    if ev.wake {
                        state.drain_commands(&cmd_rx);
                        if shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                    state.handle_event(ev);
                }
            }
            Err(_) => break,
        }
    }
    state.cleanup_all();
}

fn write_all_fd_timeout(fd: RawFd, mut data: &[u8], timeout: Duration) -> Result<(), PtyError> {
    let deadline = Instant::now() + timeout;
    while !data.is_empty() {
        // SAFETY: `fd` is a valid non-blocking PTY master descriptor and `data` is readable.
        let written = unsafe { libc::write(fd, data.as_ptr().cast::<libc::c_void>(), data.len()) };
        if written > 0 {
            data = &data[(written as usize)..];
        } else if written == 0 {
            return Err(PtyError::io(
                "write PTY master",
                io::Error::new(io::ErrorKind::WriteZero, "zero-byte write to PTY master"),
            ));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let now = Instant::now();
                if now >= deadline {
                    return Err(PtyError::io(
                        "write PTY master",
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "PTY master write timed out (child stopped draining stdin)",
                        ),
                    ));
                }
                let rem = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(100));
                let ready = wait_ready(fd, PollInterest::Writable, rem).map_err(|e| {
                    PtyError::io("poll PTY master writable", io::Error::other(e.to_string()))
                })?;
                if ready.hangup {
                    return Err(PtyError::Exited("PTY master hangup during write".into()));
                }
                continue;
            }
            return Err(PtyError::io("write PTY master", err));
        }
    }
    Ok(())
}

fn set_fd_nonblocking(fd: RawFd) -> Result<(), PtyError> {
    // SAFETY: `F_GETFL` takes no variadic argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(PtyError::io("fcntl(F_GETFL)", io::Error::last_os_error()));
    }
    // SAFETY: `F_SETFL` sets `O_NONBLOCK` on the open descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(PtyError::io(
            "fcntl(F_SETFL, O_NONBLOCK)",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn dup_fd_cloexec(fd: RawFd) -> Result<OwnedFd, PtyError> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open descriptor with `FD_CLOEXEC` atomically.
    let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(PtyError::io(
            "fcntl(F_DUPFD_CLOEXEC)",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: `raw` is a fresh non-negative descriptor owned by the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn apply_winsize(
    master_fd: RawFd,
    cols: u16,
    rows: u16,
    xpixel: u16,
    ypixel: u16,
) -> Result<(), PtyError> {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: xpixel,
        ws_ypixel: ypixel,
    };
    // SAFETY: `ws` is a valid initialized `libc::winsize` passed to `TIOCSWINSZ`.
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws) };
    if rc != 0 {
        return Err(PtyError::io(
            "ioctl(TIOCSWINSZ)",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// Allocates a POSIX PTY `(master, slave)` pair with `FD_CLOEXEC`, `O_NONBLOCK` on master,
/// and initial window size.
fn open_pty_pair(cols: u16, rows: u16) -> Result<(OwnedFd, OwnedFd), PtyError> {
    // SAFETY: `posix_openpt` opens a fresh pseudoterminal master device.
    let master_raw = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master_raw < 0 {
        return Err(PtyError::io("posix_openpt", io::Error::last_os_error()));
    }
    // SAFETY: `master_raw` is a freshly opened valid descriptor.
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    set_fd_cloexec(master.as_raw_fd())
        .map_err(|err| PtyError::InvalidParams(format!("master FD_CLOEXEC: {err}")))?;
    set_fd_nonblocking(master.as_raw_fd())?;

    // SAFETY: `master` is a valid PTY master descriptor.
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0 {
        return Err(PtyError::io("grantpt", io::Error::last_os_error()));
    }
    // SAFETY: `master` is a valid PTY master descriptor.
    if unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(PtyError::io("unlockpt", io::Error::last_os_error()));
    }

    let slave = open_pty_slave(&master)?;
    apply_winsize(master.as_raw_fd(), cols, rows, 0, 0)?;
    Ok((master, slave))
}

#[cfg(target_os = "macos")]
fn open_pty_slave(master: &OwnedFd) -> Result<OwnedFd, PtyError> {
    let mut name_buf = [0 as libc::c_char; 128];
    // SAFETY: `TIOCPTYGNAME` expects a 128-byte char buffer on Darwin.
    let rc = unsafe {
        libc::ioctl(
            master.as_raw_fd(),
            libc::c_ulong::from(libc::TIOCPTYGNAME),
            name_buf.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return Err(PtyError::io(
            "ioctl(TIOCPTYGNAME)",
            io::Error::last_os_error(),
        ));
    }
    name_buf[name_buf.len() - 1] = 0;
    // SAFETY: `name_buf` is guaranteed NUL-terminated above.
    let slave_cstr = unsafe { CStr::from_ptr(name_buf.as_ptr()) };
    // SAFETY: `slave_cstr` is a valid NUL-terminated device path returned by the kernel.
    let slave_raw = unsafe {
        libc::open(
            slave_cstr.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_raw < 0 {
        return Err(PtyError::io("open PTY slave", io::Error::last_os_error()));
    }
    // SAFETY: `slave_raw` is a fresh valid descriptor returned by `open(2)`.
    Ok(unsafe { OwnedFd::from_raw_fd(slave_raw) })
}

#[cfg(not(target_os = "macos"))]
fn open_pty_slave(master: &OwnedFd) -> Result<OwnedFd, PtyError> {
    let mut name_buf = [0 as libc::c_char; 128];
    // SAFETY: `ptsname_r` writes a NUL-terminated slave path into `name_buf`.
    let rc = unsafe { libc::ptsname_r(master.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) };
    if rc != 0 {
        return Err(PtyError::io("ptsname_r", io::Error::from_raw_os_error(rc)));
    }
    name_buf[name_buf.len() - 1] = 0;
    // SAFETY: `name_buf` is guaranteed NUL-terminated above.
    let slave_cstr = unsafe { CStr::from_ptr(name_buf.as_ptr()) };
    // SAFETY: `slave_cstr` is a valid NUL-terminated device path returned by `ptsname_r`.
    let slave_raw = unsafe {
        libc::open(
            slave_cstr.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_raw < 0 {
        return Err(PtyError::io("open PTY slave", io::Error::last_os_error()));
    }
    // SAFETY: `slave_raw` is a fresh valid descriptor returned by `open(2)`.
    Ok(unsafe { OwnedFd::from_raw_fd(slave_raw) })
}

// SIGKILL delivery does not guarantee that waitpid is ready. Keep the ordinary
// fast path synchronous, but never pin the PTY service waiting on a delayed exit.
fn poll_exit(child: &Mutex<Child>) -> bool {
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut guard = child.lock().unwrap_or_else(|err| err.into_inner());
    loop {
        match guard.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => break,
            Err(err) => {
                eprintln!("ptyd: cannot poll child {}: {err}", guard.id());
                break;
            }
        }
    }
    false
}

fn reap_after_kill(child: &Arc<Mutex<Child>>) {
    if poll_exit(child) {
        return;
    }
    let pending = Arc::clone(child);
    if let Err(err) = thread::Builder::new()
        .name("ptyd-reap".into())
        .spawn(move || {
            let mut child = pending.lock().unwrap_or_else(|err| err.into_inner());
            if let Err(err) = child.wait() {
                eprintln!("ptyd: cannot reap child {}: {err}", child.id());
            }
        })
    {
        eprintln!("ptyd: cannot start reaper: {err}. Retrying foreground poll.");
        if !poll_exit(child) {
            let pid = child.lock().unwrap_or_else(|err| err.into_inner()).id();
            eprintln!("ptyd: child {pid} still unreaped after reaper startup failure");
        }
    }
}

#[cfg(test)]
mod teardown {
    use super::*;

    #[test]
    fn shutdown_reaps_graceful_and_stubborn_children_once() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::process::ExitStatusExt;
        for trap in ["exit 17", "", "exit 17", ""] {
            let cfg = PtySpawnConfig {
                args: vec![
                    "-c".into(),
                    format!("trap '{trap}' HUP TERM; echo ready; while :; do read -r line; done"),
                ],
                ..Default::default()
            };
            let mut session = LivePtySession::spawn("teardown", &cfg)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !session.scrollback_snapshot()?.starts_with(b"ready") {
                assert!(Instant::now() < deadline, "fixture unavailable");
                thread::sleep(Duration::from_millis(10));
            }
            let started = Instant::now();
            session.terminate();
            session.terminate();
            assert!(started.elapsed() < Duration::from_secs(2));
            assert!(!session.is_alive());
            let status = session
                .child
                .lock()
                .map_err(|_| "child lock")?
                .try_wait()?
                .ok_or("still running")?;
            if trap.is_empty() {
                assert_eq!(status.signal(), Some(libc::SIGKILL));
            } else {
                assert_eq!(status.code(), Some(17));
            }
        }
        Ok(())
    }

    #[test]
    fn interactive_shell_closes_promptly_without_zombies() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::process::ExitStatusExt;
        let cases: &[(&str, &[&str])] = &[("/bin/sh", &["-i"]), ("/bin/zsh", &["-f", "-i"])];
        for &(program, args) in cases {
            if !Path::new(program).is_file() {
                continue;
            }
            let cfg = PtySpawnConfig {
                program: program.to_owned(),
                args: args.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            };
            let mut session = LivePtySession::spawn("fast-close", &cfg)?;
            // Wait briefly for the interactive shell to initialize its signal handlers.
            thread::sleep(Duration::from_millis(80));
            let started = Instant::now();
            session.terminate();
            let elapsed = started.elapsed();
            eprintln!("interactive close latency ({program} {args:?}): {elapsed:?}");
            assert!(
                elapsed < Duration::from_millis(100),
                "{program} {args:?} terminate() took {elapsed:?}, expected < 100ms"
            );
            assert!(!session.is_alive());
            let status = session
                .child
                .lock()
                .map_err(|_| "child lock")?
                .try_wait()?
                .ok_or("child left unreaped (zombie)")?;
            assert!(status.code().is_some() || status.signal().is_some());
        }
        Ok(())
    }

    #[test]
    fn delayed_reap_does_not_block_session_shutdown() -> Result<(), Box<dyn std::error::Error>> {
        // Model a child that stays un-waitable beyond escalation. The fixture exits on its own.
        let child = Arc::new(Mutex::new(Command::new("/bin/sleep").arg("2").spawn()?));
        let started = Instant::now();
        reap_after_kill(&child);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "reaping blocked teardown"
        );
        let deadline = started + Duration::from_secs(6);
        while Arc::strong_count(&child) > 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(Arc::strong_count(&child), 1);
        let pid = i32::try_from(child.lock().map_err(|_| "child lock")?.id())?;
        // SAFETY: inspect only this fixture's direct child. No signal or group operation.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        Ok(())
    }

    #[test]
    fn default_pty_env_applies_lang_only_when_locale_unset() {
        use std::ffi::OsStr;

        let unset = build_default_pty_env(None, None, &[]);
        assert!(unset.contains(&("TERM", "xterm-256color")));
        assert!(unset.contains(&("COLORTERM", "truecolor")));
        assert!(unset.contains(&("TERM_PROGRAM", "OwO-Mux")));
        assert!(unset.contains(&("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"))));
        assert!(unset.contains(&("PI_PROGRAM_STATUS", "1")));
        assert!(unset.contains(&("LANG", "en_US.UTF-8")));

        let empty_parent = build_default_pty_env(Some(OsStr::new("")), Some(OsStr::new("")), &[]);
        assert!(empty_parent.contains(&("LANG", "en_US.UTF-8")));

        let parent_lang = build_default_pty_env(Some(OsStr::new("fr_FR.UTF-8")), None, &[]);
        assert!(!parent_lang.iter().any(|(k, _)| *k == "LANG"));

        let parent_lc_all = build_default_pty_env(None, Some(OsStr::new("C.UTF-8")), &[]);
        assert!(!parent_lc_all.iter().any(|(k, _)| *k == "LANG"));

        let caller_lang = build_default_pty_env(None, None, &[("LANG".into(), "de_DE.UTF-8".into())]);
        assert!(!caller_lang.iter().any(|(k, _)| *k == "LANG"));

        let caller_lc_all = build_default_pty_env(None, None, &[("LC_ALL".into(), "C".into())]);
        assert!(!caller_lc_all.iter().any(|(k, _)| *k == "LANG"));
    }

    #[test]
    fn pty_spawn_exports_session_id_home_sock_and_release_bin_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp_root = std::env::temp_dir().join(format!(
            "owo-pty-env-381-{}",
            std::process::id()
        ));
        let release_dir = tmp_root.join("global/releases/current");
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&release_dir)?;
        std::fs::write(release_dir.join("owo"), b"#!/bin/sh\n")?;
        let sock_path = tmp_root.join("global/run/owod.sock");

        let cfg = PtySpawnConfig {
            args: vec![
                "-c".into(),
                "printf 'SID=%s\\nHOME_OWO=%s\\nSOCK=%s\\nPATH=%s\\nDONE\\n' \"$OWO_SESSION_ID\" \"$OWO_HOME\" \"$OWO_CTL_SOCK\" \"$PATH\"".into(),
            ],
            env: vec![
                // Stale caller OWO_SESSION_ID must NOT clobber the spawned session's real ID.
                ("OWO_SESSION_ID".into(), "stale-parent-sess".into()),
                ("OWO_HOME".into(), tmp_root.to_string_lossy().into_owned()),
                ("OWO_CTL_SOCK".into(), sock_path.to_string_lossy().into_owned()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ],
            ..Default::default()
        };
        let mut session = LivePtySession::spawn("sess-381-live", &cfg)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let output = loop {
            let text = String::from_utf8_lossy(&session.scrollback_snapshot()?).into_owned();
            if text.contains("DONE") {
                break text;
            }
            assert!(Instant::now() < deadline, "timed out waiting for env dump:\n{text}");
            thread::sleep(Duration::from_millis(10));
        };
        session.terminate();
        let _ = std::fs::remove_dir_all(&tmp_root);

        assert!(
            output.contains("SID=sess-381-live"),
            "expected authoritative OWO_SESSION_ID=sess-381-live in:\n{output}"
        );
        assert!(
            output.contains(&format!("HOME_OWO={}", tmp_root.display())),
            "expected OWO_HOME in:\n{output}"
        );
        assert!(
            output.contains(&format!("SOCK={}", sock_path.display())),
            "expected OWO_CTL_SOCK in:\n{output}"
        );
        assert!(
            output.contains(&format!("PATH={}:/usr/bin:/bin", release_dir.display())),
            "expected release bin prepended to PATH without clobbering existing entries:\n{output}"
        );
        Ok(())
    }

    #[test]
    fn build_pty_path_prepends_release_bin_validates_paths_and_falls_back_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let tmp_root = std::env::temp_dir().join(format!(
            "owo-pty-env-unit-381-{}",
            std::process::id()
        ));
        let release_dir = tmp_root.join("global/releases/current");
        let empty_home = tmp_root.join("empty-home");
        let empty_release_dir = empty_home.join("global/releases/current");
        let bad_sym_home = tmp_root.join("bad-sym-home");
        let bad_sym_releases = bad_sym_home.join("global/releases");
        let fallback_bin = tmp_root.join("fallback-bin");
        let sub_dir = tmp_root.join("sub");
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&release_dir)?;
        std::fs::write(release_dir.join("owo"), b"#!/bin/sh\n")?;
        std::fs::create_dir_all(&empty_release_dir)?;
        std::fs::create_dir_all(&bad_sym_releases)?;
        symlink("../releases/current", bad_sym_releases.join("current"))?;
        std::fs::create_dir_all(&fallback_bin)?;
        std::fs::write(fallback_bin.join("owo"), b"#!/bin/sh\n")?;
        std::fs::create_dir_all(&sub_dir)?;

        // 1. Prepends active release bin dir ahead of existing PATH entries.
        let merged_path = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: Some(tmp_root.as_os_str()),
                parent_home: None,
                parent_path: Some(OsStr::new("/usr/bin:/bin")),
                current_exe: None,
            },
            &[],
        );
        assert_eq!(
            merged_path,
            Some(OsString::from(format!(
                "{}:/usr/bin:/bin",
                release_dir.display()
            )))
        );

        // 2. Does not duplicate PATH entry when release dir is already present.
        let already_on_path = format!("/opt/tools:{}:/usr/bin", release_dir.display());
        let dedup_path = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: Some(tmp_root.as_os_str()),
                parent_home: None,
                parent_path: Some(OsStr::new(&already_on_path)),
                current_exe: None,
            },
            &[],
        );
        assert_eq!(dedup_path, None);

        // 3. Empty releases/current without `owo` binary falls back to current_exe dir containing `owo`.
        let exe_path = fallback_bin.join("owo-ptyd");
        let fallback_path = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: Some(empty_home.as_os_str()),
                parent_home: None,
                parent_path: Some(OsStr::new("/usr/bin")),
                current_exe: Some(&exe_path),
            },
            &[],
        );
        assert_eq!(
            fallback_path,
            Some(OsString::from(format!(
                "{}:/usr/bin",
                fallback_bin.display()
            )))
        );

        // 4. Rejects lexical `..` traversal even when the resolved release dir exists on disk.
        let traversal_home = sub_dir.join("..");
        let no_traversal_path = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: Some(traversal_home.as_os_str()),
                parent_home: None,
                parent_path: None,
                current_exe: None,
            },
            &[],
        );
        assert_eq!(no_traversal_path, None);

        // 5. Rejects relative OWO_HOME and symlink targets containing `..`.
        let relative_path = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: Some(OsStr::new(".owo")),
                parent_home: None,
                parent_path: None,
                current_exe: None,
            },
            &[],
        );
        assert_eq!(relative_path, None);

        let bad_sym_path = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: Some(bad_sym_home.as_os_str()),
                parent_home: None,
                parent_path: None,
                current_exe: None,
            },
            &[],
        );
        assert_eq!(bad_sym_path, None);

        // 6. Empty/unset PATH still receives just the release bin dir without trailing colon.
        let empty_base_path = build_pty_path_with_release_bin(
            &PtyPathInputs {
                parent_owo_home: Some(tmp_root.as_os_str()),
                parent_home: None,
                parent_path: None,
                current_exe: None,
            },
            &[],
        );
        assert_eq!(empty_base_path, Some(release_dir.as_os_str().to_os_string()));

        let _ = std::fs::remove_dir_all(&tmp_root);
        Ok(())
    }

    #[test]
    fn login_shell_detection_matches_only_standard_login_shells() {
        for prog in [
            "zsh",
            "/bin/zsh",
            "bash",
            "/bin/bash",
            "fish",
            "/usr/local/bin/fish",
            "ksh",
            "/bin/ksh",
            "tcsh",
            "/bin/tcsh",
        ] {
            assert!(
                is_login_shell_program(prog),
                "expected '{prog}' to be treated as a login shell"
            );
        }
        for prog in ["", "/bin/sh", "sh", "/bin/cat", "claude", "/usr/bin/env"] {
            assert!(
                !is_login_shell_program(prog),
                "expected '{prog}' NOT to be treated as a login shell"
            );
        }
    }

    #[test]
    fn pty_io_pool_multiplexes_concurrent_sessions_and_bidirectional_input()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let default_shards = PtyIoPool::default_shard_count();
        assert!(
            (PTY_IO_SHARD_MIN..=PTY_IO_SHARD_MAX).contains(&default_shards),
            "default shard count {default_shards} out of [2, 4]"
        );

        let pool = PtyIoPool::new(2)?;
        assert_eq!(pool.shard_count(), 2);

        // Spawn 8 concurrent sessions on 2 shards (4 per shard), each with an attached viewer.
        let mut sessions = Vec::new();
        let mut viewers = Vec::new();
        for idx in 0..8usize {
            let cfg = PtySpawnConfig {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!("for i in $(seq 1 80); do printf 'S{idx:02}-%03d\\n' \"$i\"; done; echo DONE_{idx}"),
                ],
                ..Default::default()
            };
            let sess = LivePtySession::spawn_in_pool(Arc::clone(&pool), format!("pool-s-{idx}"), &cfg)?;
            let (client, pty_end) = UnixStream::pair()?;
            client.set_read_timeout(Some(Duration::from_millis(100)))?;
            let _vid = sess.attach_stream(OwnedFd::from(pty_end), true)?;
            sessions.push(sess);
            viewers.push(client);
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        for (idx, viewer) in viewers.iter_mut().enumerate() {
            let marker = format!("DONE_{idx}");
            let mut acc = Vec::new();
            let mut buf = [0u8; 4096];
            while Instant::now() < deadline {
                match viewer.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        acc.extend_from_slice(&buf[..n]);
                        if String::from_utf8_lossy(&acc).contains(&marker) {
                            break;
                        }
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                    Err(err) => return Err(err.into()),
                }
            }
            let text = String::from_utf8_lossy(&acc);
            assert!(
                text.contains(&marker),
                "session {idx} viewer missed completion marker: {text:?}"
            );
            assert!(text.contains(&format!("S{idx:02}-001")));
            assert!(text.contains(&format!("S{idx:02}-080")));
        }

        // Verify viewer->master bidirectional input on the same pool.
        let echo_cfg = PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "stty -echo; exec /bin/cat".into()],
            ..Default::default()
        };
        let mut echo_sess = LivePtySession::spawn_in_pool(Arc::clone(&pool), "pool-echo", &echo_cfg)?;
        thread::sleep(Duration::from_millis(50));
        let (mut echo_client, echo_pty_end) = UnixStream::pair()?;
        echo_client.set_read_timeout(Some(Duration::from_millis(200)))?;
        let _ = echo_sess.attach_stream(OwnedFd::from(echo_pty_end), false)?;
        echo_client.write_all(b"POOL_BIDIR_OK\n")?;
        let mut got = Vec::new();
        let mut tmp = [0u8; 256];
        let bidir_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < bidir_deadline {
            match echo_client.read(&mut tmp) {
                Ok(n) if n > 0 => {
                    got.extend_from_slice(&tmp[..n]);
                    if String::from_utf8_lossy(&got).contains("POOL_BIDIR_OK") {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert!(String::from_utf8_lossy(&got).contains("POOL_BIDIR_OK"));
        echo_sess.terminate();

        for mut sess in sessions {
            sess.terminate();
        }
        // Pool drops cleanly after all sessions drop (joins both shard threads without hang).
        drop(pool);
        Ok(())
    }

    #[test]
    fn replay_header_round_trips_and_rejects_bad_magic_or_version()
    -> Result<(), Box<dyn std::error::Error>> {
        for len in [0u64, 1, 4096, 4 * 1024 * 1024, u64::MAX] {
            let hdr = encode_replay_header(len);
            assert_eq!(decode_replay_header(&hdr)?, len);
        }
        let mut bad_magic = encode_replay_header(128);
        bad_magic[0] = b'X';
        assert!(decode_replay_header(&bad_magic).is_err());

        let mut bad_ver = encode_replay_header(128);
        bad_ver[7] = 99;
        assert!(decode_replay_header(&bad_ver).is_err());
        Ok(())
    }

    #[test]
    fn semantic_event_extractor_parses_osc133_rate_limits_spinners_and_redacts_titles() {
        let mut ex = SemanticEventExtractor::new();
        let mut events = Vec::new();
        let mut telemetry = Vec::new();
        let t0 = Instant::now();

        // 50 spinner redraws emit only the first `agent_state` (`busy`) transition.
        for i in 0..50u32 {
            ex.feed_chunk(
                format!("\r·{i} Thinking…").as_bytes(),
                t0 + Duration::from_millis(u64::from(i) * 40),
                &mut events,
                &mut telemetry,
            );
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].name, "agent_state");
        assert_eq!(events[0].payload["state"], "busy");
        assert!(telemetry.is_empty());

        // After idle quiescence, transitions once to `idle`.
        events.clear();
        ex.on_tick(t0 + Duration::from_secs(5), &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].name, "agent_state");
        assert_eq!(events[0].payload["state"], "idle");

        // OSC 133;C and 133;D;1 split across chunks emit `command_started` + `command_finished(1)`.
        events.clear();
        let t1 = t0 + Duration::from_secs(7);
        ex.feed_chunk(b"\x1b]133;", t1, &mut events, &mut telemetry);
        ex.feed_chunk(b"C\x07\x1b]133;D;1\x1b\\", t1, &mut events, &mut telemetry);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].name, "command_started");
        assert_eq!(events[1].name, "command_finished");
        assert_eq!(events[1].payload["exit_code"], 1);

        // Standalone bells in a burst are rate-limited to 1/s.
        events.clear();
        ex.feed_chunk(b"\x07\x07\x07\x07", t1, &mut events, &mut telemetry);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].name, "bell");

        // Title change redacts secrets and deduplicates identical titles.
        events.clear();
        let t2 = t1 + Duration::from_secs(2);
        ex.feed_chunk(
            b"\x1b]2;deploy sk-secret1234567890\x07",
            t2,
            &mut events,
            &mut telemetry,
        );
        ex.feed_chunk(
            b"\x1b]2;deploy sk-secret1234567890\x07",
            t2 + Duration::from_secs(2),
            &mut events,
            &mut telemetry,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].name, "title_changed");
        let title = events[0].payload["title"].as_str().unwrap_or("");
        assert!(!title.contains("sk-secret1234567890"));
        assert!(title.contains("[REDACTED]"));
    }

    #[test]
    fn semantic_event_extractor_extracts_osc_7501_7577_and_21337_v2_across_chunks()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::agent_profile::{OscProgramStatusKind, OscProgramStatusState};

        let mut ex = SemanticEventExtractor::new();
        let mut events = Vec::new();
        let mut telemetry = Vec::new();
        let t0 = Instant::now();

        // 1. OSC 7501 blocked/permission with base64 message ("Allow bash?") split across chunks.
        ex.feed_chunk(
            b"\x1b]7501;state=blocked:kind=permission:app=pi:",
            t0,
            &mut events,
            &mut telemetry,
        );
        ex.feed_chunk(
            b"progress=40:msg=QWxsb3cgYmFzaD8=\x07",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert_eq!(telemetry.len(), 1);
        let PtyTelemetryUpdate::ProgramStatus(status) = &telemetry[0] else {
            return Err(format!("expected ProgramStatus, got {:?}", telemetry[0]).into());
        };
        assert_eq!(status.state, OscProgramStatusState::Blocked);
        assert_eq!(status.kind, OscProgramStatusKind::Permission);
        assert_eq!(status.app.as_deref(), Some("pi"));
        assert_eq!(status.progress, Some(40));
        assert_eq!(status.message.as_deref(), Some("Allow bash?"));

        // 2. OSC 7577 session resume (ST terminated).
        telemetry.clear();
        ex.feed_chunk(
            b"\x1b]7577;app=pi:session_id=pi-sess-1:resume=res_tok_99\x1b\\",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert_eq!(telemetry.len(), 1);
        let PtyTelemetryUpdate::SessionResume(res) = &telemetry[0] else {
            return Err(format!("expected SessionResume, got {:?}", telemetry[0]).into());
        };
        assert_eq!(res.app.as_deref(), Some("pi"));
        assert_eq!(res.session_id.as_deref(), Some("pi-sess-1"));
        assert_eq!(res.resume.as_deref(), Some("res_tok_99"));
        assert!(!res.clear);

        // 3. Compact OSC 21337;v=2 telemetry > 256 bytes (verifying MAX_OSC_PAYLOAD_BYTES buffer).
        telemetry.clear();
        let long_msg = "A".repeat(240);
        // Base64 of 240 'A's is 80 * "QUFB" = 320 bytes (> legacy 256 B cap).
        let b64_long = "QUFB".repeat(80);
        let osc_v2 = format!(
            "\x1b]21337;v=2;agent=pi;provider=anthropic;model=claude-sonnet-4-6;used=6400;win=10000;cost=0.42;status=working;msg={b64_long}\x07"
        );
        assert!(osc_v2.len() > 350);
        ex.feed_chunk(osc_v2.as_bytes(), t0, &mut events, &mut telemetry);
        assert_eq!(telemetry.len(), 1);
        let PtyTelemetryUpdate::CompactTelemetry(t) = &telemetry[0] else {
            return Err(format!("expected CompactTelemetry, got {:?}", telemetry[0]).into());
        };
        assert_eq!(t.agent.as_deref(), Some("pi"));
        assert_eq!(t.provider.as_deref(), Some("anthropic"));
        assert_eq!(t.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(t.ctx_pct, Some(64));
        assert_eq!(t.cost_usd, Some(0.42));
        assert_eq!(t.status, Some(OscProgramStatusState::Working));
        assert_eq!(t.attention_message.as_deref(), Some(long_msg.as_str()));

        // 4. Malformed / out-of-range / unsupported-version / invalid-UTF8 OSC 21337;v=*
        //    must fail closed even when a valid `status=` field is also present.
        for bad in [
            b"\x1b]21337;v=2;ctx=101;cost=-1.0\x07".as_slice(),
            b"\x1b]21337;v=2;status=blocked;ctx=101;cost=-1.0\x07".as_slice(),
            b"\x1b]21337;v=99;status=blocked\x07".as_slice(),
            b"\x1b]21337;v=2;agent=pi\xff;status=working\x07".as_slice(),
        ] {
            telemetry.clear();
            ex.feed_chunk(bad, t0, &mut events, &mut telemetry);
            assert!(
                telemetry.is_empty(),
                "expected malformed OSC 21337 to fail closed, got {telemetry:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn semantic_event_extractor_parses_osc7_cwd_and_rejects_malformed_uris()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ex = SemanticEventExtractor::new();
        let mut events = Vec::new();
        let mut telemetry = Vec::new();
        let t0 = Instant::now();

        // 1. Standard BEL-terminated file://host/path with percent-encoded spaces, split across chunks.
        ex.feed_chunk(
            b"\x1b]7;file://MacBook.local/tmp/my%20repo",
            t0,
            &mut events,
            &mut telemetry,
        );
        ex.feed_chunk(b"/sub\x07", t0, &mut events, &mut telemetry);
        assert_eq!(
            telemetry,
            vec![PtyTelemetryUpdate::Osc7Cwd {
                path: "/tmp/my repo/sub".to_owned(),
                host: "MacBook.local".to_owned(),
            }]
        );

        // 2. Repeated identical OSC 7 on prompt redraws is deduplicated (no channel flood).
        telemetry.clear();
        ex.feed_chunk(
            b"\x1b]7;file://MacBook.local/tmp/my%20repo/sub\x07",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert!(
            telemetry.is_empty(),
            "identical OSC 7 redraw must be deduplicated, got {telemetry:?}"
        );

        // 3. ST-terminated file:///path (empty host) and bare absolute path.
        telemetry.clear();
        ex.feed_chunk(
            b"\x1b]7;FILE:///tmp/plain\x1b\\\x1b]7;/tmp/bare\x07",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert_eq!(
            telemetry,
            vec![
                PtyTelemetryUpdate::Osc7Cwd {
                    path: "/tmp/plain".to_owned(),
                    host: String::new(),
                },
                PtyTelemetryUpdate::Osc7Cwd {
                    path: "/tmp/bare".to_owned(),
                    host: String::new(),
                },
            ]
        );

        // 4. Missing slash, traversal (`..`/`%2e%2e`), bad percent-escape, embedded NUL/control,
        //    http://, and >MAX_OSC_BUF_BYTES payloads fail closed.
        let oversized = format!("\x1b]7;file://localhost/{}\x07", "a".repeat(MAX_OSC_BUF_BYTES + 32));
        for bad in [
            b"\x1b]7;file://localhost\x07".as_slice(),
            b"\x1b]7;file://localhost/tmp/../etc\x07".as_slice(),
            b"\x1b]7;file://localhost/tmp/%2e%2e/etc\x07".as_slice(),
            b"\x1b]7;file://localhost/tmp/bad%ZZ\x07".as_slice(),
            b"\x1b]7;file://localhost/tmp/nul%00dir\x07".as_slice(),
            b"\x1b]7;http://example.com/tmp\x07".as_slice(),
            b"\x1b]7;relative/path\x07".as_slice(),
            oversized.as_bytes(),
        ] {
            telemetry.clear();
            ex.feed_chunk(bad, t0, &mut events, &mut telemetry);
            assert!(
                telemetry.is_empty(),
                "expected malformed OSC 7 to fail closed, got {telemetry:?}"
            );
        }
        assert_eq!(probe_process_cwd(0), None);
        assert_eq!(probe_process_cwd(u32::MAX), None);
        Ok(())
    }

    #[test]
    fn ticket_450_semantic_extractor_emits_osc02_titles_and_osc133_commands_without_rate_limit_loss(
    ) {
        let mut ex = SemanticEventExtractor::new();
        let mut events = Vec::new();
        let mut telemetry = Vec::new();
        let t0 = Instant::now();

        // Rapid consecutive OSC 0/2 title updates across chunks both reach TerminalTitle
        // (even within the 500ms owo-log.db rate limit), while intra-chunk bursts coalesce
        // to the final title so spinners cannot flood `telemetry_tx`.
        ex.feed_chunk(
            b"\x1b]0;Fixing \xe2\x80\xae\xd8\x9cauth\x07",
            t0,
            &mut events,
            &mut telemetry,
        );
        ex.feed_chunk(
            b"\x1b]2;Running cargo test\x1b\\",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert_eq!(
            telemetry,
            vec![
                PtyTelemetryUpdate::TerminalTitle(Some("Fixing auth".to_owned())),
                PtyTelemetryUpdate::TerminalTitle(Some("Running cargo test".to_owned())),
            ]
        );
        // 500-sequence burst inside a single feed_chunk coalesces to 1 final TerminalTitle.
        telemetry.clear();
        let mut burst = Vec::new();
        for i in 0..500usize {
            let label = if i % 2 == 0 { "spin-a" } else { "spin-b" };
            burst.extend_from_slice(format!("\x1b]2;{label}\x07").as_bytes());
        }
        ex.feed_chunk(&burst, t0, &mut events, &mut telemetry);
        assert_eq!(
            telemetry,
            vec![PtyTelemetryUpdate::TerminalTitle(Some("spin-b".to_owned()))],
            "500-title burst in one chunk must coalesce to 1 final TerminalTitle"
        );

        // Secret redaction: bidi-split token reconstitution, KEY=value, and Basic auth are scrubbed.
        telemetry.clear();
        ex.feed_chunk(
            b"\x1b]2;sk-\xe2\x80\x8eant-api03-secretvalue1234567890\x07",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert!(
            matches!(
                telemetry.as_slice(),
                [PtyTelemetryUpdate::TerminalTitle(Some(t))]
                    if !t.contains("secretvalue") && t.contains("[REDACTED]")
            ),
            "bidi-split secret must be redacted after bidi stripping: {telemetry:?}"
        );
        telemetry.clear();
        ex.feed_chunk(
            b"\x1b]133;C;command=API_KEY=supersecret99 Basic dXNlcjpwYXNz ./deploy\x07",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert!(
            matches!(
                telemetry.as_slice(),
                [PtyTelemetryUpdate::ActiveCommand(Some(cmd))]
                    if !cmd.contains("supersecret99")
                        && !cmd.contains("dXNlcjpwYXNz")
                        && cmd.contains("API_KEY=[REDACTED]")
                        && cmd.contains("Basic [REDACTED]")
            ),
            "KEY=value and Basic auth must be scrubbed from OSC 133 command: {telemetry:?}"
        );

        // Duplicate title is deduplicated.
        telemetry.clear();
        ex.feed_chunk(b"\x1b]2;Running cargo test\x07", t0, &mut events, &mut telemetry);
        telemetry.clear();
        ex.feed_chunk(b"\x1b]2;Running cargo test\x07", t0, &mut events, &mut telemetry);
        assert!(telemetry.is_empty(), "duplicate title should deduplicate");

        // Empty OSC 0 clears dynamic title.
        ex.feed_chunk(b"\x1b]0;\x07", t0, &mut events, &mut telemetry);
        assert_eq!(telemetry, vec![PtyTelemetryUpdate::TerminalTitle(None)]);

        // OSC 133;C command metadata (percent-encoded cmdline_url and plain command=) sets
        // ActiveCommand, and OSC 133;D / 133;A clears it.
        telemetry.clear();
        ex.feed_chunk(
            b"\x1b]133;C;cmdline_url=cargo%20test%20-p%20owo-mux\x07",
            t0,
            &mut events,
            &mut telemetry,
        );
        assert_eq!(
            telemetry,
            vec![PtyTelemetryUpdate::ActiveCommand(Some(
                "cargo test -p owo-mux".to_owned()
            ))]
        );
        telemetry.clear();
        ex.feed_chunk(b"\x1b]133;D;0\x07", t0, &mut events, &mut telemetry);
        assert_eq!(telemetry, vec![PtyTelemetryUpdate::ActiveCommand(None)]);

        telemetry.clear();
        ex.feed_chunk(b"\x1b]133;C;command=git status\x07", t0, &mut events, &mut telemetry);
        assert_eq!(
            telemetry,
            vec![PtyTelemetryUpdate::ActiveCommand(Some("git status".to_owned()))]
        );
        telemetry.clear();
        ex.feed_chunk(b"\x1b]133;A\x07", t0, &mut events, &mut telemetry);
        assert_eq!(telemetry, vec![PtyTelemetryUpdate::ActiveCommand(None)]);
    }

    #[test]
    fn live_pty_session_probes_live_cwd_after_cd() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-ptyd-live-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir_a = root.join("dir-a");
        let dir_b = root.join("dir-b");
        let dir_fg = root.join("dir-fg");
        std::fs::create_dir_all(&dir_a)?;
        std::fs::create_dir_all(&dir_b)?;
        std::fs::create_dir_all(&dir_fg)?;

        let cfg = PtySpawnConfig {
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: Some(dir_a.clone()),
            ..Default::default()
        };
        let mut session = LivePtySession::spawn("live-cwd-test", &cfg)?;
        let canon_b = std::fs::canonicalize(&dir_b)?;
        let cmd = format!("cd '{}'; echo CD_READY\n", dir_b.display());
        session.write_input(cmd.as_bytes())?;

        let deadline = Instant::now() + Duration::from_secs(5);
        // The PTY echoes the input line, which already contains `CD_READY`. Wait for the
        // command's own `echo CD_READY` output so `cd` has finished before probing cwd.
        while String::from_utf8_lossy(&session.scrollback_snapshot()?)
            .matches("CD_READY")
            .count()
            < 2
        {
            assert!(Instant::now() < deadline, "shell did not complete cd");
            thread::sleep(Duration::from_millis(15));
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let probed = session.live_cwd().ok_or("expected live_cwd to resolve")?;
            let canon_probed = std::fs::canonicalize(&probed).unwrap_or(probed);
            assert_eq!(canon_probed, canon_b);
        }
        let _ = canon_b;

        session.terminate();
        assert_eq!(
            session.live_cwd(),
            None,
            "terminated PTY session must return None for live_cwd"
        );

        // Foreground child in a separate job-control pgrp (`tcgetpgrp != child_pid`) wins over parent shell.
        let fg_cfg = PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-m".into()],
            cwd: Some(dir_a.clone()),
            ..Default::default()
        };
        let mut fg_session = LivePtySession::spawn("live-cwd-fg-test", &fg_cfg)?;
        let fg_cmd = format!(
            "sh -c \"cd '{}' && echo FG_READY && exec /bin/cat\"\n",
            dir_fg.display()
        );
        fg_session.write_input(fg_cmd.as_bytes())?;
        let fg_deadline = Instant::now() + Duration::from_secs(5);
        // The PTY echoes the input line, which already contains `FG_READY`. Wait for the
        // foreground child's own `echo FG_READY` output before probing cwd.
        while String::from_utf8_lossy(&fg_session.scrollback_snapshot()?)
            .matches("FG_READY")
            .count()
            < 2
        {
            assert!(Instant::now() < fg_deadline, "foreground child did not start");
            thread::sleep(Duration::from_millis(15));
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let canon_fg = std::fs::canonicalize(&dir_fg)?;
            let probed_fg = fg_session.live_cwd().ok_or("expected fg live_cwd")?;
            let canon_probed_fg = std::fs::canonicalize(&probed_fg).unwrap_or(probed_fg);
            assert_eq!(
                canon_probed_fg, canon_fg,
                "live_cwd must resolve foreground tcgetpgrp process CWD over parent shell"
            );
        }
        fg_session.terminate();
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }
}
