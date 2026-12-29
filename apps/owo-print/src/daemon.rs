// SPDX-License-Identifier: Apache-2.0

//! Consolidated `owod` v2 control-plane module (`PrintControlSession`, `PermReportHandle`,
//! `report_perm_oneshot`, and `connect_and_run`) backed by `owo_ctl::tokio_host::TokioDaemonHost`
//! and `owo_ctl::ReconnectMachine`.
//!
//! Guarantees:
//! - Single outbound `AF_UNIX` socket for the live daemon (including over-session `auth.perm_report`
//!   delivery and reconnect replay via `PermReportHandle`).
//! - Multi-printer reactive `state.publish` (`print.status.<device_id>` for every configured
//!   printer plus the backward-compatible `print.status` default alias) and `events.emit` on
//!   coarse printer state/fault transitions.
//! - Non-blocking bounded concurrent `service.call` dispatch (`MAX_INFLIGHT_REQUESTS`) so
//!   heartbeats (`ping`/`pong`), `state.publish`, `stream.open`, `SIGTERM`/`lifecycle.quit`,
//!   and urgent `print.cancel_job`/`print.pause_job` calls stay responsive during long slices
//!   or FTPS uploads.
//! - Deterministic jittered backoff, `hub.draining.reconnect_after_ms`, `EVFILT_VNODE` wake,
//!   configured `FleetConfig.daemon.connect_timeout_ms`, clean `CONFLICT` exit, and fail-closed
//!   terminal `SecurityHalted`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::error::{CtlError, ErrorCode, ErrorObject};
use owo_ctl::host::HostEvent;
use owo_ctl::model::{
    ClientIdentity, Envelope, EventEmitParams, FEATURE_SCM_RIGHTS, HelloParams, PeerRole,
    RegisterParams, StatePublishParams, compiled_build_commit,
};
use owo_ctl::peer::{CallerOrigin, PeerAuthPolicy, VerifiedPeer};
use owo_ctl::reconnect::{ReconnectMachine, parse_hub_draining_reconnect_ms};
use owo_ctl::stream::StreamFdKind;
use owo_ctl::tokio_host::{
    AsyncFrameReader, AsyncReconnectDisposition, TokioDaemonHost, classify_async_reconnect_error,
    drain_unexpected_stream_open_async, resolve_stream_fd_kind, try_ctl_read_async,
    wait_backoff_or_dir_event_async, write_envelope_async,
};
use owo_ctl::{
    MAX_INFLIGHT_REQUESTS, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR, StreamOpenNotify, is_security_error,
};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::core::config::DaemonConfig;
use crate::core::local_network::{
    LocalNetworkStatus, PERM_REPORT_SERVICE_CALL_TIMEOUT_MS,
    build_auth_perm_report_service_call_params, clamp_preflight_timeout,
};
use crate::service::{
    PRINT_SERVICE_ID, PRINT_STATUS_STATE_KEY, PrintService, ServiceError, print_ability_manifest,
    print_status_state_key,
};
use crate::shm_camera::ShmCameraWriter;

pub use owo_ctl::{BackoffConfig, SessionExit, SyncCursor};

/// `owo-ctl` v2 protocol identifier.
pub const OWO_CTL_PROTOCOL: &str = PROTOCOL_NAME;

/// `owo-ctl` v2 wire protocol version.
pub const OWO_CTL_VERSION: &str = PROTOCOL_VERSION_STR;

/// Maximum control-plane frame payload size (`256 KiB`).
pub const MAX_FRAME_BYTES: usize = owo_ctl::MAX_FRAME_BYTES;

/// Maximum JSON nesting depth enforced before invoking `serde_json` (`64`).
pub const MAX_JSON_DEPTH: usize = owo_ctl::MAX_JSON_DEPTH;

/// Environment variable overriding the `owod` Unix socket path.
pub const ENV_OWO_CTL_SOCK: &str = "OWO_CTL_SOCK";

/// Canonical `stream.open` purpose identifier for live printer camera SHM streams.
pub const PRINT_CAMERA_STREAM_PURPOSE: &str = "print_camera";

/// Re-export of [`crate::service::MAX_CAMERA_SHM_STREAMS`] for existing daemon callers.
pub use crate::service::MAX_CAMERA_SHM_STREAMS;

const OWO_CTL_CAPABILITIES: [&str; 3] = ["commands", "events.emit", "state.publish"];
const MAX_ERROR_MESSAGE_BYTES: usize = 1_024;
const STREAM_FD_RECV_TIMEOUT: Duration = Duration::from_secs(2);
const FIRST_SESSION_CALL_ID: u64 = 5;

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);
static SHUTDOWN_PIPE_WR_FD: AtomicI32 = AtomicI32::new(-1);
static SHUTDOWN_SIGNALLED: AtomicBool = AtomicBool::new(false);
// Process-lifetime self-pipe ends so the async-signal handler never races a closed fd.
static SHUTDOWN_PIPE: OnceLock<(
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
)> = OnceLock::new();

/// Errors returned by the `owod` daemon transport and session loop.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("owo-ctl error: {0}")]
    Ctl(CtlError),
    #[error("security halted (will not retry): {0}")]
    SecurityHalted(CtlError),
    #[error("protocol error: {0}")]
    Protocol(String),
}

impl DaemonError {
    /// Returns `true` when this error is a terminal host-security violation (`SecurityHalted`).
    #[must_use]
    pub const fn is_security_halted(&self) -> bool {
        matches!(self, Self::SecurityHalted(_))
    }

    fn into_ctl_error(self) -> CtlError {
        match self {
            Self::Ctl(err) | Self::SecurityHalted(err) => err,
            Self::Io(err) => CtlError::io("daemon session io", err),
            Self::Json(err) => CtlError::InvalidFrame(err.to_string()),
            Self::Protocol(msg) => CtlError::InvalidFrame(msg),
        }
    }
}

impl From<CtlError> for DaemonError {
    fn from(err: CtlError) -> Self {
        if is_security_error(&err) {
            Self::SecurityHalted(err)
        } else {
            Self::Ctl(err)
        }
    }
}

/// Outcome of a best-effort one-shot `auth.perm_report` call over `owod.sock`
/// (used exclusively by CLI subcommands without a live daemon session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermReportDelivery {
    /// `owod` routed `auth.perm_report` to `owo-authd` and returned `ok: true`.
    Reported,
    /// `owod.sock` was offline, unreachable, refused peer auth, or timed out (non-fatal).
    SkippedOffline(String),
    /// `owod` or `auth` rejected the call (e.g., `owo-authd` offline or pre-`#447`).
    UnsupportedOrRejected(String),
}

/// Bounded watch latch delivering macOS Local Network permission transitions over the primary
/// [`PrintControlSession`] with automatic replay across `owod` reconnects.
#[derive(Debug, Clone)]
pub struct PermReportHandle {
    tx: Arc<watch::Sender<Option<LocalNetworkStatus>>>,
}

impl Default for PermReportHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl PermReportHandle {
    /// Creates an empty permission-report latch.
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(None);
        Self { tx: Arc::new(tx) }
    }

    /// Publishes the latest [`LocalNetworkStatus`] to the active primary session (waking it only
    /// when the status actually changed).
    pub fn report(&self, status: LocalNetworkStatus) {
        self.tx.send_if_modified(|slot| {
            if *slot == Some(status) {
                false
            } else {
                *slot = Some(status);
                true
            }
        });
    }

    /// Returns the most recently latched status, if any.
    #[must_use]
    pub fn latest(&self) -> Option<LocalNetworkStatus> {
        *self.tx.borrow()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<LocalNetworkStatus>> {
        self.tx.subscribe()
    }
}

