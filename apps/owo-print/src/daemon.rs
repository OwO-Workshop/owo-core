// SPDX-License-Identifier: Apache-2.0

//! Consolidated `owod` v2 control-plane module (`PrintControlSession`, `PermReportHandle`,
//! `report_perm_oneshot`, and `connect_and_run`) backed by `owo_ctl::tokio_host::TokioDaemonHost`
//! and `owo_ctl::ReconnectMachine`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::client::{SyncCursor, SyncStep};
use owo_ctl::error::{CtlError, ErrorCode, ErrorObject};
use owo_ctl::host::{DaemonSessionState, HostEvent, PendingStreamOpen};
use owo_ctl::model::{
    Envelope, EventEmitParams, FEATURE_SCM_RIGHTS, HelloParams, PeerRole, RegisterParams,
    StatePublishParams, compiled_build_commit,
};
use owo_ctl::operate::{ForwardedServiceCall, IdempotencyTable};
use owo_ctl::peer::{CallerOrigin, PeerAuthPolicy, VerifiedPeer};
use owo_ctl::reconnect::{DaemonStepError, RunnerExit, SessionExit};
use owo_ctl::stream::StreamFdKind;
use owo_ctl::tokio_host::{
    ConnectOutcome, TokioDaemonDriver, TokioDaemonHost, TokioDaemonRunner,
    default_peer_auth_policy_async as ctl_default_peer_auth_policy_async,
    dispatch_service_call_async, resolve_stream_fd_kind,
};
use owo_ctl::{MAX_INFLIGHT_REQUESTS, StreamOpenNotify, is_security_error};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::AsyncReadExt;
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
    Ok(ctl_default_peer_auth_policy_async().await?)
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

#[cfg(test)]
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

fn attach_received_camera_stream(stream_open: PendingStreamOpen, service: &Arc<PrintService>) {
    let PendingStreamOpen { notify, fd, .. } = stream_open;
    let stream_id = notify.stream_id;
    let Some(StreamFdKind::Shm) = resolve_stream_fd_kind(&notify) else {
        drop(fd);
        return;
    };
    let Some(printer_id) = parse_print_camera_target(&notify) else {
        drop(fd);
        return;
    };
    if !service.has_printers() {
        drop(fd);
        return;
    }
    if !service.can_accept_camera_stream(stream_id) {
        drop(fd);
        eprintln!(
            "owo-printd: rejecting stream.open stream_id={stream_id} (max {MAX_CAMERA_SHM_STREAMS} concurrent SHM camera streams reached)"
        );
        return;
    }
    let writer = match ShmCameraWriter::from_received_fd(fd) {
        Ok(w) => Arc::new(w),
        Err(err) => {
            eprintln!("owo-printd: rejecting invalid SHM FD for stream_id={stream_id}: {err}");
            return;
        }
    };
    let resolved = match service.resolve_camera_printer_id(printer_id.as_deref()) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("owo-printd: failed starting camera stream for stream_id={stream_id}: {err}");
            return;
        }
    };
    if let Err(err) = service.reserve_camera_shm_stream(stream_id, resolved, writer) {
        eprintln!("owo-printd: failed reserving camera stream for stream_id={stream_id}: {err}");
        return;
    }
    let service = Arc::clone(service);
    tokio::spawn(async move {
        if let Err(err) = service.start_reserved_camera_shm_stream(stream_id).await {
            eprintln!("owo-printd: failed starting camera stream for stream_id={stream_id}: {err}");
        }
    });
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
    dispatch_service_call_async(idempotency, id, call, |call| async move {
        service
            .handle_call(&call.action, &call.arguments)
            .await
            .map_err(|err| {
                let msg = err.to_string();
                ErrorObject::new(err.error_code(), truncate_error_message(&msg))
            })
    })
    .await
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

