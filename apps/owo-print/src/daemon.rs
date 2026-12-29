// SPDX-License-Identifier: Apache-2.0

//! Consolidated `owod` v2 control-plane module (`PrintControlSession`, `PermReportHandle`,
//! `report_perm_oneshot`, and `connect_and_run`) backed by `owo_ctl::tokio_host::TokioDaemonHost`
//! and `owo_ctl::ReconnectMachine`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::client::{SyncCursor, SyncStep};
use owo_ctl::clock::{Clock, UptimeClock};
use owo_ctl::error::{CtlError, ErrorCode, ErrorObject};
use owo_ctl::model::{
    Envelope, EventEmitParams, EventSubscribeParams, FEATURE_SCM_RIGHTS, HelloParams, PeerRole,
    RegisterParams, RegisterResult, StatePublishParams, compiled_build_commit,
};
use owo_ctl::operate::{
    ConfigApplyTracker, ForwardedServiceCall, IdempotencyDecision, IdempotencyReservation,
    IdempotencyTable,
};
use owo_ctl::peer::{CallerOrigin, PeerAuthPolicy, VerifiedPeer};
use owo_ctl::reconnect::{
    ReconnectMachine, SessionExit, parse_hub_draining_reconnect_ms,
};
use owo_ctl::stream::StreamFdKind;
use owo_ctl::tokio_host::{
    AsyncFrameReader, AsyncReconnectDisposition, TokioDaemonHost, classify_async_reconnect_error,
    drain_unexpected_stream_open_async, resolve_stream_fd_kind, try_ctl_read_async,
    wait_backoff_or_dir_event_async, write_envelope_async,
};
use owo_ctl::{MAX_INFLIGHT_REQUESTS, StreamOpenNotify, is_security_error};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::core::config::DaemonConfig;
use crate::core::domain::{MAX_TELEMETRY_AGE, PrinterTelemetry};
use crate::core::local_network::{
    LocalNetworkStatus, PERM_REPORT_SERVICE_CALL_TIMEOUT_MS,
    build_auth_perm_report_service_call_params, clamp_preflight_timeout,
};
use crate::service::{
    PRINT_SERVICE_ID, PRINT_STATUS_STATE_KEY, PrintService, build_print_view_state_payload,
    print_ability_manifest, print_status_state_key,
};
use crate::shm_camera::ShmCameraWriter;

pub use owo_ctl::BackoffConfig;

/// Maximum control-plane frame payload size (`256 KiB`).
pub const MAX_FRAME_BYTES: usize = owo_ctl::MAX_FRAME_BYTES;

/// Canonical `stream.open` purpose identifier for live printer camera SHM streams.
pub const PRINT_CAMERA_STREAM_PURPOSE: &str = "print_camera";

/// Re-export of [`crate::service::MAX_CAMERA_SHM_STREAMS`] for daemon camera tests.
pub use crate::service::MAX_CAMERA_SHM_STREAMS;

/// Capabilities advertised by `owo-printd` in `hello` and `service.register`.
const OWO_CTL_CAPABILITIES: [&str; 3] = ["commands", "events.emit", "state.publish"];
/// Upper byte bound for error message text embedded in `ResErr` envelopes.
const MAX_ERROR_MESSAGE_BYTES: usize = 1_024;
/// Bound for receiving or draining an inbound `stream.open` `SCM_RIGHTS` FD.
const STREAM_FD_RECV_TIMEOUT: Duration = Duration::from_secs(2);
/// First client-initiated odd request ID allocated after `hello` (`1`) completes.
const REGISTER_REQUEST_ID: u64 = 3;
/// Maximum in-session retry attempts for `auth.perm_report` when `owo-authd` returns `UNAVAILABLE`.
const MAX_PERM_REPORT_UNAVAILABLE_RETRIES: u8 = 3;
/// Delay between bounded in-session `auth.perm_report` retries when `owo-authd` is starting up.
const PERM_REPORT_RETRY_DELAY: Duration = Duration::from_secs(1);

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

    /// Maps any [`DaemonError`] into a [`CtlError`] for unified reconnect classification.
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
    tx: watch::Sender<Option<LocalNetworkStatus>>,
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
        Self { tx }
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

    fn subscribe(&self) -> watch::Receiver<Option<LocalNetworkStatus>> {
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
    let mut hello = HelloParams::product(PRINT_SERVICE_ID, version, &["commands"], &[]);
    hello.role = PeerRole::Client;
    hello.client.pid = safe_pid;
    hello.client.instance_id = format!("print-perm-{safe_pid}");
    hello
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

/// Builds a validated `state.publish` notification envelope for `service_id = "print"`.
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

/// Coarse printer state tuple that triggers `events.emit` when changed:
/// `(state, print_error, telemetry_stale)`.
type CoarsePrinterState = (String, Option<String>, Option<bool>);

/// Extracts the coarse printer state tuple from a `print.status` payload map.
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
    let telemetry_stale = payload.get("telemetry_stale").and_then(Value::as_bool);
    (state, print_error, telemetry_stale)
}

/// Builds a validated `events.emit` notification envelope on topic `print.status` when a
/// printer's coarse state, fault code, or freshness flag changes.
fn build_status_transition_event_envelope(
    device_id: &str,
    previous_state: &str,
    next_payload: &Map<String, Value>,
) -> Result<Envelope, DaemonError> {
    let mut event_payload = Map::new();
    event_payload.insert("device_id".to_owned(), Value::String(device_id.to_owned()));
    event_payload.insert(
        "previous_state".to_owned(),
        Value::String(previous_state.to_owned()),
    );
    for key in [
        "device_name",
        "state",
        "active_job",
        "print_error",
        "telemetry_stale",
    ] {
        if let Some(val) = next_payload.get(key) {
            event_payload.insert(key.to_owned(), val.clone());
        }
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

/// Parses an inbound `service.call` payload, tolerating unit-test frames that omit `service_id`
/// or prefix `action` with `"print."` while validating real `owod` frames strictly.
fn parse_print_service_call(mut params: Map<String, Value>) -> Result<ForwardedServiceCall, CtlError> {
    if !params.contains_key("service_id") {
        params.insert(
            "service_id".to_owned(),
            Value::String(PRINT_SERVICE_ID.to_owned()),
        );
    }
    if let Some(Value::String(raw_action)) = params.get("action")
        && let Some(stripped) = raw_action.strip_prefix("print.")
    {
        params.insert("action".to_owned(), Value::String(stripped.to_owned()));
    }
    let call = ForwardedServiceCall::from_params_map(params)?;
    if call.service_id != PRINT_SERVICE_ID {
        return Err(CtlError::InvalidParams(format!(
            "unexpected service_id '{}' routed to '{PRINT_SERVICE_ID}'",
            call.service_id
        )));
    }
    Ok(call)
}

/// Dispatches one inbound `service.call` request against [`PrintService`] with owner-side
/// `idempotency_key` deduplication and frames either `ResOk` or a canonical `ResErr`.
async fn dispatch_service_call(
    service: &PrintService,
    idempotency: &Arc<Mutex<IdempotencyTable>>,
    id: u64,
    params: Map<String, Value>,
) -> Envelope {
    let call = match parse_print_service_call(params) {
        Ok(c) => c,
        Err(err) => {
            return Envelope::ResErr {
                id,
                error: err.to_error_object(),
            };
        }
    };
    let clock = UptimeClock::new();
    let now_ms = clock.now_ms();
    let token: Option<IdempotencyReservation> = if let Some(key) = call.idempotency_key.as_deref() {
        let mut guard = idempotency.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.begin(
            &call.caller_identity(),
            &call.action,
            key,
            &call.arguments,
            now_ms,
        ) {
            IdempotencyDecision::Execute(tok) => Some(tok),
            IdempotencyDecision::ReplayOk(cached) => return Envelope::ResOk { id, result: cached },
            IdempotencyDecision::ReplayErr(err_obj)
            | IdempotencyDecision::Conflict(err_obj)
            | IdempotencyDecision::InFlight(err_obj) => {
                return Envelope::ResErr { id, error: err_obj };
            }
        }
    } else {
        None
    };

    let mut abort_guard = owo_ctl::IdempotencyAbortGuard::new(Arc::clone(idempotency), token);

    let outcome = service.handle_call(&call.action, &call.arguments).await;
    let done_ms = clock.now_ms();
    match outcome {
        Ok(result) => {
            abort_guard.complete_ok(result.clone(), done_ms);
            Envelope::ResOk { id, result }
        }
        Err(err) => {
            let msg = err.to_string();
            let err_obj = ErrorObject::new(err.error_code(), truncate_error_message(&msg));
            abort_guard.complete_err(err_obj.clone(), done_ms);
            Envelope::ResErr { id, error: err_obj }
        }
    }
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|&v| v).await;
}

async fn wait_optional_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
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

/// Computes the Tokio deadline when a fresh telemetry snapshot crosses [`MAX_TELEMETRY_AGE`],
/// returning `None` when offline or already stale so idle sessions arm zero timers.
fn freshness_deadline_for(telemetry: Option<&PrinterTelemetry>) -> Option<tokio::time::Instant> {
    let age = telemetry?.age()?;
    if age > MAX_TELEMETRY_AGE {
        return None;
    }
    let remaining = MAX_TELEMETRY_AGE
        .saturating_sub(age)
        .saturating_add(Duration::from_millis(1));
    Some(tokio::time::Instant::now() + remaining)
}

/// Converts peer-closed transport write errors into `Ok(true)` so callers treat write-side
/// disconnects identically to read EOF while preserving `SyncCursor`.
fn write_result_or_disconnected(res: Result<(), CtlError>) -> Result<bool, DaemonError> {
    match res {
        Ok(()) => Ok(false),
        Err(err) if err.is_peer_closed() => Ok(true),
        Err(err) => Err(err.into()),
    }
}

/// Reaps completed in-flight `service.call` tasks without blocking and logs any task panic.
fn reap_finished_tasks(tasks: &mut JoinSet<()>) {
    while let Some(res) = tasks.try_join_next() {
        if let Err(err) = res
            && err.is_panic()
        {
            eprintln!("owo-printd: in-flight service.call task panicked: {err}");
        }
    }
}

/// Drop guard ensuring any spawned `service.call` task that unwinds unexpectedly still sends a
/// typed `INTERNAL_ERROR` reply instead of hanging the `owod` caller.
struct PanicReplyGuard {
    id: u64,
    tx: Option<mpsc::Sender<Envelope>>,
}

impl PanicReplyGuard {
    fn new(id: u64, tx: mpsc::Sender<Envelope>) -> Self {
        Self { id, tx: Some(tx) }
    }

    fn disarm(&mut self) {
        self.tx = None;
    }
}

impl Drop for PanicReplyGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take()
            && std::thread::panicking()
        {
            let _ = tx.try_send(Envelope::ResErr {
                id: self.id,
                error: ErrorObject::new(
                    ErrorCode::InternalError,
                    "print request handler terminated unexpectedly",
                ),
            });
        }
    }
}