/// Optional reconnect, timeout, peer-auth, permission-report, and shutdown controls for
/// [`connect_and_run`].
pub struct DaemonConnectOptions {
    /// Seeded jittered exponential-backoff configuration (`owo_ctl::BackoffConfig`).
    pub backoff: BackoffConfig,
    /// Connect + handshake timeout wired from `FleetConfig.daemon.connect_timeout_ms`.
    pub connect_timeout: Duration,
    /// Explicit peer-auth policy; `None` uses the build default.
    pub peer_auth: Option<PeerAuthPolicy>,
    /// Optional shutdown watch; `None` installs the process `SIGTERM`/`SIGINT` watcher.
    pub shutdown: Option<watch::Receiver<bool>>,
    /// Explicit permission-report handle shared with startup/printer tasks.
    pub perm_reports: Option<PermReportHandle>,
    /// Deterministic PRNG seed for [`ReconnectMachine`] jitter.
    pub reconnect_seed: u64,
}

impl Default for DaemonConnectOptions {
    fn default() -> Self {
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        Self {
            backoff: BackoffConfig::default(),
            connect_timeout: Duration::from_millis(DaemonConfig::default().connect_timeout_ms),
            peer_auth: None,
            shutdown: None,
            perm_reports: None,
            reconnect_seed: pid.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ seq,
        }
    }
}

/// Resolves the `owod.sock` path via `owo_ctl::transport`:
/// `--socket` (validated) -> `$OWO_CTL_SOCK` -> `$OWO_RUNTIME_DIR/owod.sock` ->
/// `${OWO_HOME}/global/run/owod.sock` -> `~/.owo/global/run/owod.sock` -> Darwin user temp dir.
/// Fails closed instead of falling back to world-writable `/tmp`.
pub fn resolve_socket_path(cli_socket: Option<&Path>) -> Result<PathBuf, DaemonError> {
    if let Some(p) = cli_socket {
        owo_ctl::transport::validate_socket_path(p)?;
        return Ok(p.to_path_buf());
    }
    Ok(owo_ctl::transport::resolve_socket_path()?)
}

/// Resolves the build-appropriate [`PeerAuthPolicy`] via `owo_ctl::resolve_current_build_peer_auth`:
/// same-UID + `LOCAL_PEERTOKEN` in debug/test builds, plus `Security.framework` Team-ID
/// verification in release builds (or when `OWO_ENFORCE_CODE_SIGNING=1`).
pub fn default_peer_auth_policy() -> Result<PeerAuthPolicy, DaemonError> {
    Ok(owo_ctl::resolve_current_build_peer_auth()?.peer_policy)
}

async fn default_peer_auth_policy_async() -> Result<PeerAuthPolicy, DaemonError> {
    tokio::task::spawn_blocking(default_peer_auth_policy)
        .await
        .map_err(|err| DaemonError::Protocol(format!("peer-auth policy task join error: {err}")))?
}

fn generate_instance_id(pid: u32) -> String {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{PRINT_SERVICE_ID}-{pid}-{ts_ms:x}-{seq}")
}

fn build_product_hello_params(pid: u32, version: &str, instance_id: String) -> HelloParams {
    let mut hello = HelloParams::product(
        PRINT_SERVICE_ID,
        version,
        &OWO_CTL_CAPABILITIES,
        &[FEATURE_SCM_RIGHTS],
    );
    hello.client.pid = pid.max(1);
    hello.client.instance_id = instance_id;
    hello
}

fn build_client_perm_hello_params(pid: u32, version: &str) -> HelloParams {
    let safe_pid = pid.max(1);
    HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: Some(PRINT_SERVICE_ID.to_owned()),
            version: version.to_owned(),
            pid: safe_pid,
            instance_id: format!("print-perm-{safe_pid}"),
        },
        capabilities: vec!["commands".to_owned()],
        features: Vec::new(),
        required_features: Vec::new(),
    }
}

fn build_product_register_params(pid: u32, version: &str) -> RegisterParams {
    let params = RegisterParams {
        service_id: PRINT_SERVICE_ID.to_owned(),
        version: version.to_owned(),
        pid: pid.max(1),
        host_id: None,
        capabilities: OWO_CTL_CAPABILITIES
            .iter()
            .map(|&cap| cap.to_owned())
            .collect(),
        abilities: print_ability_manifest(),
        extra: Map::new(),
    };
    if let Some(commit) = compiled_build_commit() {
        params.with_build_commit(commit)
    } else {
        params
    }
}

/// Best-effort one-shot `auth.perm_report` helper backed by [`TokioDaemonHost`].
///
/// Reserved exclusively for short-lived CLI subcommands (`onboard`, `--doctor`) that do not host
/// a live [`PrintControlSession`]. Always bounded by `clamp_preflight_timeout(timeout)` (`<= 3s`).
pub async fn report_perm_oneshot(
    socket_path: &Path,
    status: LocalNetworkStatus,
    timeout: Duration,
) -> PermReportDelivery {
    let bounded = clamp_preflight_timeout(timeout);
    let call_timeout_ms =
        u64::try_from(bounded.as_millis()).unwrap_or(PERM_REPORT_SERVICE_CALL_TIMEOUT_MS);

    let fut = async {
        let policy = match default_peer_auth_policy_async().await {
            Ok(p) => p,
            Err(err) => {
                return PermReportDelivery::SkippedOffline(format!(
                    "peer-auth policy unavailable for {}: {err}",
                    socket_path.display()
                ));
            }
        };
        let hello = build_client_perm_hello_params(std::process::id(), env!("CARGO_PKG_VERSION"));
        let mut host = match TokioDaemonHost::connect(
            socket_path,
            bounded,
            &policy,
            &hello,
            SyncCursor::new(),
        )
        .await
        {
            Ok(host) => host,
            Err(CtlError::Remote(obj)) => {
                return PermReportDelivery::UnsupportedOrRejected(format!(
                    "owod rejected hello: {}: {}",
                    obj.code, obj.message
                ));
            }
            Err(err) => {
                return PermReportDelivery::SkippedOffline(format!(
                    "unable to connect to {}: {err}",
                    socket_path.display()
                ));
            }
        };

        let call_params = build_auth_perm_report_service_call_params(status, call_timeout_ms);
        match host.call("service.call", call_params).await {
            Ok(_) => PermReportDelivery::Reported,
            Err(CtlError::Remote(obj)) => PermReportDelivery::UnsupportedOrRejected(format!(
                "auth.perm_report rejected or unavailable: {}: {}",
                obj.code, obj.message
            )),
            Err(err) => PermReportDelivery::SkippedOffline(format!(
                "auth.perm_report failed on {}: {err}",
                socket_path.display()
            )),
        }
    };

    match tokio::time::timeout(bounded, fut).await {
        Ok(delivery) => delivery,
        Err(_) => PermReportDelivery::SkippedOffline(format!(
            "timed out after {}ms talking to {}",
            bounded.as_millis(),
            socket_path.display()
        )),
    }
}

fn truncate_error_message(msg: &str) -> &str {
    if msg.is_empty() {
        return "error";
    }
    if msg.len() <= MAX_ERROR_MESSAGE_BYTES {
        return msg;
    }
    let mut end = MAX_ERROR_MESSAGE_BYTES;
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 { "error" } else { &msg[..end] }
}

fn service_error_to_code(err: &ServiceError) -> ErrorCode {
    match err {
        ServiceError::InvalidParams(_) => ErrorCode::InvalidParams,
        ServiceError::MethodNotFound(_) => ErrorCode::MethodNotFound,
        ServiceError::NotFound(_) => ErrorCode::Unavailable,
        ServiceError::PolicyDenied(_) => ErrorCode::PolicyDenied,
        ServiceError::Failed(_) => ErrorCode::InternalError,
    }
}