/// Consolidated non-blocking `owod` control-plane session for `owo-printd`, backed directly
/// by [`TokioDaemonHost`].
pub struct PrintControlSession {
    host: TokioDaemonHost,
    service: Arc<PrintService>,
    perm_reports: PermReportHandle,
    initial_config_rev: u64,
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

impl PrintControlSession {
    async fn finish_handshake_from_host(
        mut host: TokioDaemonHost,
        register: &RegisterParams,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        session_state: &mut DaemonSessionState,
    ) -> Result<HandshakeOutcome, DaemonError> {
        let initial_config_rev = host.hello().snapshot.config_rev;
        host.set_drain_unexpected_stream_fds(false);
        let reg_res = {
            let mut guard = host.state_save_guard(session_state);
            match guard.register(register).await {
                Ok(_) => {
                    guard.disarm();
                    Ok(())
                }
                Err(err) => {
                    let pending_exit = guard.take_pending_exit();
                    Err((err, pending_exit))
                }
            }
        };
        match reg_res {
            Ok(()) => Ok(HandshakeOutcome::Ready(Box::new(Self {
                host,
                service,
                perm_reports,
                initial_config_rev,
                pending_config_sub_id: None,
                pending_config_get_id: None,
            }))),
            Err((err, pending_exit)) => {
                if let Some(exit) = pending_exit {
                    return Ok(HandshakeOutcome::EarlyExit(exit));
                }
                if err.is_peer_closed() {
                    return Ok(HandshakeOutcome::EarlyExit(SessionExit::Disconnected));
                }
                Err(err.into())
            }
        }
    }