/// Consolidated non-blocking `owod` control-plane session for `owo-printd`.
pub struct PrintControlSession {
    stream: UnixStream,
    reader: AsyncFrameReader,
    max_frame_bytes: usize,
    next_odd_id: u64,
    pending_inbound: VecDeque<Envelope>,
    service: Arc<PrintService>,
    perm_reports: PermReportHandle,
    idempotency: Arc<Mutex<IdempotencyTable>>,
    initial_config_rev: u64,
    config_tracker: ConfigApplyTracker,
    pending_config_sub_id: Option<u64>,
    pending_config_get_id: Option<u64>,
}

/// Outcome of connecting and completing `hello` + `service.register` on a control session.
enum HandshakeOutcome {
    /// Handshake completed and the session is ready to enter its main control loop.
    Ready(Box<PrintControlSession>),
    /// The hub signaled disconnect, `hub.draining`, or `lifecycle.quit` during registration.
    EarlyExit(SessionExit),
}

/// Sends `service.register` (`id = 3`) directly over the post-`hello` stream, buffering any
/// interleaved inbound `Req`/`Notify` frames so none are dropped and returning `EarlyExit`
/// immediately if `hub.draining` or `lifecycle.quit` arrives mid-registration.
async fn register_over_stream(
    stream: &mut UnixStream,
    reader: &mut AsyncFrameReader,
    cursor: &mut SyncCursor,
    max_frame_bytes: usize,
    register: &RegisterParams,
) -> Result<Result<VecDeque<Envelope>, SessionExit>, DaemonError> {
    register.validate()?;
    let Value::Object(reg_map) = serde_json::to_value(register)? else {
        return Err(DaemonError::Protocol(
            "register params did not serialize to object".to_owned(),
        ));
    };
    let req = Envelope::Req {
        id: REGISTER_REQUEST_ID,
        method: "service.register".to_owned(),
        params: reg_map,
    };
    if write_result_or_disconnected(write_envelope_async(stream, &req, max_frame_bytes).await)? {
        return Ok(Err(SessionExit::Disconnected));
    }

    let mut pending_inbound = VecDeque::new();
    loop {
        let env = match reader.next_envelope(stream).await {
            Ok(Some(env)) => env,
            Ok(None) => return Ok(Err(SessionExit::Disconnected)),
            Err(err) if err.is_peer_closed() => return Ok(Err(SessionExit::Disconnected)),
            Err(err) => return Err(err.into()),
        };
        match env {
            Envelope::ResOk {
                id: REGISTER_REQUEST_ID,
                result,
            } => {
                let _parsed: RegisterResult = serde_json::from_value(Value::Object(result))
                    .map_err(|err| {
                        DaemonError::Ctl(CtlError::InvalidFrame(format!(
                            "invalid register result: {err}"
                        )))
                    })?;
                return Ok(Ok(pending_inbound));
            }
            Envelope::ResErr {
                id: REGISTER_REQUEST_ID,
                error,
            } => return Err(CtlError::Remote(error).into()),
            Envelope::Ping { ts_ms } => {
                if write_result_or_disconnected(
                    write_envelope_async(stream, &Envelope::Pong { ts_ms }, max_frame_bytes).await,
                )? {
                    return Ok(Err(SessionExit::Disconnected));
                }
            }
            Envelope::Pong { .. } => {}
            Envelope::Notify {
                ref method,
                ref params,
                ..
            } if method == "hub.draining" => {
                return Ok(Err(SessionExit::Draining {
                    reconnect_after_ms: parse_hub_draining_reconnect_ms(params),
                }));
            }
            Envelope::Notify { ref method, .. } if method == "lifecycle.quit" => {
                return Ok(Err(SessionExit::Shutdown));
            }
            Envelope::Notify {
                ref method,
                params,
                ..
            } if method == "stream.open" => {
                drain_unexpected_stream_open_async(stream, params, STREAM_FD_RECV_TIMEOUT).await?;
            }
            Envelope::Notify {
                method,
                seq,
                ts_ms,
                params,
            } => {
                let _ = cursor.observe_notify(&method, seq, &params);
                pending_inbound.push_back(Envelope::Notify {
                    method,
                    seq,
                    ts_ms,
                    params,
                });
            }
            req @ Envelope::Req {
                id: incoming_id, ..
            } => {
                if pending_inbound.len() < MAX_INFLIGHT_REQUESTS {
                    pending_inbound.push_back(req);
                } else {
                    let busy = Envelope::ResErr {
                        id: incoming_id,
                        error: ErrorObject::new(
                            ErrorCode::TooManyInflight,
                            "daemon inbound request queue full",
                        ),
                    };
                    if write_result_or_disconnected(
                        write_envelope_async(stream, &busy, max_frame_bytes).await,
                    )? {
                        return Ok(Err(SessionExit::Disconnected));
                    }
                }
            }
            other => pending_inbound.push_back(other),
        }
    }
}

impl PrintControlSession {
    async fn finish_handshake_from_host(
        host: TokioDaemonHost,
        register: &RegisterParams,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        idempotency: Arc<Mutex<IdempotencyTable>>,
        cursor: &mut SyncCursor,
    ) -> Result<HandshakeOutcome, DaemonError> {
        let initial_config_rev = host.hello().snapshot.config_rev;
        let (mut stream, mut reader, next_cursor, max_frame_bytes) = host.into_parts();
        *cursor = next_cursor;
        match register_over_stream(&mut stream, &mut reader, cursor, max_frame_bytes, register)
            .await?
        {
            Ok(pending_inbound) => Ok(HandshakeOutcome::Ready(Box::new(Self {
                stream,
                reader,
                max_frame_bytes,
                next_odd_id: REGISTER_REQUEST_ID + 2,
                pending_inbound,
                service,
                perm_reports,
                idempotency,
                initial_config_rev,
                config_tracker: ConfigApplyTracker::new(),
                pending_config_sub_id: None,
                pending_config_get_id: None,
            }))),
            Err(exit) => Ok(HandshakeOutcome::EarlyExit(exit)),
        }
    }