fn build_state_publish_envelope(
    key: String,
    payload: Map<String, Value>,
) -> Result<Envelope, DaemonError> {
    let params = StatePublishParams {
        service_id: PRINT_SERVICE_ID.to_owned(),
        key,
        summary_state: None,
        payload,
        host_id: None,
    };
    params.validate()?;
    let Value::Object(map) = serde_json::to_value(params)? else {
        return Err(DaemonError::Protocol(
            "state.publish params did not serialize to object".to_owned(),
        ));
    };
    Ok(Envelope::Notify {
        method: "state.publish".to_owned(),
        seq: None,
        ts_ms: None,
        params: map,
    })
}

type CoarsePrinterState = (String, Option<String>);

fn extract_coarse_state(payload: &Map<String, Value>) -> CoarsePrinterState {
    let state = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("offline")
        .to_owned();
    let print_error = payload
        .get("print_error")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    (state, print_error)
}

fn build_status_transition_event_envelope(
    device_id: &str,
    previous_state: &str,
    next_payload: &Map<String, Value>,
) -> Result<Envelope, DaemonError> {
    let mut event_payload = Map::new();
    event_payload.insert("device_id".to_owned(), Value::String(device_id.to_owned()));
    if let Some(name) = next_payload.get("device_name").cloned() {
        event_payload.insert("device_name".to_owned(), name);
    }
    event_payload.insert(
        "previous_state".to_owned(),
        Value::String(previous_state.to_owned()),
    );
    if let Some(state) = next_payload.get("state").cloned() {
        event_payload.insert("state".to_owned(), state);
    }
    if let Some(job) = next_payload.get("active_job").cloned() {
        event_payload.insert("active_job".to_owned(), job);
    }
    if let Some(err) = next_payload.get("print_error").cloned() {
        event_payload.insert("print_error".to_owned(), err);
    }
    if let Some(stale) = next_payload.get("telemetry_stale").cloned() {
        event_payload.insert("telemetry_stale".to_owned(), stale);
    }

    let params = EventEmitParams {
        topic: PRINT_STATUS_STATE_KEY.to_owned(),
        source_service: PRINT_SERVICE_ID.to_owned(),
        payload: event_payload,
        hub_epoch: None,
        seq: None,
        origin_host: None,
        hop_count: None,
    };
    params.validate()?;
    let Value::Object(map) = serde_json::to_value(params)? else {
        return Err(DaemonError::Protocol(
            "events.emit params did not serialize to object".to_owned(),
        ));
    };
    Ok(Envelope::Notify {
        method: "events.emit".to_owned(),
        seq: None,
        ts_ms: None,
        params: map,
    })
}

fn decode_stream_open_notify(params: Map<String, Value>) -> Result<StreamOpenNotify, DaemonError> {
    let notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))
        .map_err(|err| CtlError::InvalidParams(format!("malformed stream.open notify: {err}")))?;
    notify.validate()?;
    Ok(notify)
}

/// Matches `"print_camera"` and extracts an optional target printer ID from validated
/// `StreamOpenNotify.extra` (`printer_id` or `device_id`).
fn parse_print_camera_target(notify: &StreamOpenNotify) -> Option<Option<String>> {
    if notify.purpose.trim() != PRINT_CAMERA_STREAM_PURPOSE {
        return None;
    }
    let explicit = notify
        .extra
        .get("printer_id")
        .or_else(|| notify.extra.get("device_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(explicit)
}

async fn handle_inbound_stream_open(
    stream: &UnixStream,
    params: Map<String, Value>,
    service: &Arc<PrintService>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    let notify = decode_stream_open_notify(params.clone())?;
    let stream_id = notify.stream_id;
    let Some(expected_kind) = resolve_stream_fd_kind(&notify) else {
        return Ok(());
    };

    let target = if expected_kind == StreamFdKind::Shm {
        match parse_print_camera_target(&notify) {
            Some(printer_id) if service.has_printers() => {
                if service.can_accept_camera_stream(stream_id) {
                    Some(printer_id)
                } else {
                    eprintln!(
                        "owo-printd: rejecting stream.open stream_id={stream_id} (max {MAX_CAMERA_SHM_STREAMS} concurrent SHM camera streams reached)"
                    );
                    None
                }
            }
            _ => None,
        }
    } else {
        None
    };

    let Some(printer_id) = target else {
        let drain_res = tokio::select! {
            biased;
            () = wait_shutdown(shutdown) => return Ok(()),
            res = drain_unexpected_stream_open_async(stream, params, STREAM_FD_RECV_TIMEOUT) => res,
        };
        drain_res?;
        return Ok(());
    };

    let mut tag = [0u8; 4];
    let recv_res = tokio::select! {
        biased;
        () = wait_shutdown(shutdown) => return Ok(()),
        res = tokio::time::timeout(
            STREAM_FD_RECV_TIMEOUT,
            try_ctl_read_async(stream, |fd| {
                owo_ctl::stream::recv_stream_fd(fd, &mut tag, StreamFdKind::Shm)
            }),
        ) => res,
    };
    let (n, fd) = match recv_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return Err(err.into()),
        Err(_) => {
            return Err(DaemonError::Protocol(format!(
                "timed out waiting for SCM_RIGHTS FD on stream.open stream_id={stream_id}"
            )));
        }
    };

    if n != 4 {
        drop(fd);
        return Err(DaemonError::Protocol(format!(
            "expected 4-byte stream_id tag on stream.open stream_id={stream_id}, got {n} bytes"
        )));
    }
    if u32::from_be_bytes(tag) != stream_id {
        drop(fd);
        return Ok(());
    }

    let writer = match ShmCameraWriter::from_received_fd(fd) {
        Ok(w) => Arc::new(w),
        Err(err) => {
            eprintln!("owo-printd: rejecting invalid SHM FD for stream_id={stream_id}: {err}");
            return Ok(());
        }
    };

    let resolved = match service.resolve_camera_printer_id(printer_id.as_deref()) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("owo-printd: failed starting camera stream for stream_id={stream_id}: {err}");
            return Ok(());
        }
    };
    if let Err(err) = service.reserve_camera_shm_stream(stream_id, resolved, writer) {
        eprintln!("owo-printd: failed reserving camera stream for stream_id={stream_id}: {err}");
        return Ok(());
    }
    let service = Arc::clone(service);
    tokio::spawn(async move {
        if let Err(err) = service.start_reserved_camera_shm_stream(stream_id).await {
            eprintln!("owo-printd: failed starting camera stream for stream_id={stream_id}: {err}");
        }
    });
    Ok(())
}

async fn dispatch_service_call(
    service: &PrintService,
    id: u64,
    params: Map<String, Value>,
) -> Envelope {
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("");
    let arguments = params
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);

    match service.handle_call(action, &arguments).await {
        Ok(result) => Envelope::ResOk { id, result },
        Err(err) => {
            let msg = err.to_string();
            Envelope::ResErr {
                id,
                error: ErrorObject::new(service_error_to_code(&err), truncate_error_message(&msg)),
            }
        }
    }
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|&v| v).await;
}

async fn sleep_or_shutdown(delay: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown) => true,
        () = tokio::time::sleep(delay) => false,
    }
}

/// Consolidated non-blocking `owod` control-plane session for `owo-printd`.
pub struct PrintControlSession {
    host: TokioDaemonHost,
    service: Arc<PrintService>,
    perm_reports: PermReportHandle,
}

enum ConnectOutcome {
    Session(Box<PrintControlSession>),
    EarlyExit(SessionExit, SyncCursor),
}

impl PrintControlSession {
    /// Connects to `socket_path` with `connect_timeout` and `policy`, executes `hello` +
    /// cold-`launchd` re-verification + `service.register`, and returns a ready session.
    pub async fn connect(
        socket_path: &Path,
        connect_timeout: Duration,
        policy: &PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        cursor: SyncCursor,
    ) -> Result<Self, DaemonError> {
        match Self::connect_with_early_exit(
            socket_path,
            connect_timeout,
            policy,
            service,
            perm_reports,
            cursor,
        )
        .await?
        {
            ConnectOutcome::Session(session) => Ok(*session),
            ConnectOutcome::EarlyExit(exit, _) => Err(DaemonError::Protocol(format!(
                "owod ended session during handshake: {exit:?}"
            ))),
        }
    }