    async fn connect_attempt(
        socket_path: &Path,
        connect_timeout: Duration,
        policy: &PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        session_state: &mut DaemonSessionState,
    ) -> Result<HandshakeOutcome, DaemonError> {
        let bounded_timeout = connect_timeout.max(Duration::from_millis(1));
        let pid = std::process::id();
        let version = env!("CARGO_PKG_VERSION");
        let hello = build_product_hello_params(pid, version, generate_instance_id(pid));
        let register = build_product_register_params(pid, version);

        let handshake = async {
            let host = TokioDaemonHost::connect_with_state(
                socket_path,
                bounded_timeout,
                policy,
                &hello,
                session_state,
            )
            .await?;
            Self::finish_handshake_from_host(
                host,
                &register,
                service,
                perm_reports,
                session_state,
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
        let mut session_state = DaemonSessionState::new();
        session_state.cursor = cursor.clone();
        let res = Self::from_stream_attempt_with_state(
            stream,
            peer,
            policy,
            service,
            perm_reports,
            &mut session_state,
        )
        .await;
        match res? {
            HandshakeOutcome::Ready(session) => {
                *cursor = session.host.cursor().clone();
                Ok(*session)
            }
            HandshakeOutcome::EarlyExit(exit) => {
                *cursor = session_state.cursor;
                Err(DaemonError::Protocol(format!(
                    "owod ended session during handshake: {exit:?}"
                )))
            }
        }
    }

    async fn from_stream_attempt_with_state(
        stream: UnixStream,
        peer: VerifiedPeer,
        policy: &PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
        session_state: &mut DaemonSessionState,
    ) -> Result<HandshakeOutcome, DaemonError> {
        let pid = std::process::id();
        let version = env!("CARGO_PKG_VERSION");
        let hello = build_product_hello_params(pid, version, generate_instance_id(pid));
        let register = build_product_register_params(pid, version);

        let host = TokioDaemonHost::from_stream_with_state(
            stream,
            peer,
            policy,
            &hello,
            session_state,
        )
        .await?;
        Self::finish_handshake_from_host(host, &register, service, perm_reports, session_state)
            .await
    }

    /// Runs the active non-blocking control-plane loop until shutdown, `hub.draining`,
    /// `lifecycle.quit`, disconnect, or protocol error.
    pub async fn run(
        self,
        cursor: &mut SyncCursor,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<SessionExit, DaemonError> {
        let mut state = DaemonSessionState::new();
        state.cursor = cursor.clone();
        let res = self.run_with_state(&mut state, shutdown).await;
        *cursor = state.cursor;
        res
    }

    async fn run_with_state(
        self,
        session_state: &mut DaemonSessionState,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<SessionExit, DaemonError> {
        struct SavePrintStateOnDrop<'a> {
            session: PrintControlSession,
            state: &'a mut DaemonSessionState,
        }
        impl Drop for SavePrintStateOnDrop<'_> {
            fn drop(&mut self) {
                self.session.host.save_session_state(self.state);
            }
        }
        let mut guard = SavePrintStateOnDrop {
            session: self,
            state: session_state,
        };
        guard.session.run_inner(shutdown).await
    }

    async fn run_inner(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<SessionExit, DaemonError> {
        if *shutdown.borrow() {
            self.host.shutdown().await;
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
        if write_result_or_disconnected(self.host.send_envelope(&default_env).await)? {
            return Ok(SessionExit::Disconnected);
        }

        // Publish per-printer `print.status.<device_id>` for EVERY configured printer.
        for (printer_id, payload, telemetry) in initial_snapshots {
            let env = build_state_publish_envelope(
                print_status_state_key(&printer_id),
                payload.clone(),
            )?;
            if write_result_or_disconnected(self.host.send_envelope(&env).await)? {
                return Ok(SessionExit::Disconnected);
            }
            publisher.record_initial(printer_id, payload, telemetry.as_ref());
        }

        // Publish `print.applied_config` and subscribe to `config.changed` asynchronously via
        // cursor so config drift and transition gaps are observable without blocking startup.
        if write_result_or_disconnected(
            self.host
                .publish_config_applied(PRINT_SERVICE_ID, self.initial_config_rev)
                .await,
        )? {
            return Ok(SessionExit::Disconnected);
        }
        match self
            .host
            .send_events_subscribe_with_cursor(vec!["config.changed".to_owned()])
            .await
        {
            Ok(req_id) => self.pending_config_sub_id = Some(req_id),
            Err(err) if err.is_peer_closed() => return Ok(SessionExit::Disconnected),
            Err(err) => return Err(err.into()),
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
            && perm.send(&mut self.host, status).await?
        {
            telem_watchers.abort_all();
            while telem_watchers.join_next().await.is_some() {}
            return Ok(SessionExit::Disconnected);
        }

        // Bounded concurrent `service.call` execution pool (zero head-of-line blocking).
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Envelope>(MAX_INFLIGHT_REQUESTS);
        let mut inflight = InflightDispatch::new(outbound_tx);

        let loop_res: Result<SessionExit, DaemonError> = async {
            // Drain any inbound frames interleaved during `service.register` before entering `select!`.
            while self.host.has_pending() {
                let ev = match self.host.next_event().await {
                    Ok(ev) => ev,
                    Err(err) if err.is_peer_closed() => return Ok(SessionExit::Disconnected),
                    Err(err) => return Err(err.into()),
                };
                if let Some(exit) = self
                    .handle_host_event(ev, &mut inflight, &mut perm)
                    .await?
                {
                    return Ok(exit);
                }
            }

            loop {
                let next_stale_deadline = publisher.next_freshness_deadline();
                let perm_retry_deadline = perm.retry_deadline;
                tokio::select! {
                    biased;
                    () = wait_shutdown(shutdown) => {
                        self.host.shutdown().await;
                        return Ok(SessionExit::Shutdown);
                    }
                    Some(reply) = outbound_rx.recv() => {
                        if write_result_or_disconnected(self.host.write_service_reply(&reply).await)? {
                            return Ok(SessionExit::Disconnected);
                        }
                        reap_finished_tasks(&mut inflight.tasks);
                    }
                    Ok(()) = perm.rx.changed() => {
                        perm.clear_retry();
                        if perm.send_latest_if_needed(&mut self.host).await? {
                            return Ok(SessionExit::Disconnected);
                        }
                    }
                    () = wait_optional_deadline(perm_retry_deadline) => {
                        perm.retry_deadline = None;
                        if perm.send_latest_if_needed(&mut self.host).await? {
                            return Ok(SessionExit::Disconnected);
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
                            .publish_changed(&changed_ids, &self.service, &mut self.host)
                            .await?
                        {
                            return Ok(SessionExit::Disconnected);
                        }
                    }
                    () = wait_optional_deadline(next_stale_deadline) => {
                        let expired_ids = publisher.take_expired(tokio::time::Instant::now());
                        if publisher
                            .publish_changed(&expired_ids, &self.service, &mut self.host)
                            .await?
                        {
                            return Ok(SessionExit::Disconnected);
                        }
                    }
                    ev_res = self.host.next_event() => {
                        let ev = match ev_res {
                            Ok(ev) => ev,
                            Err(err) if err.is_peer_closed() => return Ok(SessionExit::Disconnected),
                            Err(err) => return Err(err.into()),
                        };
                        if let Some(exit) = self
                            .handle_host_event(ev, &mut inflight, &mut perm)
                            .await?
                        {
                            return Ok(exit);
                        }
                    }
                }
            }
        }
        .await;

        inflight.tasks.abort_all();
        telem_watchers.abort_all();
        // Join aborted tasks before returning on both Ok and Err exits so RAII guards
        // (`StartJobReservation`, `IdempotencyAbortGuard`) drop deterministically before reconnect.
        while inflight.tasks.join_next().await.is_some() {}
        while telem_watchers.join_next().await.is_some() {}
        loop_res
    }

    async fn handle_host_event(
        &mut self,
        event: HostEvent,
        inflight: &mut InflightDispatch,
        perm: &mut PermReportSessionState,
    ) -> Result<Option<SessionExit>, DaemonError> {
        match event {
            HostEvent::Exit(exit) => {
                if matches!(exit, SessionExit::Shutdown) {
                    self.host.shutdown().await;
                }
                return Ok(Some(exit));
            }
            HostEvent::StreamOpen(stream_open) => {
                attach_received_camera_stream(stream_open, &self.service);
            }
            HostEvent::Notify {
                method,
                params,
                sync,
                ..
            } => {
                if matches!(sync, SyncStep::ResyncRequired)
                    && method != "stream.open"
                    && self.send_config_get().await?
                {
                    return Ok(Some(SessionExit::Disconnected));
                }
                if let Some(payload) = owo_ctl::extract_config_changed_payload(&method, &params) {
                    if let Some(rev) = payload.get("config_rev").and_then(Value::as_u64)
                        && write_result_or_disconnected(
                            self.host
                                .publish_unrelated_config_rev_if_clean(PRINT_SERVICE_ID, rev)
                                .await,
                        )?
                    {
                        return Ok(Some(SessionExit::Disconnected));
                    }
                    return Ok(None);
                }
                if method == "stream.close"
                    && let Some(stream_id) = params
                        .get("stream_id")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                {
                    self.service.close_camera_stream(stream_id);
                }
            }
            HostEvent::Request { id, method, params } => {
                reap_finished_tasks(&mut inflight.tasks);
                if method == "service.call" {
                    match Arc::clone(&inflight.sem).try_acquire_owned() {
                        Ok(permit) => {
                            let svc = Arc::clone(&self.service);
                            let idem = self.host.idempotency_handle();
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
                            if write_result_or_disconnected(
                                self.host
                                    .reply_err(
                                        id,
                                        ErrorObject::new(
                                            ErrorCode::TooManyInflight,
                                            "too many in-flight print requests",
                                        ),
                                    )
                                    .await,
                            )? {
                                return Ok(Some(SessionExit::Disconnected));
                            }
                        }
                    }
                } else {
                    let msg = format!("unsupported inbound method '{method}'");
                    if write_result_or_disconnected(
                        self.host
                            .reply_err(
                                id,
                                ErrorObject::new(
                                    ErrorCode::MethodNotFound,
                                    truncate_error_message(&msg),
                                ),
                            )
                            .await,
                    )? {
                        return Ok(Some(SessionExit::Disconnected));
                    }
                }
            }
            HostEvent::Response(resp) => {
                let (id, res_opt, err_opt) = match resp {
                    Envelope::ResOk { id, result } => (id, Some(result), None),
                    Envelope::ResErr { id, error } => (id, None, Some(error)),
                    _ => return Ok(None),
                };
                if self.pending_config_sub_id == Some(id) {
                    self.pending_config_sub_id = None;
                    if let Some(err) = err_opt {
                        let ctl = CtlError::Remote(err);
                        if is_security_error(&ctl) {
                            return Err(DaemonError::SecurityHalted(ctl));
                        }
                        return Ok(None);
                    }
                    if let Some(res) = res_opt {
                        let outcome = self.host.handle_events_subscribe_result(res)?;
                        if outcome.resync_required && self.send_config_get().await? {
                            return Ok(Some(SessionExit::Disconnected));
                        }
                    }
                    return Ok(None);
                }
                if self.pending_config_get_id == Some(id) {
                    self.pending_config_get_id = None;
                    if let Some(err) = err_opt {
                        let msg = err.message.clone();
                        let ctl = CtlError::Remote(err);
                        if is_security_error(&ctl) {
                            return Err(DaemonError::SecurityHalted(ctl));
                        }
                        if write_result_or_disconnected(
                            self.host
                                .publish_config_apply_error(PRINT_SERVICE_ID, None, &msg)
                                .await,
                        )? {
                            return Ok(Some(SessionExit::Disconnected));
                        }
                        return Ok(None);
                    }
                    self.host.cursor_mut().clear_resync();
                    if let Some(rev) = res_opt
                        .as_ref()
                        .and_then(|r| r.get("config_rev"))
                        .and_then(Value::as_u64)
                        && write_result_or_disconnected(
                            self.host
                                .publish_config_applied(PRINT_SERVICE_ID, rev)
                                .await,
                        )?
                    {
                        return Ok(Some(SessionExit::Disconnected));
                    }
                    return Ok(None);
                }
                if perm.handle_response(id, err_opt, &mut self.host).await? {
                    return Ok(Some(SessionExit::Disconnected));
                }
            }
        }
        Ok(None)
    }

    async fn send_config_get(&mut self) -> Result<bool, DaemonError> {
        if self.pending_config_get_id.is_some() {
            return Ok(false);
        }
        match self.host.send_request("config.get", Map::new()).await {
            Ok(req_id) => {
                self.pending_config_get_id = Some(req_id);
                Ok(false)
            }
            Err(err) if err.is_peer_closed() => Ok(true),
            Err(err) => Err(err.into()),
        }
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
        host: &mut TokioDaemonHost,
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
            if write_result_or_disconnected(host.send_envelope(&per_device_env).await)? {
                return Ok(true);
            }

            if self.default_printer_id.as_deref() == Some(printer_id.as_str()) {
                let alias_env = build_state_publish_envelope(
                    PRINT_STATUS_STATE_KEY.to_owned(),
                    next_payload.clone(),
                )?;
                if write_result_or_disconnected(host.send_envelope(&alias_env).await)? {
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
                if write_result_or_disconnected(host.send_envelope(&event_env).await)? {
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
        host: &mut TokioDaemonHost,
        status: LocalNetworkStatus,
    ) -> Result<bool, DaemonError> {
        let params =
            build_auth_perm_report_service_call_params(status, PERM_REPORT_SERVICE_CALL_TIMEOUT_MS);
        match host.send_request("service.call", params).await {
            Ok(req_id) => {
                self.pending = Some((req_id, status));
                Ok(false)
            }
            Err(err) if err.is_peer_closed() => Ok(true),
            Err(err) => Err(err.into()),
        }
    }

    async fn send_latest_if_needed(
        &mut self,
        host: &mut TokioDaemonHost,
    ) -> Result<bool, DaemonError> {
        let latest = self.latest_status();
        if self.pending.is_none()
            && let Some(status) = latest
            && self.last_reported != Some(status)
        {
            return self.send(host, status).await;
        }
        Ok(false)
    }

    async fn handle_response(
        &mut self,
        id: u64,
        err_opt: Option<ErrorObject>,
        host: &mut TokioDaemonHost,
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
                let code = err.code;
                let msg = err.message.clone();
                let ctl = CtlError::Remote(err);
                if is_security_error(&ctl) {
                    return Err(DaemonError::SecurityHalted(ctl));
                }
                eprintln!("owo-printd: auth.perm_report failed ({code}: {msg})");
                if code == ErrorCode::Unavailable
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
            return self.send(host, next_status).await;
        }
        Ok(false)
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

async fn connect_and_run_inner(
    socket_path: &Path,
    service: Arc<PrintService>,
    options: DaemonConnectOptions,
    policy: PeerAuthPolicy,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    owo_ctl::transport::validate_socket_path(socket_path)?;

    struct PrintDriver {
        socket_path: PathBuf,
        connect_timeout: Duration,
        policy: PeerAuthPolicy,
        service: Arc<PrintService>,
        perm_reports: PermReportHandle,
    }

    impl TokioDaemonDriver for PrintDriver {
        type Session = Box<PrintControlSession>;
        type Error = DaemonError;

        async fn connect(
            &mut self,
            session_state: &mut DaemonSessionState,
            shutdown: &mut watch::Receiver<bool>,
        ) -> Result<ConnectOutcome<Self::Session>, DaemonStepError<Self::Error>> {
            let connect_res = tokio::select! {
                biased;
                () = wait_shutdown(shutdown) => {
                    return Ok(ConnectOutcome::EarlyExit(SessionExit::Shutdown));
                }
                res = PrintControlSession::connect_attempt(
                    &self.socket_path,
                    self.connect_timeout,
                    &self.policy,
                    Arc::clone(&self.service),
                    self.perm_reports.clone(),
                    session_state,
                ) => res,
            };
            match connect_res {
                Ok(HandshakeOutcome::Ready(session)) => Ok(ConnectOutcome::Connected(session)),
                Ok(HandshakeOutcome::EarlyExit(exit)) => Ok(ConnectOutcome::EarlyExit(exit)),
                Err(err) => {
                    let ctl_err = err.into_ctl_error();
                    eprintln!("owo-printd: owod control connect failed: {ctl_err}");
                    Err(DaemonStepError::Ctl(ctl_err))
                }
            }
        }

        async fn serve(
            &mut self,
            session_state: &mut DaemonSessionState,
            session: Self::Session,
            shutdown: &mut watch::Receiver<bool>,
        ) -> Result<SessionExit, DaemonStepError<Self::Error>> {
            match session.run_with_state(session_state, shutdown).await {
                Ok(exit) => Ok(exit),
                Err(err) => {
                    let ctl_err = err.into_ctl_error();
                    eprintln!("owo-printd: owod control session failed: {ctl_err}");
                    Err(DaemonStepError::Ctl(ctl_err))
                }
            }
        }
    }

    let mut runner = TokioDaemonRunner::new(options.backoff, options.reconnect_seed)
        .with_socket_path(socket_path);
    let mut driver = PrintDriver {
        socket_path: socket_path.to_path_buf(),
        connect_timeout: options.connect_timeout.max(Duration::from_millis(1)),
        policy,
        service,
        perm_reports: options.perm_reports.unwrap_or_default(),
    };

    let exit = runner.run_driver(&mut shutdown, &mut driver).await?;

    if exit == RunnerExit::SecurityHalted {
        let ctl_err = runner.take_last_error().unwrap_or_else(|| {
            CtlError::PeerAuth("hub peer security check failed".to_owned())
        });
        eprintln!("owo-printd: security halt on owod control session: {ctl_err}");
        return Err(DaemonError::SecurityHalted(ctl_err));
    }
    if runner.exited_on_conflict() {
        eprintln!("owo-printd: duplicate service registration conflict; exiting cleanly");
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
    use owo_ctl::tokio_host::{AsyncFrameReader, write_json_frame_async};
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
                let mut state = DaemonSessionState::new();
                PrintControlSession::from_stream_attempt_with_state(
                    client,
                    local_pair_peer(),
                    &PeerAuthPolicy::default(),
                    svc_clone,
                    PermReportHandle::new(),
                    &mut state,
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
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let (conn_tx, mut conn_rx) = mpsc::channel::<UnixStream>(8);
        let wall_start = std::time::Instant::now();
        let connect_timeout = Duration::from_millis(350);

        let daemon_task = tokio::spawn(async move {
            struct SimDriver {
                conn_tx: mpsc::Sender<UnixStream>,
                svc: Arc<PrintService>,
                connect_timeout: Duration,
            }

            impl TokioDaemonDriver for SimDriver {
                type Session = Box<PrintControlSession>;
                type Error = DaemonError;

                async fn connect(
                    &mut self,
                    session_state: &mut DaemonSessionState,
                    _shutdown: &mut watch::Receiver<bool>,
                ) -> Result<ConnectOutcome<Self::Session>, DaemonStepError<Self::Error>> {
                    let (hub, client) = UnixStream::pair().map_err(|e| {
                        DaemonStepError::Ctl(CtlError::io("UnixStream::pair", e))
                    })?;
                    self.conn_tx.send(hub).await.map_err(|e| {
                        DaemonStepError::Fatal(DaemonError::Protocol(e.to_string()))
                    })?;
                    let policy = PeerAuthPolicy::default();
                    let handshake = PrintControlSession::from_stream_attempt_with_state(
                        client,
                        local_pair_peer(),
                        &policy,
                        Arc::clone(&self.svc),
                        PermReportHandle::new(),
                        session_state,
                    );
                    let outcome = tokio::time::timeout(self.connect_timeout, handshake)
                        .await
                        .map_err(|_| {
                            DaemonStepError::Ctl(CtlError::Timeout(
                                "simulated connect_timeout".into(),
                            ))
                        })?
                        .map_err(|e| DaemonStepError::Ctl(e.into_ctl_error()))?;
                    match outcome {
                        HandshakeOutcome::EarlyExit(exit) => Ok(ConnectOutcome::EarlyExit(exit)),
                        HandshakeOutcome::Ready(session) => Ok(ConnectOutcome::Connected(session)),
                    }
                }

                async fn serve(
                    &mut self,
                    session_state: &mut DaemonSessionState,
                    session: Self::Session,
                    shutdown: &mut watch::Receiver<bool>,
                ) -> Result<SessionExit, DaemonStepError<Self::Error>> {
                    session
                        .run_with_state(session_state, shutdown)
                        .await
                        .map_err(|e| DaemonStepError::Ctl(e.into_ctl_error()))
                }
            }

            let mut runner = TokioDaemonRunner::new(
                BackoffConfig {
                    initial_ms: 400,
                    max_ms: 2_000,
                    jitter_pct: 25,
                },
                0x0062_0620,
            );
            let mut driver = SimDriver {
                conn_tx,
                svc,
                connect_timeout,
            };
            let exit = runner.run_driver(&mut shutdown_rx, &mut driver).await?;
            if exit == RunnerExit::SecurityHalted {
                return Err(DaemonError::SecurityHalted(
                    runner
                        .take_last_error()
                        .unwrap_or_else(|| CtlError::PeerAuth("security halted".into())),
                ));
            }
            Ok(())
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

    #[tokio::test]
    async fn handshake_cancel_preserves_session_state_and_security_res_err_halts()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = ScratchDirGuard::new("hs-cancel-sec")?;
        let models = ModelLibrary::open(dir.path().join("models"))?;
        let svc = Arc::new(PrintService::new(models));

        // 1. Cancelling `from_stream_attempt_with_state` mid-`service.register` must preserve
        //    `session_state.config_tracker` via `SessionStateSaveGuard`.
        let mut session_state = DaemonSessionState::new();
        let _ = session_state.config_tracker.record_applied(11);
        let _ = session_state
            .config_tracker
            .record_apply_error(Some(12), "prior drift");

        let (mut hub, client) = UnixStream::pair()?;
        let hub_task = tokio::spawn(async move {
            let hello = read_frame(&mut hub).await?.ok_or("missing hello")?;
            write_frame(
                &mut hub,
                &json!({ "type": "res", "id": hello["id"], "ok": true, "result": valid_hello_ok(7, MAX_FRAME_BYTES) }),
            )
            .await?;
            let _reg = read_frame(&mut hub).await?.ok_or("missing register")?;
            // Hold `service.register` open so caller's timeout cancels the future mid-await.
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        });

        let policy = PeerAuthPolicy::default();
        let timed_out = tokio::time::timeout(
            Duration::from_millis(60),
            PrintControlSession::from_stream_attempt_with_state(
                client,
                local_pair_peer(),
                &policy,
                Arc::clone(&svc),
                PermReportHandle::new(),
                &mut session_state,
            ),
        )
        .await;
        assert!(timed_out.is_err(), "expected timeout mid-register");
        hub_task.abort();
        assert_eq!(session_state.cursor.hub_epoch(), Some(7));
        assert_eq!(session_state.config_tracker.applied_config_rev(), Some(11));
        assert_eq!(
            session_state.config_tracker.config_apply_error(),
            Some("prior drift")
        );

        // 2. Inbound `ResErr(Unauthorized)` on `events.subscribe` must return `SecurityHalted`.
        let (mut hub2, client2) = UnixStream::pair()?;
        let (_tx, mut rx) = watch::channel(false);
        let sess_task = tokio::spawn({
            let svc = Arc::clone(&svc);
            async move {
                let mut cursor = SyncCursor::new();
                let session = PrintControlSession::from_stream(
                    client2,
                    local_pair_peer(),
                    &PeerAuthPolicy::default(),
                    svc,
                    PermReportHandle::new(),
                    &mut cursor,
                )
                .await?;
                session.run(&mut cursor, &mut rx).await
            }
        });
        let hello = read_frame(&mut hub2).await?.ok_or("missing hello2")?;
        write_frame(
            &mut hub2,
            &json!({ "type": "res", "id": hello["id"], "ok": true, "result": valid_hello_ok(7, MAX_FRAME_BYTES) }),
        )
        .await?;
        let reg = read_frame(&mut hub2).await?.ok_or("missing reg2")?;
        write_frame(
            &mut hub2,
            &json!({ "type": "res", "id": reg["id"], "ok": true, "result": valid_register_ok() }),
        )
        .await?;
        // Drain initial state.publish frames until events.subscribe arrives.
        let sub_id = loop {
            let f = read_frame(&mut hub2).await?.ok_or("missing sub req")?;
            if f["type"] == "req" && f["method"] == "events.subscribe" {
                break f["id"].as_u64().ok_or("missing id")?;
            }
        };
        write_frame(
            &mut hub2,
            &json!({
                "type": "res",
                "id": sub_id,
                "ok": false,
                "error": { "code": "UNAUTHORIZED", "message": "peer revoked" }
            }),
        )
        .await?;
        let run_res = tokio::time::timeout(Duration::from_secs(2), sess_task).await??;
        assert!(
            matches!(run_res, Err(DaemonError::SecurityHalted(_))),
            "expected SecurityHalted on Unauthorized ResErr, got {run_res:?}"
        );
        Ok(())
    }
}