    async fn connect_attempt(
        socket_path: &Path,
        connect_timeout: Duration,
        policy: &PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        idempotency: Arc<Mutex<IdempotencyTable>>,
        cursor: &mut SyncCursor,
    ) -> Result<HandshakeOutcome, DaemonError> {
        let bounded_timeout = connect_timeout.max(Duration::from_millis(1));
        let pid = std::process::id();
        let version = env!("CARGO_PKG_VERSION");
        let hello = build_product_hello_params(pid, version, generate_instance_id(pid));
        let register = build_product_register_params(pid, version);

        let handshake = async {
            let host = TokioDaemonHost::connect(
                socket_path,
                bounded_timeout,
                policy,
                &hello,
                cursor.clone(),
            )
            .await?;
            Self::finish_handshake_from_host(
                host,
                &register,
                service,
                perm_reports,
                idempotency,
                cursor,
            )
            .await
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
        cursor: &mut SyncCursor,
    ) -> Result<Self, DaemonError> {
        match Self::from_stream_attempt(stream, peer, policy, service, perm_reports, cursor).await?
        {
            HandshakeOutcome::Ready(session) => Ok(*session),
            HandshakeOutcome::EarlyExit(exit) => Err(DaemonError::Protocol(format!(
                "owod ended session during handshake: {exit:?}"
            ))),
        }
    }

    async fn from_stream_attempt(
        stream: UnixStream,
        peer: VerifiedPeer,
        policy: &PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        cursor: &mut SyncCursor,
    ) -> Result<HandshakeOutcome, DaemonError> {
        let pid = std::process::id();
        let version = env!("CARGO_PKG_VERSION");
        let hello = build_product_hello_params(pid, version, generate_instance_id(pid));
        let register = build_product_register_params(pid, version);

        let host =
            TokioDaemonHost::from_stream(stream, peer, policy, &hello, cursor.clone()).await?;
        Self::finish_handshake_from_host(
            host,
            &register,
            service,
            perm_reports,
            Arc::new(Mutex::new(IdempotencyTable::default())),
            cursor,
        )
        .await
    }

    /// Runs the active non-blocking control-plane loop until shutdown, `hub.draining`,
    /// `lifecycle.quit`, disconnect, or protocol error.
    pub async fn run(
        mut self,
        cursor: &mut SyncCursor,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<SessionExit, DaemonError> {
        if *shutdown.borrow() {
            let _ = self.stream.shutdown().await;
            return Ok(SessionExit::Shutdown);
        }

        // PrintService outlives a single owod session, so every loop exit stops all SHM cameras.
        struct CloseCameraStreamsOnSessionEnd {
            service: Arc<PrintService>,
        }
        impl Drop for CloseCameraStreamsOnSessionEnd {
            fn drop(&mut self) {
                self.service.close_all_camera_streams();
            }
        }
        let _close_cameras = CloseCameraStreamsOnSessionEnd {
            service: Arc::clone(&self.service),
        };

        // Snapshot every configured printer's telemetry ONCE before the first `.await` so
        // `print.status` and `print.status.<default_id>` are guaranteed identical on startup.
        let mut telemetry_entries = self.service.telemetry_receivers();
        let mut initial_snapshots: Vec<(String, Map<String, Value>, Option<PrinterTelemetry>)> =
            Vec::with_capacity(telemetry_entries.len());
        for (printer_id, printer_name, rx) in &mut telemetry_entries {
            let telemetry = rx.borrow_and_update().clone();
            let payload =
                build_print_view_state_payload(printer_id, printer_name, telemetry.as_ref());
            initial_snapshots.push((printer_id.clone(), payload, telemetry));
        }

        let mut publisher = PublishTracker::new(
            initial_snapshots.first().map(|(id, _, _)| id.clone()),
        );

        // Publish default `print.status` alias first (reusing initial_snapshots[0] when present).
        let default_payload = initial_snapshots
            .first()
            .map(|(_, payload, _)| payload.clone())
            .unwrap_or_else(|| build_print_view_state_payload("default", "Printer", None));
        let default_env =
            build_state_publish_envelope(PRINT_STATUS_STATE_KEY.to_owned(), default_payload)?;
        if write_result_or_disconnected(
            write_envelope_async(&mut self.stream, &default_env, self.max_frame_bytes).await,
        )? {
            return Ok(SessionExit::Disconnected);
        }

        // Publish per-printer `print.status.<device_id>` for EVERY configured printer.
        for (printer_id, payload, telemetry) in initial_snapshots {
            let env = build_state_publish_envelope(
                print_status_state_key(&printer_id),
                payload.clone(),
            )?;
            if write_result_or_disconnected(
                write_envelope_async(&mut self.stream, &env, self.max_frame_bytes).await,
            )? {
                return Ok(SessionExit::Disconnected);
            }
            publisher.record_initial(printer_id, payload, telemetry.as_ref());
        }

        // Publish `print.applied_config` and subscribe to `config.changed` asynchronously via
        // cursor so config drift and transition gaps are observable without blocking startup.
        if self.publish_applied_config_rev(self.initial_config_rev).await? {
            return Ok(SessionExit::Disconnected);
        }
        if self.send_config_subscribe(cursor).await? {
            return Ok(SessionExit::Disconnected);
        }

        // Fan in all printer telemetry watches into one coalescing dirty-set + Notify.
        let dirty_printers: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
        let dirty_notify = Arc::new(Notify::new());
        let mut telem_watchers: JoinSet<()> = JoinSet::new();
        for (printer_id, _, mut rx) in telemetry_entries {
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
        let mut perm = PermReportSessionState::new(self.perm_reports.subscribe());
        if let Some(status) = perm.latest_status()
            && perm
                .send(
                    &mut self.stream,
                    self.max_frame_bytes,
                    &mut self.next_odd_id,
                    status,
                )
                .await?
        {
            telem_watchers.abort_all();
            while telem_watchers.join_next().await.is_some() {}
            return Ok(SessionExit::Disconnected);
        }

        // Bounded concurrent `service.call` execution pool (zero head-of-line blocking).
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Envelope>(MAX_INFLIGHT_REQUESTS);
        let mut inflight = InflightDispatch::new(outbound_tx);

        // Drain any inbound frames interleaved during `service.register` before entering `select!`.
        let mut early_exit: Option<SessionExit> = None;
        while let Some(env) = self.pending_inbound.pop_front() {
            if let Some(exit) = self
                .handle_inbound_envelope(env, cursor, shutdown, &mut inflight, &mut perm)
                .await?
            {
                early_exit = Some(exit);
                break;
            }
        }

        let exit = if let Some(exit) = early_exit {
            exit
        } else {
            loop {
                let next_stale_deadline = publisher.next_freshness_deadline();
                let perm_retry_deadline = perm.retry_deadline;
                tokio::select! {
                    biased;
                    () = wait_shutdown(shutdown) => {
                        let _ = self.stream.shutdown().await;
                        break SessionExit::Shutdown;
                    }
                    Some(reply) = outbound_rx.recv() => {
                        if write_service_reply_or_disconnected(
                            &mut self.stream,
                            &reply,
                            self.max_frame_bytes,
                        )
                        .await?
                        {
                            break SessionExit::Disconnected;
                        }
                        reap_finished_tasks(&mut inflight.tasks);
                    }
                    Ok(()) = perm.rx.changed() => {
                        perm.clear_retry();
                        if perm
                            .send_latest_if_needed(
                                &mut self.stream,
                                self.max_frame_bytes,
                                &mut self.next_odd_id,
                            )
                            .await?
                        {
                            break SessionExit::Disconnected;
                        }
                    }
                    () = wait_optional_deadline(perm_retry_deadline) => {
                        perm.retry_deadline = None;
                        if perm
                            .send_latest_if_needed(
                                &mut self.stream,
                                self.max_frame_bytes,
                                &mut self.next_odd_id,
                            )
                            .await?
                        {
                            break SessionExit::Disconnected;
                        }
                    }
                    () = dirty_notify.notified() => {
                        let changed_ids: Vec<String> = {
                            let mut guard = dirty_printers
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            std::mem::take(&mut *guard).into_iter().collect()
                        };
                        if publisher
                            .publish_changed(
                                &changed_ids,
                                &self.service,
                                &mut self.stream,
                                self.max_frame_bytes,
                            )
                            .await?
                        {
                            break SessionExit::Disconnected;
                        }
                    }
                    () = wait_optional_deadline(next_stale_deadline) => {
                        let expired_ids = publisher.take_expired(tokio::time::Instant::now());
                        if publisher
                            .publish_changed(
                                &expired_ids,
                                &self.service,
                                &mut self.stream,
                                self.max_frame_bytes,
                            )
                            .await?
                        {
                            break SessionExit::Disconnected;
                        }
                    }
                    env_res = self.reader.next_envelope(&mut self.stream) => {
                        let env = match env_res {
                            Ok(Some(env)) => env,
                            Ok(None) => break SessionExit::Disconnected,
                            Err(err) if err.is_peer_closed() => break SessionExit::Disconnected,
                            Err(err) => return Err(err.into()),
                        };
                        if let Some(exit) = self
                            .handle_inbound_envelope(env, cursor, shutdown, &mut inflight, &mut perm)
                            .await?
                        {
                            break exit;
                        }
                    }
                }
            }
        };

        inflight.tasks.abort_all();
        telem_watchers.abort_all();
        // Join aborted tasks before returning so RAII guards (such as `StartJobReservation`)
        // drop deterministically prior to any reconnect.
        while inflight.tasks.join_next().await.is_some() {}
        while telem_watchers.join_next().await.is_some() {}
        Ok(exit)
    }

    async fn handle_inbound_envelope(
        &mut self,
        env: Envelope,
        cursor: &mut SyncCursor,
        shutdown: &mut watch::Receiver<bool>,
        inflight: &mut InflightDispatch,
        perm: &mut PermReportSessionState,
    ) -> Result<Option<SessionExit>, DaemonError> {
        match env {
            Envelope::Ping { ts_ms } => {
                if write_result_or_disconnected(
                    write_envelope_async(
                        &mut self.stream,
                        &Envelope::Pong { ts_ms },
                        self.max_frame_bytes,
                    )
                    .await,
                )? {
                    return Ok(Some(SessionExit::Disconnected));
                }
            }
            Envelope::Pong { .. } => {}
            Envelope::Notify {
                method,
                seq,
                params,
                ..
            } => {
                let sync = cursor.observe_notify(&method, seq, &params);
                if matches!(sync, SyncStep::Stale)
                    && !matches!(method.as_str(), "stream.open" | "hub.draining" | "lifecycle.quit")
                {
                    return Ok(None);
                }
                if matches!(sync, SyncStep::ResyncRequired)
                    && method != "stream.open"
                    && self.send_config_get().await?
                {
                    return Ok(Some(SessionExit::Disconnected));
                }
                if let Some(payload) = owo_ctl::extract_config_changed_payload(&method, &params) {
                    if let Some(rev) = payload.get("config_rev").and_then(Value::as_u64)
                        && self.publish_unrelated_config_rev_if_clean(rev).await?
                    {
                        return Ok(Some(SessionExit::Disconnected));
                    }
                    return Ok(None);
                }
                match method.as_str() {
                    "stream.open" => {
                        handle_inbound_stream_open(&self.stream, params, &self.service, shutdown)
                            .await?;
                    }
                    "stream.close" => {
                        if let Some(stream_id) = params
                            .get("stream_id")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok())
                        {
                            self.service.close_camera_stream(stream_id);
                        }
                    }
                    "hub.draining" => {
                        return Ok(Some(SessionExit::Draining {
                            reconnect_after_ms: parse_hub_draining_reconnect_ms(&params),
                        }));
                    }
                    "lifecycle.quit" => {
                        let _ = self.stream.shutdown().await;
                        return Ok(Some(SessionExit::Shutdown));
                    }
                    _ => {}
                }
            }
            Envelope::Req { id, method, params } => {
                reap_finished_tasks(&mut inflight.tasks);
                if method == "service.call" {
                    match Arc::clone(&inflight.sem).try_acquire_owned() {
                        Ok(permit) => {
                            let svc = Arc::clone(&self.service);
                            let idem = Arc::clone(&self.idempotency);
                            let tx = inflight.outbound_tx.clone();
                            inflight.tasks.spawn(async move {
                                let _permit = permit;
                                let mut panic_guard = PanicReplyGuard::new(id, tx.clone());
                                let reply = dispatch_service_call(&svc, &idem, id, params).await;
                                panic_guard.disarm();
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
                            if write_result_or_disconnected(
                                write_envelope_async(&mut self.stream, &busy, self.max_frame_bytes)
                                    .await,
                            )? {
                                return Ok(Some(SessionExit::Disconnected));
                            }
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
                    if write_result_or_disconnected(
                        write_envelope_async(&mut self.stream, &err_env, self.max_frame_bytes)
                            .await,
                    )? {
                        return Ok(Some(SessionExit::Disconnected));
                    }
                }
            }
            resp @ (Envelope::ResOk { .. } | Envelope::ResErr { .. }) => {
                let (id, res_opt, err_opt) = match resp {
                    Envelope::ResOk { id, result } => (id, Some(result), None),
                    Envelope::ResErr { id, error } => (id, None, Some(error)),
                    _ => return Ok(None),
                };
                if self.pending_config_sub_id == Some(id) {
                    self.pending_config_sub_id = None;
                    if let Some(ref res) = res_opt {
                        let resync_req = res
                            .get("resync_required")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let epoch = res.get("hub_epoch").and_then(Value::as_u64);
                        let seq = res.get("seq").and_then(Value::as_u64);
                        if resync_req {
                            if self.send_config_get().await? {
                                return Ok(Some(SessionExit::Disconnected));
                            }
                        } else {
                            if let Some(replayed) =
                                res.get("replayed_events").and_then(Value::as_array)
                            {
                                let max_replayed_rev = replayed
                                    .iter()
                                    .filter(|ev| {
                                        ev.get("topic").and_then(Value::as_str)
                                            == Some("config.changed")
                                    })
                                    .filter_map(|ev| {
                                        ev.get("payload")
                                            .and_then(|p| p.get("config_rev"))
                                            .and_then(Value::as_u64)
                                    })
                                    .max();
                                if let Some(rev) = max_replayed_rev
                                    && self.publish_unrelated_config_rev_if_clean(rev).await?
                                {
                                    return Ok(Some(SessionExit::Disconnected));
                                }
                            }
                            cursor.observe_snapshot(epoch.or_else(|| cursor.hub_epoch()), seq);
                        }
                    }
                    return Ok(None);
                }
                if self.pending_config_get_id == Some(id) {
                    self.pending_config_get_id = None;
                    if let Some(err) = err_opt {
                        let _ = self.config_tracker.record_apply_error(None, &err.message);
                        if self.publish_config_tracker_state().await? {
                            return Ok(Some(SessionExit::Disconnected));
                        }
                        return Ok(None);
                    }
                    cursor.clear_resync();
                    if let Some(rev) = res_opt
                        .as_ref()
                        .and_then(|r| r.get("config_rev"))
                        .and_then(Value::as_u64)
                        && self.publish_applied_config_rev(rev).await?
                    {
                        return Ok(Some(SessionExit::Disconnected));
                    }
                    return Ok(None);
                }
                if perm
                    .handle_response(
                        id,
                        err_opt,
                        &mut self.stream,
                        self.max_frame_bytes,
                        &mut self.next_odd_id,
                    )
                    .await?
                {
                    return Ok(Some(SessionExit::Disconnected));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    async fn publish_config_tracker_state(&mut self) -> Result<bool, DaemonError> {
        let pub_params = self.config_tracker.state_publish_params(PRINT_SERVICE_ID)?;
        let Value::Object(map) = serde_json::to_value(pub_params)? else {
            return Err(DaemonError::Protocol(
                "state.publish params did not serialize to object".to_owned(),
            ));
        };
        let env = Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params: map,
        };
        write_result_or_disconnected(
            write_envelope_async(&mut self.stream, &env, self.max_frame_bytes).await,
        )
    }

    async fn publish_applied_config_rev(&mut self, rev: u64) -> Result<bool, DaemonError> {
        let _ = self.config_tracker.record_applied(rev);
        self.publish_config_tracker_state().await
    }

    async fn publish_unrelated_config_rev_if_clean(
        &mut self,
        rev: u64,
    ) -> Result<bool, DaemonError> {
        if self.config_tracker.record_unrelated_rev_if_clean(rev).is_some() {
            return self.publish_config_tracker_state().await;
        }
        Ok(false)
    }

    async fn send_config_subscribe(&mut self, cursor: &SyncCursor) -> Result<bool, DaemonError> {
        let req_id = self.next_odd_id;
        self.next_odd_id = req_id.saturating_add(2);
        let active_epoch = cursor.hub_epoch();
        let since_seq = cursor.since_seq_for_epoch(active_epoch);
        let sub = EventSubscribeParams {
            topics: vec!["config.changed".to_owned()],
            hub_epoch: since_seq.and(active_epoch),
            since_seq,
            extra: Map::new(),
        };
        let Value::Object(map) = serde_json::to_value(sub)? else {
            return Err(DaemonError::Protocol(
                "events.subscribe params did not serialize to object".to_owned(),
            ));
        };
        let env = Envelope::Req {
            id: req_id,
            method: "events.subscribe".to_owned(),
            params: map,
        };
        if write_result_or_disconnected(
            write_envelope_async(&mut self.stream, &env, self.max_frame_bytes).await,
        )? {
            return Ok(true);
        }
        self.pending_config_sub_id = Some(req_id);
        Ok(false)
    }

    async fn send_config_get(&mut self) -> Result<bool, DaemonError> {
        if self.pending_config_get_id.is_some() {
            return Ok(false);
        }
        let req_id = self.next_odd_id;
        self.next_odd_id = req_id.saturating_add(2);
        let env = Envelope::Req {
            id: req_id,
            method: "config.get".to_owned(),
            params: Map::new(),
        };
        if write_result_or_disconnected(
            write_envelope_async(&mut self.stream, &env, self.max_frame_bytes).await,
        )? {
            return Ok(true);
        }
        self.pending_config_get_id = Some(req_id);
        Ok(false)
    }
}

/// Per-session state-publish deduplication, coarse-transition event tracking, and telemetry
/// freshness deadlines (armed only while fresh telemetry exists, keeping idle CPU at zero).
struct PublishTracker {
    default_printer_id: Option<String>,
    last_published: BTreeMap<String, Map<String, Value>>,
    last_coarse: BTreeMap<String, CoarsePrinterState>,
    freshness_deadlines: BTreeMap<String, tokio::time::Instant>,
}

impl PublishTracker {
    fn new(default_printer_id: Option<String>) -> Self {
        Self {
            default_printer_id,
            last_published: BTreeMap::new(),
            last_coarse: BTreeMap::new(),
            freshness_deadlines: BTreeMap::new(),
        }
    }

    fn record_initial(
        &mut self,
        printer_id: String,
        payload: Map<String, Value>,
        telemetry: Option<&PrinterTelemetry>,
    ) {
        if let Some(deadline) = freshness_deadline_for(telemetry) {
            self.freshness_deadlines.insert(printer_id.clone(), deadline);
        }
        self.last_coarse
            .insert(printer_id.clone(), extract_coarse_state(&payload));
        self.last_published.insert(printer_id, payload);
    }

    fn next_freshness_deadline(&self) -> Option<tokio::time::Instant> {
        self.freshness_deadlines.values().copied().min()
    }

    fn take_expired(&mut self, now: tokio::time::Instant) -> Vec<String> {
        let expired: Vec<String> = self
            .freshness_deadlines
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            self.freshness_deadlines.remove(id);
        }
        expired
    }

    async fn publish_changed(
        &mut self,
        printer_ids: &[String],
        service: &PrintService,
        stream: &mut UnixStream,
        max_frame_bytes: usize,
    ) -> Result<bool, DaemonError> {
        for printer_id in printer_ids {
            let Some((next_payload, telemetry)) = service.status_snapshot_for_printer(printer_id)
            else {
                continue;
            };
            match freshness_deadline_for(telemetry.as_ref()) {
                Some(deadline) => {
                    self.freshness_deadlines.insert(printer_id.clone(), deadline);
                }
                None => {
                    self.freshness_deadlines.remove(printer_id);
                }
            }
            if self.last_published.get(printer_id) == Some(&next_payload) {
                continue;
            }
            let per_device_env = build_state_publish_envelope(
                print_status_state_key(printer_id),
                next_payload.clone(),
            )?;
            if write_result_or_disconnected(
                write_envelope_async(stream, &per_device_env, max_frame_bytes).await,
            )? {
                return Ok(true);
            }

            if self.default_printer_id.as_deref() == Some(printer_id.as_str()) {
                let alias_env = build_state_publish_envelope(
                    PRINT_STATUS_STATE_KEY.to_owned(),
                    next_payload.clone(),
                )?;
                if write_result_or_disconnected(
                    write_envelope_async(stream, &alias_env, max_frame_bytes).await,
                )? {
                    return Ok(true);
                }
            }

            let next_coarse = extract_coarse_state(&next_payload);
            let prev_coarse = self.last_coarse.get(printer_id);
            if prev_coarse != Some(&next_coarse) {
                let prev_state = prev_coarse
                    .map(|(state, _, _)| state.as_str())
                    .unwrap_or("offline");
                let event_env =
                    build_status_transition_event_envelope(printer_id, prev_state, &next_payload)?;
                if write_result_or_disconnected(
                    write_envelope_async(stream, &event_env, max_frame_bytes).await,
                )? {
                    return Ok(true);
                }
                self.last_coarse.insert(printer_id.clone(), next_coarse);
            }
            self.last_published.insert(printer_id.clone(), next_payload);
        }
        Ok(false)
    }
}

/// Bounded in-flight `service.call` concurrency state owned by a single [`PrintControlSession`].
struct InflightDispatch {
    sem: Arc<Semaphore>,
    outbound_tx: mpsc::Sender<Envelope>,
    tasks: JoinSet<()>,
}

impl InflightDispatch {
    fn new(outbound_tx: mpsc::Sender<Envelope>) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS)),
            outbound_tx,
            tasks: JoinSet::new(),
        }
    }
}

/// Per-session `auth.perm_report` tracking, coalescing, and bounded `UNAVAILABLE` retry state.
struct PermReportSessionState {
    rx: watch::Receiver<Option<LocalNetworkStatus>>,
    last_reported: Option<LocalNetworkStatus>,
    pending: Option<(u64, LocalNetworkStatus)>,
    retry_count: u8,
    retry_deadline: Option<tokio::time::Instant>,
}

impl PermReportSessionState {
    fn new(rx: watch::Receiver<Option<LocalNetworkStatus>>) -> Self {
        Self {
            rx,
            last_reported: None,
            pending: None,
            retry_count: 0,
            retry_deadline: None,
        }
    }

    fn latest_status(&mut self) -> Option<LocalNetworkStatus> {
        *self.rx.borrow_and_update()
    }

    fn clear_retry(&mut self) {
        self.retry_count = 0;
        self.retry_deadline = None;
    }

    async fn send(
        &mut self,
        stream: &mut UnixStream,
        max_frame_bytes: usize,
        next_odd_id: &mut u64,
        status: LocalNetworkStatus,
    ) -> Result<bool, DaemonError> {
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
        if write_result_or_disconnected(write_envelope_async(stream, &env, max_frame_bytes).await)?
        {
            return Ok(true);
        }
        self.pending = Some((req_id, status));
        Ok(false)
    }

    async fn send_latest_if_needed(
        &mut self,
        stream: &mut UnixStream,
        max_frame_bytes: usize,
        next_odd_id: &mut u64,
    ) -> Result<bool, DaemonError> {
        let latest = self.latest_status();
        if self.pending.is_none()
            && let Some(status) = latest
            && self.last_reported != Some(status)
        {
            return self.send(stream, max_frame_bytes, next_odd_id, status).await;
        }
        Ok(false)
    }

    async fn handle_response(
        &mut self,
        id: u64,
        err_opt: Option<ErrorObject>,
        stream: &mut UnixStream,
        max_frame_bytes: usize,
        next_odd_id: &mut u64,
    ) -> Result<bool, DaemonError> {
        let Some((pending_id, sent_status)) = self.pending else {
            return Ok(false);
        };
        if pending_id != id {
            return Ok(false);
        }
        self.pending = None;
        match err_opt {
            None => {
                self.last_reported = Some(sent_status);
                self.clear_retry();
            }
            Some(err) => {
                eprintln!(
                    "owo-printd: auth.perm_report failed ({}: {})",
                    err.code, err.message
                );
                if err.code == ErrorCode::Unavailable
                    && self.retry_count < MAX_PERM_REPORT_UNAVAILABLE_RETRIES
                {
                    self.retry_count = self.retry_count.saturating_add(1);
                    self.retry_deadline =
                        Some(tokio::time::Instant::now() + PERM_REPORT_RETRY_DELAY);
                }
            }
        }
        let latest = self.latest_status();
        if let Some(next_status) = latest
            && next_status != sent_status
        {
            self.clear_retry();
            return self
                .send(stream, max_frame_bytes, next_odd_id, next_status)
                .await;
        }
        Ok(false)
    }
}

/// Writes a `service.call` reply, translating per-request [`CtlError::FrameTooLarge`] into a
/// `ResErr(FRAME_TOO_LARGE)` on the same request ID without tearing down the control session.
async fn write_service_reply_or_disconnected(
    stream: &mut UnixStream,
    reply: &Envelope,
    max_frame_bytes: usize,
) -> Result<bool, DaemonError> {
    match write_envelope_async(stream, reply, max_frame_bytes).await {
        Ok(()) => Ok(false),
        Err(CtlError::FrameTooLarge { len, max }) => {
            let id = match reply {
                Envelope::ResOk { id, .. } | Envelope::ResErr { id, .. } => *id,
                _ => return Err(CtlError::FrameTooLarge { len, max }.into()),
            };
            let err_env = Envelope::ResErr {
                id,
                error: ErrorObject::new(
                    ErrorCode::FrameTooLarge,
                    format!("response payload ({len} bytes) exceeds max_frame_bytes ({max})"),
                ),
            };
            write_result_or_disconnected(write_envelope_async(stream, &err_env, max_frame_bytes).await)
        }
        Err(err) if err.is_peer_closed() => Ok(true),
        Err(err) => Err(err.into()),
    }
}

fn local_pair_peer() -> VerifiedPeer {
    // SAFETY: `geteuid`, `getegid`, and `getpid` are always safe POSIX queries.
    let (uid, gid, pid) = unsafe { (libc::geteuid(), libc::getegid(), libc::getpid()) };
    let pid_u32 = u32::try_from(pid).unwrap_or(1);
    VerifiedPeer {
        euid: uid,
        egid: gid,
        pid,
        pidversion: 1,
        audit_token: [uid, uid, gid, uid, gid, pid_u32, 1, 1],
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
    let (_tx, mut shutdown_rx) = watch::channel(false);
    let mut cursor = SyncCursor::new();
    let session = PrintControlSession::from_stream(
        stream,
        local_pair_peer(),
        &PeerAuthPolicy::default(),
        service,
        PermReportHandle::new(),
        &mut cursor,
    )
    .await?;
    let _ = session.run(&mut cursor, &mut shutdown_rx).await?;
    Ok(())
}

/// Unified reconnect loop driven by [`ReconnectMachine`] + optional `EVFILT_VNODE` wake.
/// Accepts a connector closure so Tier 3 paused-clock simulations can inject a pure-async
/// transport without `spawn_blocking`.
async fn connect_and_run_loop<F, Fut>(
    socket_path_for_watch: Option<&Path>,
    backoff: BackoffConfig,
    reconnect_seed: u64,
    mut shutdown: watch::Receiver<bool>,
    mut attempt: F,
) -> Result<(), DaemonError>
where
    F: FnMut(SyncCursor, watch::Receiver<bool>) -> Fut,
    Fut: Future<Output = (SyncCursor, Result<(bool, SessionExit), DaemonError>)>,
{
    let mut machine = ReconnectMachine::new(backoff, reconnect_seed);
    let mut cursor = SyncCursor::new();

    while !*shutdown.borrow() && !machine.is_security_halted() {
        machine.on_connect_start();
        let (next_cursor, outcome) = attempt(cursor, shutdown.clone()).await;
        cursor = next_cursor;
        let ctl_err = match outcome {
            Ok((handshaken, exit)) => {
                if handshaken {
                    machine.on_handshake_complete();
                }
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
                            socket_path_for_watch,
                            &mut shutdown,
                        )
                        .await
                        {
                            return Ok(());
                        }
                        continue;
                    }
                    SessionExit::Error(err) => err,
                }
            }
            Err(err) => err.into_ctl_error(),
        };

        match classify_async_reconnect_error(&mut machine, &ctl_err) {
            AsyncReconnectDisposition::SecurityHalted => {
                eprintln!("owo-printd: security halt on owod control session: {ctl_err}");
                return Err(DaemonError::SecurityHalted(ctl_err));
            }
            AsyncReconnectDisposition::ConflictCleanExit => {
                eprintln!(
                    "owo-printd: duplicate service registration conflict; exiting cleanly ({ctl_err})"
                );
                return Ok(());
            }
            AsyncReconnectDisposition::RetryAfter(delay) => {
                eprintln!(
                    "owo-printd: owod control session failed ({ctl_err}); reconnecting in {}ms",
                    delay.as_millis()
                );
                if wait_backoff_or_dir_event_async(
                    &mut machine,
                    delay,
                    socket_path_for_watch,
                    &mut shutdown,
                )
                .await
                {
                    return Ok(());
                }
            }
        }
    }

    Ok(())
}

async fn connect_and_run_inner(
    socket_path: &Path,
    service: Arc<PrintService>,
    options: DaemonConnectOptions,
    policy: PeerAuthPolicy,
    shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    owo_ctl::transport::validate_socket_path(socket_path)?;
    let perm_reports = options.perm_reports.unwrap_or_default();
    let connect_timeout = options.connect_timeout.max(Duration::from_millis(1));
    let idempotency = Arc::new(Mutex::new(IdempotencyTable::default()));

    connect_and_run_loop(
        Some(socket_path),
        options.backoff,
        options.reconnect_seed,
        shutdown,
        |mut cursor, mut shutdown| {
            let service = Arc::clone(&service);
            let perm_reports = perm_reports.clone();
            let policy = policy.clone();
            let idempotency = Arc::clone(&idempotency);
            async move {
                let res = async {
                    let connect_res = tokio::select! {
                        biased;
                        () = wait_shutdown(&mut shutdown) => {
                            return Ok((false, SessionExit::Shutdown));
                        }
                        res = PrintControlSession::connect_attempt(
                            socket_path,
                            connect_timeout,
                            &policy,
                            service,
                            perm_reports,
                            idempotency,
                            &mut cursor,
                        ) => res?,
                    };
                    match connect_res {
                        HandshakeOutcome::EarlyExit(exit) => Ok((false, exit)),
                        HandshakeOutcome::Ready(session) => {
                            let exit = session.run(&mut cursor, &mut shutdown).await?;
                            Ok((true, exit))
                        }
                    }
                }
                .await;
                (cursor, res)
            }
        },
    )
    .await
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::backend::{CameraFrameStream, PrinterBackend, ProgressCallback};
    use crate::core::domain::{GcodeState, PrinterCommand, UploadTarget, UploadedProjectFile};
    use crate::core::error::PrintError;
    use crate::models::ModelLibrary;
    use crate::service::PrinterEntry;
    use owo_ctl::peer::PeerCodeSigningIdentity;
    use owo_ctl::reconnect::{WAKE_JITTER_MAX_MS, WAKE_JITTER_MIN_MS};
    use owo_ctl::tokio_host::write_json_frame_async;
    use owo_ctl::{PROTOCOL_NAME, PROTOCOL_VERSION_STR};
    use serde_json::json;
    use std::fs::File;
    use std::os::unix::fs::PermissionsExt;

    struct ScratchDirGuard(PathBuf);

    impl ScratchDirGuard {
        fn new(label: &str) -> io::Result<Self> {
            let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/opd-u-{label}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn read_frame(stream: &mut UnixStream) -> Result<Option<Value>, CtlError> {
        AsyncFrameReader::new().next_frame(stream).await
    }

    async fn write_frame(stream: &mut UnixStream, value: &Value) -> Result<(), CtlError> {
        write_json_frame_async(stream, value, MAX_FRAME_BYTES).await
    }

    fn valid_hello_ok(hub_epoch: u64, max_frame_bytes: usize) -> Map<String, Value> {
        json!({
            "protocol": PROTOCOL_NAME,
            "negotiated_protocol_version": PROTOCOL_VERSION_STR,
            "server_protocol_version": PROTOCOL_VERSION_STR,
            "server_min_protocol_version": PROTOCOL_VERSION_STR,
            "daemon_version": "2.0.0",
            "session_id": "ses_0123456789abcdef",
            "max_frame_bytes": max_frame_bytes,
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

    struct StubBackend {
        telem_tx: watch::Sender<Option<PrinterTelemetry>>,
    }

    impl StubBackend {
        fn new(initial: Option<PrinterTelemetry>) -> Self {
            let (telem_tx, _) = watch::channel(initial);
            Self { telem_tx }
        }
    }

    #[async_trait::async_trait]
    impl PrinterBackend for StubBackend {
        async fn connect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        fn telemetry_receiver(&self) -> watch::Receiver<Option<PrinterTelemetry>> {
            self.telem_tx.subscribe()
        }
        async fn send_command(&self, _cmd: PrinterCommand) -> Result<(), PrintError> {
            Ok(())
        }
        async fn upload_3mf(
            &self,
            _file: File,
            target: UploadTarget,
            _plate_index: u32,
            _on_progress: ProgressCallback,
        ) -> Result<UploadedProjectFile, PrintError> {
            Ok(UploadedProjectFile {
                remote_path: format!("/{}", target.remote_filename),
                project_url: format!("file:///mnt/sdcard/{}", target.remote_filename),
                bytes_written: 0,
                sha256_hex: "0".repeat(64),
            })
        }
        async fn start_camera_stream(&self) -> Result<CameraFrameStream, PrintError> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }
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
        assert_eq!(
            hello_json["features"],
            json!(["scm_rights", "caller_identity"])
        );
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
    fn perm_report_handle_transitions_from_denied_to_granted() {
        let handle = PermReportHandle::new();
        let rx = handle.subscribe();
        assert_eq!(*rx.borrow(), None);
        handle.report(LocalNetworkStatus::Denied);
        assert_eq!(*rx.borrow(), Some(LocalNetworkStatus::Denied));
        handle.report(LocalNetworkStatus::Granted);
        assert_eq!(*rx.borrow(), Some(LocalNetworkStatus::Granted));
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
    async fn register_preserves_interleaved_req_and_notify_before_hub_draining()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = ScratchDirGuard::new("reg-interleave")?;
        let models = ModelLibrary::open(dir.path().join("models"))?;
        let svc = Arc::new(PrintService::new(models));

        // 1. Interleaved Notify + service.call Req arriving BEFORE service.register ResOk
        //    must be preserved and served once PrintControlSession::run starts.
        {
            let (mut hub, client) = UnixStream::pair()?;
            let svc_clone = Arc::clone(&svc);
            let session_task = tokio::spawn(async move {
                let mut cursor = SyncCursor::new();
                let (_tx, mut shutdown_rx) = watch::channel(false);
                let session = PrintControlSession::from_stream(
                    client,
                    local_pair_peer(),
                    &PeerAuthPolicy::default(),
                    svc_clone,
                    PermReportHandle::new(),
                    &mut cursor,
                )
                .await?;
                let exit = session.run(&mut cursor, &mut shutdown_rx).await?;
                Ok::<_, DaemonError>((exit, cursor))
            });

            let hello = read_frame(&mut hub).await?.ok_or("missing hello")?;
            write_frame(
                &mut hub,
                &json!({ "type": "res", "id": hello["id"], "ok": true, "result": valid_hello_ok(10, MAX_FRAME_BYTES) }),
            )
            .await?;
            let reg = read_frame(&mut hub).await?.ok_or("missing register")?;

            // Interleave a state.delta Notify (advancing seq/epoch) AND a service.call Req BEFORE ResOk!
            write_frame(
                &mut hub,
                &json!({
                    "type": "notify",
                    "method": "state.delta",
                    "seq": 7,
                    "params": { "hub_epoch": 10 }
                }),
            )
            .await?;
            write_frame(
                &mut hub,
                &json!({
                    "type": "req",
                    "id": 42,
                    "method": "service.call",
                    "params": { "action": "print.list_printers", "arguments": {} }
                }),
            )
            .await?;
            write_frame(
                &mut hub,
                &json!({ "type": "res", "id": reg["id"], "ok": true, "result": valid_register_ok() }),
            )
            .await?;

            // Drain initial state.publish (`print.status`, `print.applied_config`) + `events.subscribe`,
            // then expect the preserved Req id=42 response.
            let mut call_res = None;
            for _ in 0..8 {
                let frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut hub))
                    .await??
                    .ok_or("interleaved Req id=42 was dropped")?;
                if frame["type"] == json!("res") && frame["id"] == json!(42) {
                    call_res = Some(frame);
                    break;
                }
            }
            let call_res = call_res.ok_or("interleaved Req id=42 was dropped")?;
            assert_eq!(call_res["id"], json!(42));
            assert_eq!(call_res["ok"], json!(true));

            write_frame(
                &mut hub,
                &json!({ "type": "notify", "method": "lifecycle.quit", "params": {} }),
            )
            .await?;
            let (exit, cursor) = session_task.await??;
            assert!(matches!(exit, SessionExit::Shutdown));
            assert_eq!(cursor.last_seen_seq(), Some(7));
        }

        // 2. Interleaved Notify followed by hub.draining DURING service.register must return
        //    EarlyExit(SessionExit::Draining { reconnect_after_ms: 175 }) cleanly.
        {
            let (mut hub, client) = UnixStream::pair()?;
            let svc_clone = Arc::clone(&svc);
            let attempt_task = tokio::spawn(async move {
                let mut cursor = SyncCursor::new();
                PrintControlSession::from_stream_attempt(
                    client,
                    local_pair_peer(),
                    &PeerAuthPolicy::default(),
                    svc_clone,
                    PermReportHandle::new(),
                    &mut cursor,
                )
                .await
            });

            let hello = read_frame(&mut hub).await?.ok_or("missing hello")?;
            write_frame(
                &mut hub,
                &json!({ "type": "res", "id": hello["id"], "ok": true, "result": valid_hello_ok(11, MAX_FRAME_BYTES) }),
            )
            .await?;
            let _reg = read_frame(&mut hub).await?.ok_or("missing register")?;
            write_frame(
                &mut hub,
                &json!({ "type": "notify", "method": "state.delta", "seq": 1, "params": {} }),
            )
            .await?;
            write_frame(
                &mut hub,
                &json!({
                    "type": "notify",
                    "method": "hub.draining",
                    "params": { "reconnect_after_ms": 175 }
                }),
            )
            .await?;

            let outcome = attempt_task.await??;
            assert!(matches!(
                outcome,
                HandshakeOutcome::EarlyExit(SessionExit::Draining {
                    reconnect_after_ms: 175
                })
            ));
        }

        Ok(())
    }

    #[tokio::test]
    async fn oversized_single_service_reply_returns_frame_too_large_without_closing_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = ScratchDirGuard::new("frame-too-large")?;
        let models = ModelLibrary::open(dir.path().join("models"))?;
        let mut svc = PrintService::new(models);
        // Register 120 printers so `list_printers` JSON exceeds the negotiated 4096 B max frame.
        for i in 0..120 {
            let backend = Arc::new(StubBackend::new(None));
            svc.register_printer(PrinterEntry {
                id: format!("printer-{i:03}"),
                name: format!("Very Long Printer Display Name Number {i:03}"),
                model: "bambu-h2c".to_owned(),
                backend: backend as Arc<dyn PrinterBackend>,
            });
        }
        let svc = Arc::new(svc);
        let (mut hub, client) = UnixStream::pair()?;
        let session_task = tokio::spawn(run_daemon_session(client, svc));

        let hello = read_frame(&mut hub).await?.ok_or("missing hello")?;
        write_frame(
            &mut hub,
            &json!({
                "type": "res",
                "id": hello["id"],
                "ok": true,
                "result": valid_hello_ok(1, 8_192)
            }),
        )
        .await?;
        let reg = read_frame(&mut hub).await?.ok_or("missing reg")?;
        write_frame(
            &mut hub,
            &json!({ "type": "res", "id": reg["id"], "ok": true, "result": valid_register_ok() }),
        )
        .await?;
        // Drain 1 default + 120 per-printer + 1 applied_config state.publish + 1 events.subscribe.
        for _ in 0..123 {
            let _ = read_frame(&mut hub).await?.ok_or("missing initial frame")?;
        }

        write_frame(
            &mut hub,
            &json!({
                "type": "req",
                "id": 99,
                "method": "service.call",
                "params": { "action": "print.list_printers", "arguments": {} }
            }),
        )
        .await?;
        let reply = read_frame(&mut hub).await?.ok_or("missing oversized reply")?;
        assert_eq!(reply["id"], json!(99));
        assert_eq!(reply["ok"], json!(false));
        assert_eq!(reply["error"]["code"], json!("FRAME_TOO_LARGE"));

        // Session must remain alive and responsive to subsequent frames.
        write_frame(&mut hub, &json!({ "type": "ping", "ts_ms": 1234 })).await?;
        let pong = read_frame(&mut hub).await?.ok_or("session closed after FrameTooLarge")?;
        assert_eq!(pong, json!({ "type": "pong", "ts_ms": 1234 }));

        drop(hub);
        session_task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn connect_and_run_exits_cleanly_during_backoff() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = ScratchDirGuard::new("backoff")?;
        let missing_sock = dir.path().join("missing-owod.sock");
        let models = ModelLibrary::open(dir.path().join("models"))?;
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
        Ok(())
    }

    /// Tier 3 pure-async virtual-clock simulation (zero `spawn_blocking` under `start_paused`)
    /// verifying `hub.draining.reconnect_after_ms`, `connect_timeout`, jittered exponential
    /// backoff, and terminal `SecurityHalted` non-retry.
    #[tokio::test(start_paused = true)]
    async fn sim_virtual_clock_draining_connect_timeout_backoff_and_security_halt()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = ScratchDirGuard::new("sim-clk")?;
        let models = ModelLibrary::open(dir.path().join("models"))?;
        let svc = Arc::new(PrintService::new(models));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let (conn_tx, mut conn_rx) = mpsc::channel::<UnixStream>(8);
        let wall_start = std::time::Instant::now();
        let connect_timeout = Duration::from_millis(350);

        let daemon_task = tokio::spawn(async move {
            connect_and_run_loop(
                None,
                BackoffConfig {
                    initial_ms: 400,
                    max_ms: 2_000,
                    jitter_pct: 25,
                },
                0x0062_0620,
                shutdown_rx,
                |mut cursor, mut shutdown| {
                    let svc = Arc::clone(&svc);
                    let tx = conn_tx.clone();
                    async move {
                        let res = async {
                            let (hub, client) = UnixStream::pair()?;
                            tx.send(hub)
                                .await
                                .map_err(|e| DaemonError::Protocol(e.to_string()))?;
                            let policy = PeerAuthPolicy::default();
                            let handshake = PrintControlSession::from_stream_attempt(
                                client,
                                local_pair_peer(),
                                &policy,
                                svc,
                                PermReportHandle::new(),
                                &mut cursor,
                            );
                            let outcome = tokio::time::timeout(connect_timeout, handshake)
                                .await
                                .map_err(|_| {
                                    DaemonError::Ctl(CtlError::Timeout(
                                        "simulated connect_timeout".into(),
                                    ))
                                })??;
                            match outcome {
                                HandshakeOutcome::EarlyExit(exit) => Ok((false, exit)),
                                HandshakeOutcome::Ready(session) => {
                                    let exit = session.run(&mut cursor, &mut shutdown).await?;
                                    Ok((true, exit))
                                }
                            }
                        }
                        .await;
                        (cursor, res)
                    }
                },
            )
            .await
        });

        let mut accept_times: Vec<tokio::time::Instant> = Vec::new();

        // 1. Session 1: handshake -> hub.draining { reconnect_after_ms: 2500 }.
        {
            let mut conn = conn_rx.recv().await.ok_or("missing conn 1")?;
            let hello = read_frame(&mut conn).await?.ok_or("missing hello 1")?;
            write_frame(
                &mut conn,
                &json!({ "type": "res", "id": hello["id"], "ok": true, "result": valid_hello_ok(1, MAX_FRAME_BYTES) }),
            )
            .await?;
            let reg = read_frame(&mut conn).await?.ok_or("missing reg 1")?;
            write_frame(
                &mut conn,
                &json!({ "type": "res", "id": reg["id"], "ok": true, "result": valid_register_ok() }),
            )
            .await?;
            let _pub1 = read_frame(&mut conn).await?.ok_or("missing pub 1")?;
            accept_times.push(tokio::time::Instant::now());
            write_frame(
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

        // 2. Session 2: stall hello so configured `connect_timeout` (350ms) + jittered backoff fires.
        let _stalled = {
            let mut conn = conn_rx.recv().await.ok_or("missing conn 2")?;
            accept_times.push(tokio::time::Instant::now());
            let _hello = read_frame(&mut conn).await?.ok_or("missing hello 2")?;
            conn
        };

        // 3. Session 3: reject with UNAUTHORIZED -> SecurityHalted (zero retry).
        {
            let mut conn = conn_rx.recv().await.ok_or("missing conn 3")?;
            accept_times.push(tokio::time::Instant::now());
            let hello = read_frame(&mut conn).await?.ok_or("missing hello 3")?;
            write_frame(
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
                && drain_delta <= Duration::from_millis(2_500 + WAKE_JITTER_MAX_MS),
            "hub.draining wait must be strictly in 2550..=2800ms, got {drain_delta:?}"
        );

        let timeout_plus_backoff = accept_times[2].duration_since(accept_times[1]);
        assert!(
            timeout_plus_backoff >= Duration::from_millis(350 + 300)
                && timeout_plus_backoff <= Duration::from_millis(350 + 500),
            "connect_timeout (350ms) + jittered backoff (300..=500ms) expected in 650..=850ms, got {timeout_plus_backoff:?}"
        );

        assert!(
            wall_start.elapsed() < Duration::from_secs(1),
            "virtual clock simulation must run without real sleeps (took {:?})",
            wall_start.elapsed()
        );
        Ok(())
    }

    /// Tier 3 virtual-clock test proving a silent printer reactively transitions
    /// `telemetry_stale: false -> true` after `MAX_TELEMETRY_AGE` without a new MQTT frame.
    #[tokio::test(start_paused = true)]
    async fn sim_virtual_clock_flips_telemetry_stale_after_max_telemetry_age()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = ScratchDirGuard::new("sim-stale")?;
        let models = ModelLibrary::open(dir.path().join("models"))?;
        let mut initial = PrinterTelemetry {
            gcode_state: GcodeState::Running,
            print_percent: Some(50),
            ..PrinterTelemetry::default()
        };
        // Set telemetry age to 29.8s old so virtual clock crosses MAX_TELEMETRY_AGE in ~200ms
        // while also ensuring wall-clock Instant::elapsed() sees staleness deterministically.
        initial.received_at = std::time::Instant::now()
            .checked_sub(MAX_TELEMETRY_AGE.saturating_sub(Duration::from_millis(50)));
        initial.received_at_unix_ms = Some(1_700_000_000_000);

        let backend = Arc::new(StubBackend::new(Some(initial)));
        let mut svc = PrintService::new(models);
        svc.register_printer(PrinterEntry {
            id: "h2c-stale".to_owned(),
            name: "Stale H2C".to_owned(),
            model: "bambu-h2c".to_owned(),
            backend: backend as Arc<dyn PrinterBackend>,
        });

        let (mut hub, client) = UnixStream::pair()?;
        let session = tokio::spawn(run_daemon_session(client, Arc::new(svc)));

        let hello = read_frame(&mut hub).await?.ok_or("missing hello")?;
        write_frame(
            &mut hub,
            &json!({ "type": "res", "id": hello["id"], "ok": true, "result": valid_hello_ok(1, MAX_FRAME_BYTES) }),
        )
        .await?;
        let reg = read_frame(&mut hub).await?.ok_or("missing reg")?;
        write_frame(
            &mut hub,
            &json!({ "type": "res", "id": reg["id"], "ok": true, "result": valid_register_ok() }),
        )
        .await?;

        let init_default = read_frame(&mut hub).await?.ok_or("missing init default")?;
        let init_device = read_frame(&mut hub).await?.ok_or("missing init device")?;
        assert_eq!(init_default["params"]["payload"]["telemetry_stale"], json!(false));
        assert_eq!(init_device["params"]["payload"]["telemetry_stale"], json!(false));
        let init_applied = read_frame(&mut hub).await?.ok_or("missing init applied_config")?;
        assert_eq!(init_applied["method"], json!("state.publish"));
        assert_eq!(init_applied["params"]["key"], json!("print.applied_config"));
        let sub_req = read_frame(&mut hub).await?.ok_or("missing events.subscribe")?;
        assert_eq!(sub_req["method"], json!("events.subscribe"));
        write_frame(
            &mut hub,
            &json!({ "type": "res", "id": sub_req["id"], "ok": true, "result": { "subscribed": ["config.changed"], "hub_epoch": 1, "seq": 1 } }),
        )
        .await?;

        // Sleep a real 60ms so std::time::Instant advances past MAX_TELEMETRY_AGE (50ms left)
        // while Tokio's paused clock advances to the armed freshness deadline.
        std::thread::sleep(Duration::from_millis(65));
        let stale_device = read_frame(&mut hub)
            .await?
            .ok_or("missing reactive stale per-device publish")?;
        assert_eq!(stale_device["method"], json!("state.publish"));
        assert_eq!(stale_device["params"]["key"], json!("print.status.h2c-stale"));
        assert_eq!(stale_device["params"]["payload"]["telemetry_stale"], json!(true));

        let stale_default = read_frame(&mut hub)
            .await?
            .ok_or("missing reactive stale default publish")?;
        assert_eq!(stale_default["method"], json!("state.publish"));
        assert_eq!(stale_default["params"]["key"], json!(PRINT_STATUS_STATE_KEY));
        assert_eq!(stale_default["params"]["payload"]["telemetry_stale"], json!(true));

        let stale_event = read_frame(&mut hub)
            .await?
            .ok_or("missing stale transition events.emit")?;
        assert_eq!(stale_event["method"], json!("events.emit"));
        assert_eq!(stale_event["params"]["payload"]["telemetry_stale"], json!(true));

        drop(hub);
        session.await??;
        Ok(())
    }
}