    async fn connect_with_early_exit(
        socket_path: &Path,
        connect_timeout: Duration,
        policy: &PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        cursor: SyncCursor,
    ) -> Result<ConnectOutcome, DaemonError> {
        let bounded_timeout = connect_timeout.max(Duration::from_millis(1));
        let pid = std::process::id();
        let version = env!("CARGO_PKG_VERSION");
        let hello = build_product_hello_params(pid, version, generate_instance_id(pid));
        let register = build_product_register_params(pid, version);

        let handshake = async {
            let mut host =
                TokioDaemonHost::connect(socket_path, bounded_timeout, policy, &hello, cursor)
                    .await?;
            match host.register(&register).await {
                Ok(_) => Ok(ConnectOutcome::Session(Box::new(Self {
                    host,
                    service,
                    perm_reports,
                }))),
                Err(CtlError::Stream {
                    code: ErrorCode::Unavailable,
                    ..
                }) => match host.next_event().await {
                    Ok(HostEvent::Exit(exit)) => {
                        Ok(ConnectOutcome::EarlyExit(exit, host.into_cursor()))
                    }
                    Ok(_) => Err(DaemonError::Protocol(
                        "service.register interrupted by hub unavailability".to_owned(),
                    )),
                    Err(err) => Err(err.into()),
                },
                Err(err) => Err(err.into()),
            }
        };

        tokio::time::timeout(bounded_timeout, handshake)
            .await
            .map_err(|_| {
                DaemonError::Ctl(CtlError::Timeout(format!(
                    "owod connect/handshake timed out after {}ms",
                    bounded_timeout.as_millis()
                )))
            })?
    }

    /// Executes `hello` + cold-`launchd` re-verification + `service.register` on an already
    /// connected Tokio [`UnixStream`] (used by unit/integration tests over `UnixStream::pair()`).
    pub async fn from_stream(
        stream: UnixStream,
        peer: VerifiedPeer,
        policy: &PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        cursor: SyncCursor,
    ) -> Result<Self, DaemonError> {
        let pid = std::process::id();
        let version = env!("CARGO_PKG_VERSION");
        let hello = build_product_hello_params(pid, version, generate_instance_id(pid));
        let register = build_product_register_params(pid, version);

        let mut host = TokioDaemonHost::from_stream(stream, peer, policy, &hello, cursor).await?;
        let _ = host.register(&register).await?;
        Ok(Self {
            host,
            service,
            perm_reports,
        })
    }

    /// Runs the active non-blocking control-plane loop until shutdown, `hub.draining`,
    /// `lifecycle.quit`, disconnect, or protocol error.
    pub async fn run(
        self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(SessionExit, SyncCursor), DaemonError> {
        let (mut stream, mut reader, mut cursor, max_frame_bytes) = self.host.into_parts();
        if *shutdown.borrow() {
            let _ = stream.shutdown().await;
            return Ok((SessionExit::Shutdown, cursor));
        }

        let service = self.service;

        // PrintService outlives a single owod session, so every loop exit stops all SHM cameras.
        struct CloseCameraStreamsOnSessionEnd<'a> {
            service: &'a PrintService,
        }
        impl Drop for CloseCameraStreamsOnSessionEnd<'_> {
            fn drop(&mut self) {
                self.service.close_all_camera_streams();
            }
        }
        let _close_cameras = CloseCameraStreamsOnSessionEnd {
            service: service.as_ref(),
        };

        // Subscribe to every configured printer's telemetry watch BEFORE building initial snapshots
        // so zero transitions are lost between initial publish and reactive fan-in.
        let mut telemetry_receivers = service.telemetry_receivers();
        for (_, rx) in &mut telemetry_receivers {
            let _ = rx.borrow_and_update();
        }

        let default_printer_id = service.default_printer_id().map(ToOwned::to_owned);
        let mut last_published: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        let mut last_coarse: BTreeMap<String, CoarsePrinterState> = BTreeMap::new();

        // Publish default `print.status` alias first (backward compatibility with `owo --state print print.status`).
        let default_payload = service.default_status_payload();
        let default_env =
            build_state_publish_envelope(PRINT_STATUS_STATE_KEY.to_owned(), default_payload)?;
        write_envelope_async(&mut stream, &default_env, max_frame_bytes).await?;

        // Publish per-printer `print.status.<device_id>` for EVERY configured printer.
        for (printer_id, _) in &telemetry_receivers {
            if let Some(payload) = service.status_payload_for_printer(printer_id) {
                let env = build_state_publish_envelope(
                    print_status_state_key(printer_id),
                    payload.clone(),
                )?;
                write_envelope_async(&mut stream, &env, max_frame_bytes).await?;
                last_coarse.insert(printer_id.clone(), extract_coarse_state(&payload));
                last_published.insert(printer_id.clone(), payload);
            }
        }

        // Fan in all printer telemetry watches into one coalescing dirty-set + Notify.
        let dirty_printers: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
        let dirty_notify = Arc::new(Notify::new());
        let mut telem_watchers: JoinSet<()> = JoinSet::new();
        for (printer_id, mut rx) in telemetry_receivers {
            let dirty = Arc::clone(&dirty_printers);
            let notify = Arc::clone(&dirty_notify);
            telem_watchers.spawn(async move {
                while rx.changed().await.is_ok() {
                    let _ = rx.borrow_and_update();
                    let mut guard = dirty.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.insert(printer_id.clone());
                    drop(guard);
                    notify.notify_one();
                }
            });
        }

        // Over-session `auth.perm_report` state: replay latest latched status on every new session.
        let mut perm_rx = self.perm_reports.subscribe();
        let mut next_odd_id = FIRST_SESSION_CALL_ID;
        let mut last_reported_ln: Option<LocalNetworkStatus> = None;
        let mut pending_perm_report: Option<(u64, LocalNetworkStatus)> = None;
        let initial_ln = *perm_rx.borrow_and_update();
        if let Some(status) = initial_ln {
            send_perm_report_over_session(
                &mut stream,
                max_frame_bytes,
                &mut next_odd_id,
                &mut pending_perm_report,
                status,
            )
            .await?;
        }

        // Bounded concurrent `service.call` execution pool (zero head-of-line blocking).
        let inflight_sem = Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS));
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Envelope>(MAX_INFLIGHT_REQUESTS);
        let mut inflight_tasks: JoinSet<()> = JoinSet::new();

        let exit = loop {
            tokio::select! {
                biased;
                () = wait_shutdown(shutdown) => {
                    let _ = stream.shutdown().await;
                    break SessionExit::Shutdown;
                }
                Some(reply) = outbound_rx.recv() => {
                    write_envelope_async(&mut stream, &reply, max_frame_bytes).await?;
                    while inflight_tasks.try_join_next().is_some() {}
                }
                Ok(()) = perm_rx.changed() => {
                    let next_ln = *perm_rx.borrow_and_update();
                    if pending_perm_report.is_none()
                        && let Some(status) = next_ln
                        && last_reported_ln != Some(status)
                    {
                        send_perm_report_over_session(
                            &mut stream,
                            max_frame_bytes,
                            &mut next_odd_id,
                            &mut pending_perm_report,
                            status,
                        )
                        .await?;
                    }
                }
                () = dirty_notify.notified() => {
                    let changed_ids: Vec<String> = {
                        let mut guard = dirty_printers
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        std::mem::take(&mut *guard).into_iter().collect()
                    };
                    for printer_id in changed_ids {
                        let Some(next_payload) = service.status_payload_for_printer(&printer_id) else {
                            continue;
                        };
                        if last_published.get(&printer_id) == Some(&next_payload) {
                            continue;
                        }
                        let per_device_env = build_state_publish_envelope(
                            print_status_state_key(&printer_id),
                            next_payload.clone(),
                        )?;
                        write_envelope_async(&mut stream, &per_device_env, max_frame_bytes).await?;

                        if default_printer_id.as_deref() == Some(printer_id.as_str()) {
                            let alias_env = build_state_publish_envelope(
                                PRINT_STATUS_STATE_KEY.to_owned(),
                                next_payload.clone(),
                            )?;
                            write_envelope_async(&mut stream, &alias_env, max_frame_bytes).await?;
                        }

                        let next_coarse = extract_coarse_state(&next_payload);
                        let prev_coarse = last_coarse.get(&printer_id);
                        if prev_coarse != Some(&next_coarse) {
                            let prev_state = prev_coarse
                                .map(|(state, _)| state.as_str())
                                .unwrap_or("offline");
                            let event_env = build_status_transition_event_envelope(
                                &printer_id,
                                prev_state,
                                &next_payload,
                            )?;
                            write_envelope_async(&mut stream, &event_env, max_frame_bytes).await?;
                            last_coarse.insert(printer_id.clone(), next_coarse);
                        }
                        last_published.insert(printer_id, next_payload);
                    }
                }
                env_res = reader.next_envelope(&mut stream) => {
                    let env = match env_res {
                        Ok(Some(env)) => env,
                        Ok(None) => break SessionExit::Disconnected,
                        Err(err) if err.is_peer_closed() => break SessionExit::Disconnected,
                        Err(err) => return Err(err.into()),
                    };
                    match env {
                        Envelope::Ping { ts_ms } => {
                            write_envelope_async(
                                &mut stream,
                                &Envelope::Pong { ts_ms },
                                max_frame_bytes,
                            )
                            .await?;
                        }
                        Envelope::Pong { .. } => {}
                        Envelope::Notify {
                            method,
                            seq,
                            params,
                            ..
                        } => {
                            let _sync = cursor.observe_notify(&method, seq, &params);
                            match method.as_str() {
                                "stream.open" => {
                                    handle_inbound_stream_open(&stream, params, &service, shutdown)
                                        .await?;
                                }
                                "stream.close" => {
                                    if let Some(stream_id) = params
                                        .get("stream_id")
                                        .and_then(Value::as_u64)
                                        .and_then(|v| u32::try_from(v).ok())
                                    {
                                        service.close_camera_stream(stream_id);
                                    }
                                }
                                "hub.draining" => {
                                    let reconnect_after_ms = parse_hub_draining_reconnect_ms(&params);
                                    break SessionExit::Draining { reconnect_after_ms };
                                }
                                "lifecycle.quit" => {
                                    let _ = stream.shutdown().await;
                                    break SessionExit::Shutdown;
                                }
                                _ => {}
                            }
                        }
                        Envelope::Req { id, method, params } => {
                            while inflight_tasks.try_join_next().is_some() {}
                            if method == "service.call" {
                                match Arc::clone(&inflight_sem).try_acquire_owned() {
                                    Ok(permit) => {
                                        let svc = Arc::clone(&service);
                                        let tx = outbound_tx.clone();
                                        inflight_tasks.spawn(async move {
                                            let _permit = permit;
                                            let reply = dispatch_service_call(&svc, id, params).await;
                                            let _ = tx.send(reply).await;
                                        });
                                    }
                                    Err(_) => {
                                        let busy = Envelope::ResErr {
                                            id,
                                            error: ErrorObject::new(
                                                ErrorCode::TooManyInflight,
                                                "too many in-flight print requests",
                                            ),
                                        };
                                        write_envelope_async(&mut stream, &busy, max_frame_bytes)
                                            .await?;
                                    }
                                }
                            } else {
                                let msg = format!("unsupported inbound method '{method}'");
                                let err_env = Envelope::ResErr {
                                    id,
                                    error: ErrorObject::new(
                                        ErrorCode::MethodNotFound,
                                        truncate_error_message(&msg),
                                    ),
                                };
                                write_envelope_async(&mut stream, &err_env, max_frame_bytes).await?;
                            }
                        }
                        Envelope::ResOk { id, .. } => {
                            if let Some((pending_id, sent_status)) = pending_perm_report
                                && pending_id == id
                            {
                                pending_perm_report = None;
                                last_reported_ln = Some(sent_status);
                                let latest_ln = *perm_rx.borrow();
                                if let Some(latest) = latest_ln
                                    && latest != sent_status
                                {
                                    send_perm_report_over_session(
                                        &mut stream,
                                        max_frame_bytes,
                                        &mut next_odd_id,
                                        &mut pending_perm_report,
                                        latest,
                                    )
                                    .await?;
                                }
                            }
                        }
                        Envelope::ResErr { id, .. } => {
                            if let Some((pending_id, sent_status)) = pending_perm_report
                                && pending_id == id
                            {
                                pending_perm_report = None;
                                let latest_ln = *perm_rx.borrow();
                                if let Some(latest) = latest_ln
                                    && latest != sent_status
                                {
                                    send_perm_report_over_session(
                                        &mut stream,
                                        max_frame_bytes,
                                        &mut next_odd_id,
                                        &mut pending_perm_report,
                                        latest,
                                    )
                                    .await?;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        };

        inflight_tasks.abort_all();
        telem_watchers.abort_all();
        service.close_all_camera_streams();
        Ok((exit, cursor))
    }
}

async fn send_perm_report_over_session(
    stream: &mut UnixStream,
    max_frame_bytes: usize,
    next_odd_id: &mut u64,
    pending_perm_report: &mut Option<(u64, LocalNetworkStatus)>,
    status: LocalNetworkStatus,
) -> Result<(), DaemonError> {
    let req_id = *next_odd_id;
    *next_odd_id = req_id
        .checked_add(2)
        .ok_or_else(|| DaemonError::Protocol("client request id overflow".to_owned()))?;
    let env = Envelope::Req {
        id: req_id,
        method: "service.call".to_owned(),
        params: build_auth_perm_report_service_call_params(
            status,
            PERM_REPORT_SERVICE_CALL_TIMEOUT_MS,
        ),
    };
    write_envelope_async(stream, &env, max_frame_bytes).await?;
    *pending_perm_report = Some((req_id, status));
    Ok(())
}

fn local_pair_peer() -> VerifiedPeer {
    // SAFETY: `geteuid`, `getegid`, and `getpid` are always safe POSIX queries.
    let (uid, gid, pid) = unsafe { (libc::geteuid(), libc::getegid(), libc::getpid()) };
    VerifiedPeer {
        euid: uid,
        egid: gid,
        pid,
        pidversion: 1,
        audit_token: [uid, uid, gid, uid, gid, pid as u32, 1, 1],
        code_signing: None,
        origin: CallerOrigin::LocalCli,
    }
}

/// Runs a single `owod` v2 session over an already-connected [`UnixStream`] until EOF,
/// `lifecycle.quit`, `hub.draining`, or error.
pub async fn run_daemon_session(
    stream: UnixStream,
    service: Arc<PrintService>,
) -> Result<(), DaemonError> {
    run_daemon_session_with_perm_reports(stream, service, PermReportHandle::new()).await
}

/// Runs a single `owod` v2 session over an already-connected [`UnixStream`] with an explicit
/// [`PermReportHandle`].
pub async fn run_daemon_session_with_perm_reports(
    stream: UnixStream,
    service: Arc<PrintService>,
    perm_reports: PermReportHandle,
) -> Result<(), DaemonError> {
    let (_tx, mut shutdown_rx) = watch::channel(false);
    let session = PrintControlSession::from_stream(
        stream,
        local_pair_peer(),
        &PeerAuthPolicy::default(),
        service,
        perm_reports,
        SyncCursor::new(),
    )
    .await?;
    let _ = session.run(&mut shutdown_rx).await?;
    Ok(())
}

/// Connects outbound-only to `socket_path` using [`ReconnectMachine`] + `EVFILT_VNODE` wake,
/// halting immediately (`DaemonError::SecurityHalted`, zero retry) on host-security violations
/// and exiting cleanly on duplicate registration `CONFLICT`.
async fn connect_and_run_inner(
    socket_path: &Path,
    service: Arc<PrintService>,
    options: DaemonConnectOptions,
    policy: PeerAuthPolicy,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    owo_ctl::transport::validate_socket_path(socket_path)?;
    let mut machine = ReconnectMachine::new(options.backoff, options.reconnect_seed);
    let mut cursor = SyncCursor::new();
    let perm_reports = options.perm_reports.unwrap_or_default();
    let connect_timeout = options.connect_timeout.max(Duration::from_millis(1));

    while !*shutdown.borrow() && !machine.is_security_halted() {
        machine.on_connect_start();
        let connect_outcome = tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => return Ok(()),
            res = PrintControlSession::connect_with_early_exit(
                socket_path,
                connect_timeout,
                &policy,
                Arc::clone(&service),
                perm_reports.clone(),
                cursor.clone(),
            ) => res,
        };

        let session = match connect_outcome {
            Ok(ConnectOutcome::Session(session)) => {
                machine.on_handshake_complete();
                session
            }
            Ok(ConnectOutcome::EarlyExit(exit, next_cursor)) => {
                cursor = next_cursor;
                match exit {
                    SessionExit::Shutdown => return Ok(()),
                    SessionExit::Draining { reconnect_after_ms } => {
                        let wait = Duration::from_millis(reconnect_after_ms)
                            .saturating_add(machine.next_wake_jitter().unwrap_or(Duration::ZERO));
                        if sleep_or_shutdown(wait, &mut shutdown).await {
                            return Ok(());
                        }
                        continue;
                    }
                    SessionExit::Disconnected => {
                        let delay = machine.on_failure();
                        if wait_backoff_or_dir_event_async(
                            &mut machine,
                            delay,
                            Some(socket_path),
                            &mut shutdown,
                        )
                        .await
                        {
                            return Ok(());
                        }
                        continue;
                    }
                    SessionExit::Error(err) => {
                        match classify_async_reconnect_error(&mut machine, &err) {
                            AsyncReconnectDisposition::SecurityHalted => {
                                return Err(DaemonError::SecurityHalted(err));
                            }
                            AsyncReconnectDisposition::ConflictCleanExit => return Ok(()),
                            AsyncReconnectDisposition::RetryAfter(delay) => {
                                if wait_backoff_or_dir_event_async(
                                    &mut machine,
                                    delay,
                                    Some(socket_path),
                                    &mut shutdown,
                                )
                                .await
                                {
                                    return Ok(());
                                }
                                continue;
                            }
                        }
                    }
                }
            }
            Err(err) => {
                let err_msg = err.to_string();
                let ctl_err = err.into_ctl_error();
                match classify_async_reconnect_error(&mut machine, &ctl_err) {
                    AsyncReconnectDisposition::SecurityHalted => {
                        eprintln!(
                            "owo-printd: security halt connecting to {}: {ctl_err}",
                            socket_path.display()
                        );
                        return Err(DaemonError::SecurityHalted(ctl_err));
                    }
                    AsyncReconnectDisposition::ConflictCleanExit => {
                        eprintln!(
                            "owo-printd: duplicate service registration conflict on {}; exiting cleanly ({ctl_err})",
                            socket_path.display()
                        );
                        return Ok(());
                    }
                    AsyncReconnectDisposition::RetryAfter(delay) => {
                        eprintln!(
                            "owo-printd: connect to {} failed ({err_msg}); retrying in {}ms",
                            socket_path.display(),
                            delay.as_millis()
                        );
                        if wait_backoff_or_dir_event_async(
                            &mut machine,
                            delay,
                            Some(socket_path),
                            &mut shutdown,
                        )
                        .await
                        {
                            return Ok(());
                        }
                        continue;
                    }
                }
            }
        };

        match session.run(&mut shutdown).await {
            Ok((SessionExit::Shutdown, _)) => return Ok(()),
            Ok((SessionExit::Draining { reconnect_after_ms }, next_cursor)) => {
                cursor = next_cursor;
                let wait = Duration::from_millis(reconnect_after_ms)
                    .saturating_add(machine.next_wake_jitter().unwrap_or(Duration::ZERO));
                if sleep_or_shutdown(wait, &mut shutdown).await {
                    return Ok(());
                }
            }
            Ok((SessionExit::Disconnected, next_cursor)) => {
                cursor = next_cursor;
                let delay = machine.on_failure();
                if wait_backoff_or_dir_event_async(
                    &mut machine,
                    delay,
                    Some(socket_path),
                    &mut shutdown,
                )
                .await
                {
                    return Ok(());
                }
            }
            Ok((SessionExit::Error(err), next_cursor)) => {
                cursor = next_cursor;
                match classify_async_reconnect_error(&mut machine, &err) {
                    AsyncReconnectDisposition::SecurityHalted => {
                        return Err(DaemonError::SecurityHalted(err));
                    }
                    AsyncReconnectDisposition::ConflictCleanExit => return Ok(()),
                    AsyncReconnectDisposition::RetryAfter(delay) => {
                        if wait_backoff_or_dir_event_async(
                            &mut machine,
                            delay,
                            Some(socket_path),
                            &mut shutdown,
                        )
                        .await
                        {
                            return Ok(());
                        }
                    }
                }
            }
            Err(err) => {
                let err_msg = err.to_string();
                let ctl_err = err.into_ctl_error();
                match classify_async_reconnect_error(&mut machine, &ctl_err) {
                    AsyncReconnectDisposition::SecurityHalted => {
                        eprintln!(
                            "owo-printd: security halt during owod session on {}: {ctl_err}",
                            socket_path.display()
                        );
                        return Err(DaemonError::SecurityHalted(ctl_err));
                    }
                    AsyncReconnectDisposition::ConflictCleanExit => {
                        eprintln!(
                            "owo-printd: duplicate service registration conflict on {}; exiting cleanly ({ctl_err})",
                            socket_path.display()
                        );
                        return Ok(());
                    }
                    AsyncReconnectDisposition::RetryAfter(delay) => {
                        eprintln!(
                            "owo-printd: owod session ended ({err_msg}); reconnecting in {}ms",
                            delay.as_millis()
                        );
                        if wait_backoff_or_dir_event_async(
                            &mut machine,
                            delay,
                            Some(socket_path),
                            &mut shutdown,
                        )
                        .await
                        {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(target_os = "macos")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: macOS libc exports `__error` returning thread-local errno storage.
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: POSIX/Linux libc exports `__errno_location` returning thread-local errno storage.
    unsafe { libc::__errno_location() }
}

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    // SAFETY: preserving thread-local errno across async-signal-safe `libc::write`.
    let saved_errno = unsafe { *errno_ptr() };
    SHUTDOWN_SIGNALLED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_PIPE_WR_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = [1u8];
        // SAFETY: `libc::write` is POSIX async-signal-safe; `fd` is a process-lifetime non-blocking
        // local socket write end stored in `SHUTDOWN_PIPE`.
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
    // SAFETY: restoring thread-local errno before returning from signal handler.
    unsafe {
        *errno_ptr() = saved_errno;
    }
}

struct ShutdownSignalGuard {
    watcher_task: tokio::task::JoinHandle<()>,
}

impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        self.watcher_task.abort();
    }
}

// shortcut: uses raw libc::sigaction + self-pipe because Cargo.toml keeps tokio's "signal" feature off;
// upgrade to tokio::signal::unix when Cargo.toml enables tokio's "signal" feature.
fn install_shutdown_signal_watcher() -> io::Result<(ShutdownSignalGuard, watch::Receiver<bool>)> {
    let (read_ref, write_ref) = match SHUTDOWN_PIPE.get() {
        Some(pair) => pair,
        None => {
            let (read_std, write_std) = std::os::unix::net::UnixStream::pair()?;
            read_std.set_nonblocking(true)?;
            write_std.set_nonblocking(true)?;
            SHUTDOWN_PIPE.get_or_init(|| (read_std, write_std))
        }
    };
    // Clone & register with Tokio BEFORE publishing the fd or installing signal handlers.
    let mut read_async = UnixStream::from_std(read_ref.try_clone()?)?;

    SHUTDOWN_PIPE_WR_FD.store(write_ref.as_raw_fd(), Ordering::Release);

    // SAFETY: `handle_shutdown_signal` is an `extern "C"` function that performs only
    // async-signal-safe atomic stores, errno save/restore, and a non-blocking `libc::write`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        let mut prev_term: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_shutdown_signal as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut sa.sa_mask);
        if libc::sigaction(libc::SIGTERM, &raw const sa, &raw mut prev_term) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut()) != 0 {
            let err = io::Error::last_os_error();
            let _ = libc::sigaction(libc::SIGTERM, &raw const prev_term, std::ptr::null_mut());
            return Err(err);
        }
    }

    let already_signalled = SHUTDOWN_SIGNALLED.load(Ordering::SeqCst);
    let (shutdown_tx, shutdown_rx) = watch::channel(already_signalled);

    let watcher_task = tokio::spawn(async move {
        let mut buf = [0u8; 16];
        loop {
            match read_async.read(&mut buf).await {
                Ok(n) if n > 0 => {
                    let _ = shutdown_tx.send(true);
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(_) | Err(_) => break,
            }
        }
    });

    Ok((ShutdownSignalGuard { watcher_task }, shutdown_rx))
}

/// Connects outbound-only to `socket_path` over `AF_UNIX`, reconnects via [`ReconnectMachine`],
/// and exits cleanly on `SIGTERM`/`SIGINT` unless `options.shutdown` is supplied.
pub async fn connect_and_run(
    socket_path: &Path,
    service: Arc<PrintService>,
    mut options: DaemonConnectOptions,
) -> Result<(), DaemonError> {
    let (_guard, shutdown_rx) = match options.shutdown.take() {
        Some(rx) => (None, rx),
        None => {
            let (guard, rx) = install_shutdown_signal_watcher()?;
            (Some(guard), rx)
        }
    };
    let policy = match options.peer_auth.take() {
        Some(policy) => policy,
        None => default_peer_auth_policy_async().await?,
    };
    connect_and_run_inner(socket_path, service, options, policy, shutdown_rx).await
}

/// Convenience helper for reading a single `u32 BE` JSON frame in integration tests.
pub async fn read_json_frame(stream: &mut UnixStream) -> Result<Option<Value>, DaemonError> {
    Ok(AsyncFrameReader::new().next_frame(stream).await?)
}

/// Convenience helper for writing a single `u32 BE` JSON frame in integration tests.
pub async fn write_json_frame(stream: &mut UnixStream, value: &Value) -> Result<(), DaemonError> {
    Ok(owo_ctl::tokio_host::write_json_frame_async(stream, value, MAX_FRAME_BYTES).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ModelLibrary;
    use owo_ctl::peer::PeerCodeSigningIdentity;
    use owo_ctl::reconnect::{WAKE_JITTER_MAX_MS, WAKE_JITTER_MIN_MS};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    fn valid_hello_ok(hub_epoch: u64) -> Map<String, Value> {
        json!({
            "protocol": PROTOCOL_NAME,
            "negotiated_protocol_version": PROTOCOL_VERSION_STR,
            "server_protocol_version": PROTOCOL_VERSION_STR,
            "server_min_protocol_version": PROTOCOL_VERSION_STR,
            "daemon_version": "2.0.0",
            "session_id": "ses_0123456789abcdef",
            "max_frame_bytes": MAX_FRAME_BYTES,
            "ping_interval_ms": 0,
            "idle_timeout_ms": 45000,
            "capabilities": [],
            "snapshot": { "config_rev": 1 },
            "features": [],
            "client_id": "cli-print-test",
            "hub_epoch": hub_epoch
        })
        .as_object()
        .cloned()
        .unwrap_or_default()
    }

    fn valid_register_ok() -> Map<String, Value> {
        json!({
            "registered": true,
            "service_id": PRINT_SERVICE_ID,
            "registry_rev": 1
        })
        .as_object()
        .cloned()
        .unwrap_or_default()
    }

    #[test]
    fn typed_hello_and_register_params_validate_against_owo_ctl_v2()
    -> Result<(), Box<dyn std::error::Error>> {
        let hello = build_product_hello_params(4242, "2.0.0", "print-4242-1".to_owned());
        hello.validate()?;
        let hello_json = serde_json::to_value(&hello)?;
        assert_eq!(hello_json["protocol"], json!("owo-ctl"));
        assert_eq!(hello_json["protocol_version"], json!("2.0.0"));
        assert_eq!(hello_json["min_protocol_version"], json!("2.0.0"));
        assert_eq!(hello_json["max_frame_bytes"], json!(MAX_FRAME_BYTES));
        assert_eq!(hello_json["role"], json!("product"));
        assert_eq!(hello_json["client"]["service_id"], json!(PRINT_SERVICE_ID));
        assert_eq!(hello_json["client"]["pid"], json!(4242));
        assert_eq!(hello_json["client"]["instance_id"], json!("print-4242-1"));
        assert_eq!(hello_json["features"], json!(["scm_rights"]));
        assert_eq!(
            hello_json["capabilities"],
            json!(["commands", "events.emit", "state.publish"])
        );

        let reg = build_product_register_params(4242, "2.0.0");
        reg.validate()?;
        let reg_json = serde_json::to_value(&reg)?;
        assert_eq!(reg_json["service_id"], json!(PRINT_SERVICE_ID));
        assert_eq!(reg_json["pid"], json!(4242));
        assert_eq!(
            reg_json["abilities"]["surfaces"][0]["surface"],
            json!("print")
        );
        assert_eq!(reg_json["abilities"]["surfaces"][0]["path"], json!("view"));
        Ok(())
    }

    #[test]
    fn truncate_error_message_bounds_utf8_safely() {
        assert_eq!(truncate_error_message(""), "error");
        let long = "é".repeat(600);
        let truncated = truncate_error_message(&long);
        assert!(truncated.len() <= MAX_ERROR_MESSAGE_BYTES);
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[test]
    fn resolve_socket_path_rejects_traversal_and_never_falls_back_to_tmp() {
        assert!(resolve_socket_path(Some(Path::new("/var/run/../tmp/owod.sock"))).is_err());
        assert!(resolve_socket_path(Some(Path::new(""))).is_err());
        let missing =
            owo_ctl::transport::resolve_socket_path_with_home(None, None, None, None, None);
        assert!(missing.is_err());
    }

    #[test]
    fn default_connect_options_wire_daemon_config_timeout_ms() {
        let opts = DaemonConnectOptions::default();
        assert_eq!(
            opts.connect_timeout,
            Duration::from_millis(DaemonConfig::default().connect_timeout_ms)
        );
        assert_eq!(opts.connect_timeout, Duration::from_millis(3_000));
    }

    #[test]
    fn stream_open_notify_extracts_extra_device_id_and_printer_id() -> Result<(), DaemonError> {
        let mut params = Map::new();
        params.insert("stream_id".into(), json!(7));
        params.insert("purpose".into(), json!("print_camera"));
        params.insert("transport".into(), json!("shm"));
        params.insert("fd_kind".into(), json!("shm"));
        params.insert("device_id".into(), json!("h2c-studio"));

        let notify = decode_stream_open_notify(params)?;
        assert_eq!(resolve_stream_fd_kind(&notify), Some(StreamFdKind::Shm));
        assert_eq!(
            parse_print_camera_target(&notify),
            Some(Some("h2c-studio".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn cold_launchd_reverification_delegates_fail_closed_to_owo_ctl() -> Result<(), DaemonError> {
        let launchd_peer = VerifiedPeer {
            euid: 0,
            egid: 0,
            pid: 1,
            pidversion: 1,
            audit_token: [0, 0, 0, 0, 0, 1, 0, 1],
            code_signing: None,
            origin: CallerOrigin::LocalCli,
        };
        let signed_user_peer = VerifiedPeer {
            euid: 501,
            egid: 20,
            pid: 4242,
            pidversion: 1,
            audit_token: [0, 501, 20, 0, 0, 4242, 0, 1],
            code_signing: Some(PeerCodeSigningIdentity {
                signing_identifier: Some("dev.owo.owod".into()),
                team_identifier: Some("TEAM123456".into()),
                is_adhoc: false,
                is_valid: true,
            }),
            origin: CallerOrigin::LocalCli,
        };
        let strict_policy = PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: Some("TEAM123456".into()),
            ..PeerAuthPolicy::default()
        };

        let still_launchd = owo_ctl::tokio_host::reverify_post_hello_peer(
            &launchd_peer,
            &strict_policy,
            |_| Ok(launchd_peer.clone()),
        )
        .map_err(DaemonError::from);
        assert!(matches!(still_launchd, Err(DaemonError::SecurityHalted(_))));

        let ok = owo_ctl::tokio_host::reverify_post_hello_peer(
            &launchd_peer,
            &strict_policy,
            |_| Ok(signed_user_peer.clone()),
        )?;
        assert_eq!(ok.pid, 4242);
        Ok(())
    }

    #[tokio::test]
    async fn connect_and_run_exits_cleanly_during_backoff() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = std::env::temp_dir().join(format!("owo-printd-backoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let missing_sock = dir.join("missing-owod.sock");
        let models = ModelLibrary::open(dir.join("models"))?;
        let svc = Arc::new(PrintService::new(models));

        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn({
            let sock = missing_sock.clone();
            async move {
                connect_and_run(
                    &sock,
                    svc,
                    DaemonConnectOptions {
                        backoff: BackoffConfig {
                            initial_ms: 5_000,
                            max_ms: 10_000,
                            jitter_pct: 0,
                        },
                        shutdown: Some(rx),
                        ..DaemonConnectOptions::default()
                    },
                )
                .await
            }
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(false);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!handle.is_finished());

        let _ = tx.send(true);
        tokio::time::timeout(Duration::from_secs(1), handle).await???;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Tier 3 virtual-clock simulation verifying `hub.draining.reconnect_after_ms`,
    /// configured `connect_timeout`, jittered exponential backoff, and terminal `SecurityHalted`
    /// without real wall-clock sleeps.
    #[tokio::test(start_paused = true)]
    async fn sim_virtual_clock_draining_connect_timeout_backoff_and_security_halt()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = PathBuf::from(format!("/tmp/opd-sim-clk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let sock = dir.join("owod.sock");
        let listener = UnixListener::bind(&sock)?;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;

        let models = ModelLibrary::open(dir.join("models"))?;
        let svc = Arc::new(PrintService::new(models));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let wall_start = std::time::Instant::now();
        let sock_clone = sock.clone();
        let daemon_task = tokio::spawn(async move {
            connect_and_run(
                &sock_clone,
                svc,
                DaemonConnectOptions {
                    backoff: BackoffConfig {
                        initial_ms: 400,
                        max_ms: 2_000,
                        jitter_pct: 25,
                    },
                    connect_timeout: Duration::from_millis(350),
                    shutdown: Some(shutdown_rx),
                    reconnect_seed: 0x0062_0620,
                    ..DaemonConnectOptions::default()
                },
            )
            .await
        });

        let mut accept_times: Vec<tokio::time::Instant> = Vec::new();

        // 1. Session 1: accept, handshake, then send `hub.draining` with `reconnect_after_ms = 2500`.
        {
            let (mut conn, _) = listener.accept().await?;
            let hello = read_json_frame(&mut conn).await?.ok_or("missing hello 1")?;
            write_json_frame(
                &mut conn,
                &json!({ "type": "res", "id": hello["id"], "ok": true, "result": valid_hello_ok(1) }),
            )
            .await?;
            let reg = read_json_frame(&mut conn).await?.ok_or("missing reg 1")?;
            write_json_frame(
                &mut conn,
                &json!({ "type": "res", "id": reg["id"], "ok": true, "result": valid_register_ok() }),
            )
            .await?;
            let _pub1 = read_json_frame(&mut conn).await?.ok_or("missing pub 1")?;
            accept_times.push(tokio::time::Instant::now());
            write_json_frame(
                &mut conn,
                &json!({
                    "type": "notify",
                    "method": "hub.draining",
                    "params": { "reconnect_after_ms": 2_500 }
                }),
            )
            .await?;
            drop(conn);
        }

        // 2. Session 2: must reconnect after `2500ms + wake_jitter(50..=300ms)` (NOT failure backoff).
        //    Stall the handshake silently so configured `connect_timeout` (350ms) fires!
        let _stalled_conn = {
            let (mut conn, _) = listener.accept().await?;
            accept_times.push(tokio::time::Instant::now());
            let _hello = read_json_frame(&mut conn).await?.ok_or("missing hello 2")?;
            // Intentionally never reply to hello -> triggers connect_timeout (350ms) + attempt-1 jittered backoff (300..=500ms).
            conn
        };

        // 3. Session 3: arrives after connect_timeout (350ms) + jittered backoff (300..=500ms).
        //    Reject with UNAUTHORIZED -> must halt immediately with SecurityHalted (zero retry).
        {
            let (mut conn, _) = listener.accept().await?;
            accept_times.push(tokio::time::Instant::now());
            let hello = read_json_frame(&mut conn).await?.ok_or("missing hello 3")?;
            write_json_frame(
                &mut conn,
                &json!({
                    "type": "res",
                    "id": hello["id"],
                    "ok": false,
                    "error": { "code": "UNAUTHORIZED", "message": "peer denied" }
                }),
            )
            .await?;
        }

        let final_res = daemon_task.await?;
        assert!(
            final_res.as_ref().is_err_and(DaemonError::is_security_halted),
            "UNAUTHORIZED must terminate with SecurityHalted, got {final_res:?}"
        );

        let drain_delta = accept_times[1].duration_since(accept_times[0]);
        assert!(
            drain_delta >= Duration::from_millis(2_500 + WAKE_JITTER_MIN_MS)
                && drain_delta <= Duration::from_millis(2_500 + WAKE_JITTER_MAX_MS + 100),
            "hub.draining wait should be 2550..=2800ms on virtual clock, got {drain_delta:?}"
        );

        let timeout_plus_backoff = accept_times[2].duration_since(accept_times[1]);
        assert!(
            timeout_plus_backoff >= Duration::from_millis(350 + 300)
                && timeout_plus_backoff <= Duration::from_millis(350 + 500 + 100),
            "connect_timeout (350ms) + jittered backoff (300..=500ms) expected ~650..850ms, got {timeout_plus_backoff:?}"
        );

        assert!(
            wall_start.elapsed() < Duration::from_secs(1),
            "virtual clock simulation must run without real sleeps (took {:?})",
            wall_start.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
