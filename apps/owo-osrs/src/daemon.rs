// SPDX-License-Identifier: Apache-2.0

//! Outbound-only `AF_UNIX` `owod` v2 daemon session (`u32 BE` length-prefixed JSON):
//! verified `owo-ctl` transport connect (`0700`/`0600` modes, symlink refusal, `SO_NOSIGPIPE`,
//! `getpeereid`/`LOCAL_PEERTOKEN`/Team-ID peer auth, cold-`launchd` post-`hello` re-verification,
//! terminal `SecurityHalted`) -> `hello` -> `config.get` -> `events.subscribe` (`config.changed`)
//! -> `service.register` -> `state.publish` -> concurrent `service.call` + reactive
//! `events.emit` / `state.publish` / live `config.changed` loop.

use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::client::{SyncCursor, SyncStep};
use owo_ctl::clock::{Clock, UptimeClock};
use owo_ctl::error::{CtlError, ErrorCode, ErrorObject};
use owo_ctl::model::{
    ClientIdentity, ConfigGetResult, Envelope, EventEmitParams,
    EventSubscribeParams, HelloParams, HubDrainingParams, PeerRole, RegisterParams,
    StatePublishParams,
};
use owo_ctl::operate::{
    ConfigApplyTracker, ForwardedServiceCall, IdempotencyDecision, IdempotencyReservation,
    IdempotencyTable,
};
use owo_ctl::peer::{PeerAuthPolicy, VerifiedPeer};
use owo_ctl::{
    BackoffConfig, DEFAULT_DRAIN_RECONNECT_MS, MAX_INFLIGHT_REQUESTS, ReconnectMachine,
    is_conflict_error, is_security_error, parse_hub_draining_reconnect_ms,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::ctl_transport::{
    EnvelopeReader, MAX_FRAME_BYTES, OWO_CTL_PROTOCOL, connect_verified_async,
    default_peer_auth_policy_async, drain_unexpected_stream_open, reverify_post_hello_peer_async,
    write_envelope,
};
use crate::error::DaemonError;
use crate::service::{OsrsService, OutgoingEvent, osrs_ability_manifest};
use crate::state::{OSRS_SERVICE_ID, OSRS_SESSION_STATE_KEY, OsrsSessionState};

pub use crate::ctl_transport::{default_peer_auth_policy, resolve_socket_path};

/// Backoff configuration alias backed directly by [`owo_ctl::BackoffConfig`].
pub type ReconnectConfig = BackoffConfig;

const OWO_CTL_CAPABILITIES: [&str; 3] = ["commands", "events.emit", "state.publish"];
const MAX_ERROR_MESSAGE_BYTES: usize = 1_024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const OUTBOUND_QUEUE_CAP: usize = 64;
const MIN_DRAIN_RECONNECT_MS: u64 = 10;
const MAX_DRAIN_RECONNECT_MS: u64 = 10_000;

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Session termination outcome returned by [`run_daemon_session_io`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionOutcome {
    Shutdown,
    Draining { reconnect_after_ms: u64 },
    Disconnected,
}

/// Observable handshake and live config-sync diagnostics for a daemon session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionDiagnostics {
    pub handshaken: bool,
    pub config_synced: bool,
    pub config_subscribed: bool,
    pub applied_config_rev: Option<u64>,
    pub config_reload_errors: u64,
}

/// Typed `config.get` response snapshot supporting both `owo_ctl::ConfigGetResult` and
/// `owod`'s live `{ config_rev, config }` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedConfigSnapshot {
    config: Map<String, Value>,
    config_rev: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LiveConfigGetResult {
    config: Map<String, Value>,
    #[serde(default)]
    config_rev: Option<u64>,
    #[serde(default)]
    generation: Option<u64>,
}

fn to_params_map<T: Serialize>(params: &T) -> Result<Map<String, Value>, DaemonError> {
    match serde_json::to_value(params)? {
        Value::Object(map) => Ok(map),
        _ => Err(DaemonError::Protocol(
            "expected protocol params to serialize as a JSON object".to_owned(),
        )),
    }
}

fn capabilities_vec() -> Vec<String> {
    OWO_CTL_CAPABILITIES
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

fn build_hello_params(pid: u32, version: &str, instance_id: &str) -> HelloParams {
    HelloParams {
        protocol: OWO_CTL_PROTOCOL.to_owned(),
        protocol_version: owo_ctl::PROTOCOL_VERSION,
        min_protocol_version: owo_ctl::MIN_PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: u32::try_from(MAX_FRAME_BYTES).unwrap_or(u32::MAX),
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some(OSRS_SERVICE_ID.to_owned()),
            version: version.to_owned(),
            pid,
            instance_id: instance_id.to_owned(),
        },
        capabilities: capabilities_vec(),
        features: vec![owo_ctl::FEATURE_CALLER_IDENTITY.to_owned()],
        required_features: Vec::new(),
    }
}

fn build_register_params(pid: u32, version: &str) -> RegisterParams {
    RegisterParams {
        service_id: OSRS_SERVICE_ID.to_owned(),
        version: version.to_owned(),
        pid,
        host_id: None,
        capabilities: capabilities_vec(),
        abilities: osrs_ability_manifest(),
        extra: Map::new(),
    }
}

fn build_state_publish_envelope(payload: Map<String, Value>) -> Result<Envelope, DaemonError> {
    let params = StatePublishParams {
        service_id: OSRS_SERVICE_ID.to_owned(),
        key: OSRS_SESSION_STATE_KEY.to_owned(),
        summary_state: None,
        payload,
        host_id: None,
    };
    params.validate()?;
    Ok(Envelope::Notify {
        method: "state.publish".to_owned(),
        seq: None,
        ts_ms: None,
        params: to_params_map(&params)?,
    })
}

fn build_event_emit_envelope(evt: &OutgoingEvent) -> Result<Envelope, DaemonError> {
    let params = EventEmitParams {
        topic: evt.topic.clone(),
        source_service: OSRS_SERVICE_ID.to_owned(),
        payload: evt.payload.clone(),
        hub_epoch: None,
        seq: None,
        origin_host: None,
        hop_count: None,
    };
    params.validate()?;
    Ok(Envelope::Notify {
        method: "events.emit".to_owned(),
        seq: None,
        ts_ms: None,
        params: to_params_map(&params)?,
    })
}

fn build_event_subscribe_params(
    topics: Vec<String>,
    cursor: &SyncCursor,
) -> EventSubscribeParams {
    let active_epoch = cursor.hub_epoch();
    let since_seq = cursor.since_seq_for_epoch(active_epoch);
    EventSubscribeParams {
        topics,
        hub_epoch: since_seq.and(active_epoch),
        since_seq,
        extra: Map::new(),
    }
}

fn build_applied_config_envelope(
    tracker: &ConfigApplyTracker,
) -> Result<Envelope, DaemonError> {
    let params = tracker.state_publish_params(OSRS_SERVICE_ID)?;
    Ok(Envelope::Notify {
        method: "state.publish".to_owned(),
        seq: None,
        ts_ms: None,
        params: to_params_map(&params)?,
    })
}

fn build_error_envelope(id: u64, code: ErrorCode, message: &str) -> Envelope {
    Envelope::ResErr {
        id,
        error: ErrorObject::new(code, truncate_error_message(message)),
    }
}

fn parse_service_call_params(mut params: Map<String, Value>) -> Result<ForwardedServiceCall, CtlError> {
    if let Some(Value::String(raw_action)) = params.get("action")
        && let Some(stripped) = raw_action.strip_prefix("osrs.")
    {
        params.insert("action".to_owned(), Value::String(stripped.to_owned()));
    }
    let parsed = ForwardedServiceCall::from_params_map(params)?;
    if parsed.service_id != OSRS_SERVICE_ID {
        return Err(CtlError::InvalidParams(format!(
            "unexpected service_id '{}' routed to '{OSRS_SERVICE_ID}'",
            parsed.service_id
        )));
    }
    Ok(parsed)
}

fn parse_config_get_result(result: &Map<String, Value>) -> Result<ParsedConfigSnapshot, CtlError> {
    if result.contains_key("file") && result.contains_key("blake3") {
        let canonical: ConfigGetResult =
            serde_json::from_value(Value::Object(result.clone())).map_err(|err| {
                CtlError::InvalidParams(format!("malformed config.get canonical payload: {err}"))
            })?;
        return Ok(ParsedConfigSnapshot {
            config: canonical.config,
            config_rev: Some(canonical.generation),
        });
    }
    let live: LiveConfigGetResult =
        serde_json::from_value(Value::Object(result.clone())).map_err(|err| {
            CtlError::InvalidParams(format!("malformed config.get response payload: {err}"))
        })?;
    Ok(ParsedConfigSnapshot {
        config: live.config,
        config_rev: live.config_rev.or(live.generation),
    })
}

fn parse_hub_draining_delay_ms(params: &Map<String, Value>) -> u64 {
    if let Ok(typed) = serde_json::from_value::<HubDrainingParams>(Value::Object(params.clone())) {
        return typed
            .reconnect_after_ms
            .clamp(MIN_DRAIN_RECONNECT_MS, MAX_DRAIN_RECONNECT_MS);
    }
    if params.contains_key("reconnect_after_ms") {
        return parse_hub_draining_reconnect_ms(params);
    }
    if let Some(ms) = params.get("reconnect_ms").and_then(Value::as_u64) {
        return ms.clamp(MIN_DRAIN_RECONNECT_MS, MAX_DRAIN_RECONNECT_MS);
    }
    DEFAULT_DRAIN_RECONNECT_MS
}

fn compute_drain_wait(machine: &mut ReconnectMachine, reconnect_after_ms: u64) -> Duration {
    let base = Duration::from_millis(
        reconnect_after_ms.clamp(MIN_DRAIN_RECONNECT_MS, MAX_DRAIN_RECONNECT_MS),
    );
    let jitter = machine.next_wake_jitter().unwrap_or(Duration::ZERO);
    base.saturating_add(jitter)
}

fn generate_instance_id(pid: u32) -> String {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{OSRS_SERVICE_ID}-{pid}-{ts_ms:x}-{seq}")
}

fn reconnect_seed() -> u64 {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos() & u128::from(u64::MAX)).unwrap_or(0))
        .unwrap_or(0);
    ts_ns ^ (u64::from(std::process::id()) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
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

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|&v| v).await;
}

/// Transport-level hooks invoked on the underlying stream for post-`hello` peer re-verification
/// and unexpected `stream.open` `SCM_RIGHTS` FD draining.
pub(crate) trait SessionStreamHooks<S> {
    fn on_post_hello(&self, stream: &S) -> impl Future<Output = Result<(), DaemonError>> + Send;

    fn on_stream_open(
        &self,
        stream: &S,
        params: Map<String, Value>,
    ) -> impl Future<Output = Result<(), DaemonError>> + Send;
}

impl<S: Sync> SessionStreamHooks<S> for () {
    async fn on_post_hello(&self, _stream: &S) -> Result<(), DaemonError> {
        Ok(())
    }

    async fn on_stream_open(
        &self,
        _stream: &S,
        _params: Map<String, Value>,
    ) -> Result<(), DaemonError> {
        Ok(())
    }
}

struct UnixSessionHooks {
    peer_ctx: Option<(VerifiedPeer, PeerAuthPolicy)>,
}

impl SessionStreamHooks<UnixStream> for UnixSessionHooks {
    async fn on_post_hello(&self, stream: &UnixStream) -> Result<(), DaemonError> {
        if let Some((ref initial_peer, ref policy)) = self.peer_ctx {
            let _ = reverify_post_hello_peer_async(stream, initial_peer, policy).await?;
        }
        Ok(())
    }

    async fn on_stream_open(
        &self,
        stream: &UnixStream,
        params: Map<String, Value>,
    ) -> Result<(), DaemonError> {
        drain_unexpected_stream_open(stream, params).await
    }
}

async fn send_request_expect_ok<S, H>(
    reader: &mut EnvelopeReader,
    stream: &mut S,
    id: u64,
    method: &str,
    params: Map<String, Value>,
    hooks: &H,
) -> Result<Map<String, Value>, DaemonError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: SessionStreamHooks<S>,
{
    let req = Envelope::Req {
        id,
        method: method.to_owned(),
        params,
    };
    write_envelope(stream, &req).await?;
    loop {
        let env = reader
            .next_envelope(stream)
            .await?
            .ok_or_else(|| DaemonError::Protocol(format!("EOF waiting for '{method}' response")))?;
        match env {
            Envelope::Ping { ts_ms } => {
                write_envelope(stream, &Envelope::Pong { ts_ms }).await?;
            }
            Envelope::Notify {
                method: notify_method,
                params: notify_params,
                ..
            } => {
                if notify_method == "stream.open" {
                    hooks.on_stream_open(stream, notify_params).await?;
                }
            }
            Envelope::ResOk {
                id: resp_id,
                result,
            } if resp_id == id => {
                return Ok(result);
            }
            Envelope::ResErr {
                id: resp_id,
                error,
            } if resp_id == id => {
                return Err(CtlError::Remote(error).into());
            }
            other => {
                return Err(DaemonError::Protocol(format!(
                    "unexpected frame waiting for '{method}' (id={id}): {other:?}"
                )));
            }
        }
    }
}

async fn perform_handshake<S, H>(
    reader: &mut EnvelopeReader,
    stream: &mut S,
    service: &Arc<OsrsService>,
    diagnostics: &mut SessionDiagnostics,
    cursor: &mut SyncCursor,
    config_tracker: &mut ConfigApplyTracker,
    hooks: &H,
) -> Result<(watch::Receiver<OsrsSessionState>, Map<String, Value>), DaemonError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: SessionStreamHooks<S>,
{
    let pid = std::process::id();
    let version = env!("CARGO_PKG_VERSION");
    let instance_id = generate_instance_id(pid);

    let hello_params = build_hello_params(pid, version, &instance_id);
    hello_params.validate()?;

    // Client request IDs must be strictly odd (1, 3, 5, 7, ...) per owo-ctl v2 parity rules.
    let hello_res = send_request_expect_ok(
        reader,
        stream,
        1,
        "hello",
        to_params_map(&hello_params)?,
        hooks,
    )
    .await?;
    if let Some(epoch) = hello_res.get("hub_epoch").and_then(Value::as_u64) {
        let _ = cursor.on_reconnect(Some(epoch));
    }

    hooks.on_post_hello(stream).await?;

    // Fetch `osrs.*` config overrides and subscribe to `config.changed` BEFORE `service.register`
    // so no inbound `service.call` can race ahead of handshake responses. Only non-security remote
    // RPC rejections degrade cleanly; security, I/O, framing, JSON, and protocol errors fail closed.
    let mut initial_cfg_err: Option<String> = None;
    match send_request_expect_ok(reader, stream, 3, "config.get", Map::new(), hooks).await {
        Ok(result) => {
            if let Err(err) = apply_config_get_result(service, &result, diagnostics, "initial") {
                initial_cfg_err = Some(err);
            }
        }
        Err(DaemonError::Ctl(CtlError::Remote(remote_err))) => {
            diagnostics.config_synced = false;
            initial_cfg_err = Some(format!(
                "{}: {}",
                remote_err.code.as_str(),
                remote_err.message
            ));
            eprintln!(
                "owo-osrsd: initial config.get degraded ({}: {}); retaining default config",
                remote_err.code.as_str(),
                remote_err.message
            );
        }
        Err(err) => return Err(err),
    }

    let subscribe_params = build_event_subscribe_params(vec!["config.changed".to_owned()], cursor);
    subscribe_params.validate()?;
    match send_request_expect_ok(
        reader,
        stream,
        5,
        "events.subscribe",
        to_params_map(&subscribe_params)?,
        hooks,
    )
    .await
    {
        Ok(sub_res) => {
            diagnostics.config_subscribed = true;
            let resync_req = sub_res
                .get("resync_required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let epoch = sub_res
                .get("hub_epoch")
                .and_then(Value::as_u64)
                .or_else(|| cursor.hub_epoch());
            let seq = sub_res.get("seq").and_then(Value::as_u64);
            if resync_req {
                // Re-fetch config after gap/epoch rollover so writes committed during disconnect
                // or between initial config.get and events.subscribe are applied cleanly (`F-15`).
                if let Ok(resynced) =
                    send_request_expect_ok(reader, stream, 9, "config.get", Map::new(), hooks).await
                {
                    if let Err(err) =
                        apply_config_get_result(service, &resynced, diagnostics, "resync")
                    {
                        initial_cfg_err = Some(err);
                    } else {
                        initial_cfg_err = None;
                        cursor.clear_resync();
                    }
                }
            } else {
                if sub_res
                    .get("replayed_events")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|ev| {
                            ev.get("topic").and_then(Value::as_str) == Some("config.changed")
                        })
                    })
                    && let Ok(resynced) =
                        send_request_expect_ok(reader, stream, 9, "config.get", Map::new(), hooks)
                            .await
                {
                    let _ = apply_config_get_result(service, &resynced, diagnostics, "replay");
                }
                cursor.observe_snapshot(epoch, seq);
            }
        }
        Err(DaemonError::Ctl(CtlError::Remote(remote_err))) => {
            diagnostics.config_subscribed = false;
            eprintln!(
                "owo-osrsd: initial events.subscribe degraded ({}: {}); live config reloads unavailable",
                remote_err.code.as_str(),
                remote_err.message
            );
        }
        Err(err) => return Err(err),
    }

    let register_params = build_register_params(pid, version);
    register_params.validate()?;
    let _ = send_request_expect_ok(
        reader,
        stream,
        7,
        "service.register",
        to_params_map(&register_params)?,
        hooks,
    )
    .await?;

    let mut state_rx = service.state_receiver();
    let _ = state_rx.borrow_and_update();
    let initial_payload = service.current_session_payload();
    write_envelope(stream, &build_state_publish_envelope(initial_payload.clone())?).await?;

    if let Some(rev) = diagnostics.applied_config_rev {
        let _ = config_tracker.record_applied(rev);
        write_envelope(stream, &build_applied_config_envelope(config_tracker)?).await?;
    } else if let Some(err_msg) = initial_cfg_err {
        let _ = config_tracker.record_apply_error(None, &err_msg);
        write_envelope(stream, &build_applied_config_envelope(config_tracker)?).await?;
    }

    Ok((state_rx, initial_payload))
}

fn apply_config_get_result(
    service: &Arc<OsrsService>,
    result: &Map<String, Value>,
    diagnostics: &mut SessionDiagnostics,
    context: &str,
) -> Result<Option<u64>, String> {
    match parse_config_get_result(result) {
        Ok(snapshot) => {
            service.apply_owod_config(&snapshot.config);
            diagnostics.config_synced = true;
            if snapshot.config_rev.is_some() {
                diagnostics.applied_config_rev = snapshot.config_rev;
            }
            Ok(snapshot.config_rev)
        }
        Err(err) => {
            diagnostics.config_reload_errors = diagnostics.config_reload_errors.saturating_add(1);
            eprintln!("owo-osrsd: {context} config.get response malformed ({err}); retaining previous config");
            Err(err.to_string())
        }
    }
}

fn config_changed_touches_osrs(method: &str, params: &Map<String, Value>) -> bool {
    let Some(payload) = owo_ctl::extract_config_changed_payload(method, params) else {
        return false;
    };
    changed_keys_touch_osrs(payload)
}

fn changed_keys_touch_osrs(payload: &Map<String, Value>) -> bool {
    let Some(keys) = payload.get("changed_keys").and_then(Value::as_array) else {
        return true;
    };
    keys.iter()
        .filter_map(Value::as_str)
        .any(|k| k.starts_with("osrs."))
}

/// Runs `service.shutdown_child()` while reliably draining any queued `osrs.cmd.close` events
/// onto `stream` (with bounded write timeouts) before closing the socket.
async fn shutdown_session_and_drain<S: AsyncWrite + Unpin>(
    service: &Arc<OsrsService>,
    stream: &mut S,
    evt_rx: &mut mpsc::Receiver<OutgoingEvent>,
) {
    let svc = Arc::clone(service);
    let mut shutdown_task = tokio::spawn(async move {
        svc.shutdown_child().await;
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        tokio::select! {
            biased;
            Some(evt) = evt_rx.recv() => {
                if let Ok(env) = build_event_emit_envelope(&evt) {
                    let _ = tokio::time::timeout(
                        SHUTDOWN_WRITE_TIMEOUT,
                        write_envelope(stream, &env),
                    )
                    .await;
                }
            }
            _ = &mut shutdown_task => break,
            _ = tokio::time::sleep_until(deadline) => {
                shutdown_task.abort();
                break;
            }
        }
    }

    // Drain any final queued `osrs.cmd.close` / `osrs.session.changed` events emitted right before
    // `shutdown_task` completed.
    while let Ok(evt) = evt_rx.try_recv() {
        if let Ok(env) = build_event_emit_envelope(&evt) {
            let _ = tokio::time::timeout(
                SHUTDOWN_WRITE_TIMEOUT,
                write_envelope(stream, &env),
            )
            .await;
        }
    }
    let _ = stream.shutdown().await;
}

async fn send_config_get_request<S: AsyncWrite + Unpin>(
    stream: &mut S,
    next_client_req_id: &mut u64,
    pending_config_get_id: &mut Option<u64>,
) -> Result<(), DaemonError> {
    let req_id = *next_client_req_id;
    *next_client_req_id = next_client_req_id.saturating_add(2);
    *pending_config_get_id = Some(req_id);
    let req = Envelope::Req {
        id: req_id,
        method: "config.get".to_owned(),
        params: Map::new(),
    };
    write_envelope(stream, &req).await
}

#[cfg(test)]
pub(crate) async fn run_daemon_session_io<S, H>(
    stream: S,
    service: &Arc<OsrsService>,
    shutdown: &mut watch::Receiver<bool>,
    diagnostics: &mut SessionDiagnostics,
    hooks: &H,
) -> Result<SessionOutcome, DaemonError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: SessionStreamHooks<S>,
{
    let mut cursor = SyncCursor::new();
    let idempotency = Arc::new(Mutex::new(IdempotencyTable::default()));
    run_daemon_session_io_with_state(
        stream,
        service,
        shutdown,
        diagnostics,
        &mut cursor,
        &idempotency,
        hooks,
    )
    .await
}

pub(crate) async fn run_daemon_session_io_with_state<S, H>(
    mut stream: S,
    service: &Arc<OsrsService>,
    shutdown: &mut watch::Receiver<bool>,
    diagnostics: &mut SessionDiagnostics,
    cursor: &mut SyncCursor,
    idempotency: &Arc<Mutex<IdempotencyTable>>,
    hooks: &H,
) -> Result<SessionOutcome, DaemonError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: SessionStreamHooks<S>,
{
    if *shutdown.borrow() {
        service.shutdown_child().await;
        return Ok(SessionOutcome::Shutdown);
    }

    let mut reader = EnvelopeReader::new();
    let mut config_tracker = ConfigApplyTracker::new();
    let (mut state_rx, mut last_published) = tokio::select! {
        biased;
        () = wait_shutdown(shutdown) => {
            service.shutdown_child().await;
            let _ = stream.shutdown().await;
            return Ok(SessionOutcome::Shutdown);
        }
        res = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            perform_handshake(
                &mut reader,
                &mut stream,
                service,
                diagnostics,
                cursor,
                &mut config_tracker,
                hooks,
            ),
        ) => {
            res.map_err(|_| DaemonError::Protocol("owod handshake timed out".to_owned()))??
        }
    };
    diagnostics.handshaken = true;

    let (evt_tx, mut evt_rx) = mpsc::channel::<OutgoingEvent>(OUTBOUND_QUEUE_CAP);
    let (res_tx, mut res_rx) = mpsc::channel::<Envelope>(OUTBOUND_QUEUE_CAP);
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS));
    let mut next_client_req_id: u64 = 9;
    let mut pending_config_get_id: Option<u64> = None;
    let mut config_reload_dirty = false;
    service.attach_event_sink(evt_tx);

    let outcome = loop {
        tokio::select! {
            biased;
            () = wait_shutdown(shutdown) => {
                shutdown_session_and_drain(service, &mut stream, &mut evt_rx).await;
                break Ok(SessionOutcome::Shutdown);
            }
            Some(evt) = evt_rx.recv() => {
                let env = match build_event_emit_envelope(&evt) {
                    Ok(env) => env,
                    Err(err) => {
                        eprintln!("owo-osrsd: skipping invalid outbound event '{}': {err}", evt.topic);
                        continue;
                    }
                };
                if let Err(err) = write_envelope(&mut stream, &env).await {
                    break Err(err);
                }
            }
            Some(res_env) = res_rx.recv() => {
                if let Err(err) = write_envelope(&mut stream, &res_env).await {
                    break Err(err);
                }
            }
            state_res = state_rx.changed() => {
                if state_res.is_ok() {
                    let next_payload = service.current_session_payload();
                    if next_payload != last_published {
                        let env = match build_state_publish_envelope(next_payload.clone()) {
                            Ok(env) => env,
                            Err(err) => break Err(err),
                        };
                        if let Err(err) = write_envelope(&mut stream, &env).await {
                            break Err(err);
                        }
                        last_published = next_payload;
                    }
                }
            }
            env_res = reader.next_envelope(&mut stream) => {
                let env = match env_res {
                    Ok(Some(e)) => e,
                    Ok(None) => break Ok(SessionOutcome::Disconnected),
                    Err(err) => break Err(err),
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        if let Err(err) = write_envelope(&mut stream, &Envelope::Pong { ts_ms }).await {
                            break Err(err);
                        }
                    }
                    Envelope::ResOk { id, result } => {
                        if pending_config_get_id == Some(id) {
                            pending_config_get_id = None;
                            let apply_res =
                                apply_config_get_result(service, &result, diagnostics, "live");
                            if config_reload_dirty {
                                config_reload_dirty = false;
                                if let Err(err) = send_config_get_request(
                                    &mut stream,
                                    &mut next_client_req_id,
                                    &mut pending_config_get_id,
                                )
                                .await
                                {
                                    break Err(err);
                                }
                            } else {
                                match apply_res {
                                    Ok(Some(rev)) => {
                                        cursor.clear_resync();
                                        let _ = config_tracker.record_applied(rev);
                                        if let Ok(env) =
                                            build_applied_config_envelope(&config_tracker)
                                            && let Err(err) = write_envelope(&mut stream, &env).await
                                        {
                                            break Err(err);
                                        }
                                    }
                                    Ok(None) => {
                                        cursor.clear_resync();
                                    }
                                    Err(err_msg) => {
                                        let _ = config_tracker.record_apply_error(None, &err_msg);
                                        if let Ok(env) =
                                            build_applied_config_envelope(&config_tracker)
                                            && let Err(err) = write_envelope(&mut stream, &env).await
                                        {
                                            break Err(err);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Envelope::ResErr { id, error } => {
                        if pending_config_get_id == Some(id) {
                            pending_config_get_id = None;
                            let ctl = CtlError::Remote(error);
                            if is_security_error(&ctl) {
                                break Err(DaemonError::SecurityHalted(ctl));
                            }
                            diagnostics.config_reload_errors =
                                diagnostics.config_reload_errors.saturating_add(1);
                            eprintln!(
                                "owo-osrsd: live config.get failed ({ctl}); retaining previous config"
                            );
                            let _ = config_tracker.record_apply_error(None, &ctl.to_string());
                            if let Ok(env) = build_applied_config_envelope(&config_tracker)
                                && let Err(err) = write_envelope(&mut stream, &env).await
                            {
                                break Err(err);
                            }
                            if config_reload_dirty {
                                config_reload_dirty = false;
                                if let Err(err) = send_config_get_request(
                                    &mut stream,
                                    &mut next_client_req_id,
                                    &mut pending_config_get_id,
                                )
                                .await
                                {
                                    break Err(err);
                                }
                            }
                        }
                    }
                    Envelope::Notify {
                        method,
                        seq,
                        params,
                        ..
                    } => {
                        let sync = cursor.observe_notify(&method, seq, &params);
                        if matches!(sync, SyncStep::Stale)
                            && !matches!(
                                method.as_str(),
                                "stream.open" | "hub.draining" | "lifecycle.quit"
                            )
                        {
                            continue;
                        }
                        if matches!(sync, SyncStep::ResyncRequired) && method != "stream.open" {
                            if pending_config_get_id.is_none() {
                                if let Err(err) = send_config_get_request(
                                    &mut stream,
                                    &mut next_client_req_id,
                                    &mut pending_config_get_id,
                                )
                                .await
                                {
                                    break Err(err);
                                }
                            } else {
                                config_reload_dirty = true;
                            }
                        }
                        match method.as_str() {
                            "stream.open" => {
                                if let Err(err) = hooks.on_stream_open(&stream, params).await {
                                    break Err(err);
                                }
                            }
                            "event.emit" | "events.emit" | "config.changed" => {
                                if config_changed_touches_osrs(&method, &params) {
                                    if pending_config_get_id.is_none() {
                                        if let Err(err) = send_config_get_request(
                                            &mut stream,
                                            &mut next_client_req_id,
                                            &mut pending_config_get_id,
                                        )
                                        .await
                                        {
                                            break Err(err);
                                        }
                                    } else {
                                        config_reload_dirty = true;
                                    }
                                } else if let Some(rev) =
                                    owo_ctl::extract_config_changed_payload(&method, &params)
                                        .and_then(|p| p.get("config_rev"))
                                        .and_then(Value::as_u64)
                                    && config_tracker
                                        .record_unrelated_rev_if_clean(rev)
                                        .is_some()
                                {
                                    diagnostics.applied_config_rev = Some(rev);
                                    if let Ok(env) = build_applied_config_envelope(&config_tracker)
                                        && let Err(err) = write_envelope(&mut stream, &env).await
                                    {
                                        break Err(err);
                                    }
                                }
                            }
                            "hub.draining" => {
                                let reconnect_after_ms = parse_hub_draining_delay_ms(&params);
                                break Ok(SessionOutcome::Draining { reconnect_after_ms });
                            }
                            "lifecycle.quit" => {
                                shutdown_session_and_drain(service, &mut stream, &mut evt_rx).await;
                                break Ok(SessionOutcome::Shutdown);
                            }
                            _ => {}
                        }
                    }
                    Envelope::Req { id, method, params } => {
                        if method == "service.call" {
                            let call = match parse_service_call_params(params) {
                                Ok(call) => call,
                                Err(err) => {
                                    let msg = err.to_string();
                                    let env = build_error_envelope(id, ErrorCode::InvalidParams, &msg);
                                    if let Err(write_err) = write_envelope(&mut stream, &env).await {
                                        break Err(write_err);
                                    }
                                    continue;
                                }
                            };

                            let Ok(permit) = Arc::clone(&inflight).try_acquire_owned() else {
                                let env = build_error_envelope(
                                    id,
                                    ErrorCode::TooManyInflight,
                                    "too many concurrent in-flight service.call requests",
                                );
                                if let Err(err) = write_envelope(&mut stream, &env).await {
                                    break Err(err);
                                }
                                continue;
                            };

                            let svc = Arc::clone(service);
                            let idem = Arc::clone(idempotency);
                            let tx = res_tx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let clock = UptimeClock::new();
                                let now_ms = clock.now_ms();
                                enum BeginAction {
                                    Run(Option<IdempotencyReservation>),
                                    Reply(Envelope),
                                }
                                let action = if let Some(key) = call.idempotency_key.as_deref() {
                                    let mut guard =
                                        idem.lock().unwrap_or_else(PoisonError::into_inner);
                                    match guard.begin(
                                        &call.caller_identity(),
                                        &call.action,
                                        key,
                                        &call.arguments,
                                        now_ms,
                                    ) {
                                        IdempotencyDecision::Execute(tok) => {
                                            BeginAction::Run(Some(tok))
                                        }
                                        IdempotencyDecision::ReplayOk(cached) => {
                                            BeginAction::Reply(Envelope::ResOk {
                                                id,
                                                result: cached,
                                            })
                                        }
                                        IdempotencyDecision::ReplayErr(err_obj)
                                        | IdempotencyDecision::Conflict(err_obj)
                                        | IdempotencyDecision::InFlight(err_obj) => {
                                            BeginAction::Reply(Envelope::ResErr {
                                                id,
                                                error: err_obj,
                                            })
                                        }
                                    }
                                } else {
                                    BeginAction::Run(None)
                                };
                                let token = match action {
                                    BeginAction::Run(tok) => tok,
                                    BeginAction::Reply(early) => {
                                        let _ = tx.send(early).await;
                                        return;
                                    }
                                };
                                // RAII drop guard releases the InFlight reservation if this task
                                // is cancelled/aborted or panics before completion (`F-09`).
                                let mut abort_guard =
                                    owo_ctl::IdempotencyAbortGuard::new(Arc::clone(&idem), token);
                                let outcome = svc.handle_call(&call.action, &call.arguments).await;
                                let done_ms = clock.now_ms();
                                let resp = match outcome {
                                    Ok(result) => {
                                        abort_guard.complete_ok(result.clone(), done_ms);
                                        Envelope::ResOk { id, result }
                                    }
                                    Err(err) => {
                                        let msg = err.to_string();
                                        let err_obj = ErrorObject::new(
                                            err.code(),
                                            truncate_error_message(&msg),
                                        );
                                        abort_guard.complete_err(err_obj.clone(), done_ms);
                                        Envelope::ResErr { id, error: err_obj }
                                    }
                                };
                                let _ = tx.send(resp).await;
                            });
                        } else {
                            let msg = format!("unsupported inbound method '{method}'");
                            let env = build_error_envelope(id, ErrorCode::MethodNotFound, &msg);
                            if let Err(err) = write_envelope(&mut stream, &env).await {
                                break Err(err);
                            }
                        }
                    }
                    Envelope::Pong { .. } | _ => {}
                }
            }
        }
    };

    service.on_owod_disconnected();
    outcome
}

async fn run_daemon_session_unix(
    stream: UnixStream,
    service: &Arc<OsrsService>,
    peer_ctx: Option<(&VerifiedPeer, &PeerAuthPolicy)>,
    shutdown: &mut watch::Receiver<bool>,
    diagnostics: &mut SessionDiagnostics,
    cursor: &mut SyncCursor,
    idempotency: &Arc<Mutex<IdempotencyTable>>,
) -> Result<SessionOutcome, DaemonError> {
    let hooks = UnixSessionHooks {
        peer_ctx: peer_ctx.map(|(peer, policy)| (peer.clone(), policy.clone())),
    };
    run_daemon_session_io_with_state(
        stream,
        service,
        shutdown,
        diagnostics,
        cursor,
        idempotency,
        &hooks,
    )
    .await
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

/// Connects outbound-only to `socket_path` with verified `owo-ctl` transport + build peer auth
/// and jittered `owo_ctl::ReconnectMachine` reconnection until `shutdown` fires, `CONFLICT`
/// exits cleanly, or a security violation halts without retry.
pub async fn connect_and_run_with_shutdown(
    socket_path: &Path,
    service: Arc<OsrsService>,
    config: ReconnectConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    let policy = default_peer_auth_policy_async().await?;
    connect_and_run_with_shutdown_and_policy(socket_path, service, config, policy, shutdown).await
}

/// Connects outbound-only to `socket_path` using an explicit [`PeerAuthPolicy`].
pub async fn connect_and_run_with_shutdown_and_policy(
    socket_path: &Path,
    service: Arc<OsrsService>,
    config: ReconnectConfig,
    policy: PeerAuthPolicy,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    owo_ctl::transport::validate_socket_path(socket_path)?;
    service.set_socket_path(socket_path.to_path_buf());
    let mut machine = ReconnectMachine::new(config, reconnect_seed());
    let mut cursor = SyncCursor::new();
    let idempotency = Arc::new(Mutex::new(IdempotencyTable::default()));

    let final_res = loop {
        if *shutdown.borrow() || machine.is_security_halted() {
            break Ok(());
        }

        machine.on_connect_start();
        let (stream, peer) = tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => break Ok(()),
            res = connect_verified_async(socket_path, &policy) => match res {
                Ok(pair) => {
                    machine.on_transport_connected();
                    pair
                }
                Err(err) if err.is_security_halted() => {
                    machine.on_security_halt();
                    eprintln!(
                        "owo-osrsd: security halt connecting to {}: {err}",
                        socket_path.display()
                    );
                    break Err(err);
                }
                Err(err) => {
                    let delay = machine.on_failure();
                    eprintln!(
                        "owo-osrsd: connect to {} failed ({err}); retrying in {}ms",
                        socket_path.display(),
                        delay.as_millis()
                    );
                    if sleep_or_shutdown(delay, &mut shutdown).await {
                        break Ok(());
                    }
                    continue;
                }
            }
        };

        let mut diagnostics = SessionDiagnostics::default();
        match run_daemon_session_unix(
            stream,
            &service,
            Some((&peer, &policy)),
            &mut shutdown,
            &mut diagnostics,
            &mut cursor,
            &idempotency,
        )
        .await
        {
            Ok(SessionOutcome::Shutdown) => break Ok(()),
            Ok(SessionOutcome::Draining { reconnect_after_ms }) => {
                if diagnostics.handshaken {
                    machine.on_handshake_complete();
                }
                let wait = compute_drain_wait(&mut machine, reconnect_after_ms);
                eprintln!(
                    "owo-osrsd: hub draining on {}; reconnecting in {}ms",
                    socket_path.display(),
                    wait.as_millis()
                );
                if sleep_or_shutdown(wait, &mut shutdown).await {
                    break Ok(());
                }
            }
            Err(err) if err.is_security_halted() => {
                machine.on_security_halt();
                eprintln!(
                    "owo-osrsd: security halt during owod session on {}: {err}",
                    socket_path.display()
                );
                break Err(err);
            }
            Err(DaemonError::Ctl(ref ctl)) if is_conflict_error(ctl) => {
                eprintln!(
                    "owo-osrsd: duplicate service registration conflict on {}; exiting cleanly ({ctl})",
                    socket_path.display()
                );
                break Ok(());
            }
            outcome => {
                if diagnostics.handshaken {
                    machine.on_handshake_complete();
                }
                let delay = machine.on_failure();
                if let Err(err) = outcome {
                    eprintln!(
                        "owo-osrsd: owod session ended ({err}); reconnecting in {}ms",
                        delay.as_millis()
                    );
                }
                if sleep_or_shutdown(delay, &mut shutdown).await {
                    break Ok(());
                }
            }
        }
    };

    // Always clean up any managed RuneLite process group on daemon exit (shutdown, CONFLICT, or SecurityHalted).
    service.shutdown_child().await;
    final_res
}

fn spawn_shutdown_signal_watcher() -> io::Result<watch::Receiver<bool>> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
        let _ = shutdown_tx.send(true);
    });
    Ok(shutdown_rx)
}

/// Connects outbound-only to `socket_path` over `AF_UNIX`, reconnects with jittered exponential
/// backoff via [`owo_ctl::ReconnectMachine`], and exits cleanly on `SIGTERM` or `SIGINT` after
/// stopping any managed RuneLite process group.
pub async fn connect_and_run(
    socket_path: &Path,
    service: Arc<OsrsService>,
) -> Result<(), DaemonError> {
    let shutdown_rx = spawn_shutdown_signal_watcher()?;
    connect_and_run_with_shutdown(socket_path, service, ReconnectConfig::default(), shutdown_rx)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::LauncherConfig;
    use owo_ctl::model::{HubDrainingReason, HubHandoffMode};
    use owo_ctl::{WAKE_JITTER_MAX_MS, WAKE_JITTER_MIN_MS};
    use serde_json::json;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use tokio::io::duplex;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    async fn complete_mock_handshake<S: AsyncRead + AsyncWrite + Unpin>(
        reader: &mut EnvelopeReader,
        hub: &mut S,
        initial_config_rev: u64,
    ) -> TestResult {
        for (expected_id, expected_method) in [
            (1u64, "hello"),
            (3, "config.get"),
            (5, "events.subscribe"),
            (7, "service.register"),
        ] {
            let env = reader
                .next_envelope(hub)
                .await?
                .ok_or("eof during mock handshake")?;
            match env {
                Envelope::Req { id, method, .. } => {
                    assert_eq!(id, expected_id);
                    assert_eq!(method, expected_method);
                }
                other => return Err(format!("expected Req {expected_method}, got {other:?}").into()),
            }
            let mut result = Map::new();
            if expected_method == "config.get" {
                result.insert("config_rev".to_owned(), Value::from(initial_config_rev));
                result.insert("config".to_owned(), Value::Object(Map::new()));
            }
            write_envelope(
                hub,
                &Envelope::ResOk {
                    id: expected_id,
                    result,
                },
            )
            .await?;
        }
        let state_pub = reader
            .next_envelope(hub)
            .await?
            .ok_or("eof waiting for initial state.publish")?;
        assert!(matches!(
            state_pub,
            Envelope::Notify { ref method, .. } if method == "state.publish"
        ));
        let applied_pub = reader
            .next_envelope(hub)
            .await?
            .ok_or("eof waiting for initial osrs.applied_config state.publish")?;
        assert!(matches!(
            applied_pub,
            Envelope::Notify { ref method, ref params, .. }
                if method == "state.publish"
                && params.get("key").and_then(Value::as_str) == Some("osrs.applied_config")
        ));
        Ok(())
    }

    fn service_call_req(id: u64, action: &str, arguments: Map<String, Value>) -> Result<Envelope, DaemonError> {
        let params = owo_ctl::ServiceCallParams {
            service_id: OSRS_SERVICE_ID.to_owned(),
            action: action.to_owned(),
            arguments,
            timeout_ms: Some(5_000),
            call_stack: vec!["cli".to_owned()],
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        };
        Ok(Envelope::Req {
            id,
            method: "service.call".to_owned(),
            params: to_params_map(&params)?,
        })
    }

    #[test]
    fn hello_and_register_params_conform_to_owod_v2_contract() -> TestResult {
        let hello = build_hello_params(1234, "2.0.0", "osrs-1234-1");
        hello.validate()?;
        let hello_val = serde_json::to_value(&hello)?;
        assert_eq!(hello_val["protocol"], json!("owo-ctl"));
        assert_eq!(hello_val["protocol_version"], json!("2.0.0"));
        assert_eq!(hello_val["role"], json!("product"));
        assert_eq!(hello_val["client"]["service_id"], json!("osrs"));
        assert_eq!(hello_val["client"]["pid"], json!(1234));

        let reg = build_register_params(1234, "2.0.0");
        reg.validate()?;
        let reg_val = serde_json::to_value(&reg)?;
        assert_eq!(reg_val["service_id"], json!("osrs"));
        assert_eq!(reg_val["abilities"]["surfaces"][0]["surface"], json!("osrs"));
        assert_eq!(
            reg_val["abilities"]["surfaces"][0]["supports_capture"],
            json!(true)
        );
        Ok(())
    }

    #[tokio::test]
    async fn security_halted_symlink_socket_halts_immediately_without_retry() -> TestResult {
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owo-osrs-sec-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;

        let real_sock = dir.join("real.sock");
        fs::write(&real_sock, b"")?;
        let sym_sock = dir.join("owod.sock");
        symlink(&real_sock, &sym_sock)?;

        let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
        let (_tx, rx) = watch::channel(false);
        let cfg = ReconnectConfig {
            initial_ms: 30_000,
            max_ms: 60_000,
            jitter_pct: 25,
        };
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            connect_and_run_with_shutdown_and_policy(
                &sym_sock,
                svc,
                cfg,
                PeerAuthPolicy::default(),
                rx,
            ),
        )
        .await?;
        assert!(
            matches!(res, Err(DaemonError::SecurityHalted(_))),
            "expected SecurityHalted on symlink socket, got {res:?}"
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn overlapping_config_changed_coalesces_without_dropping_reload() -> TestResult {
        let (daemon_stream, mut hub_stream) = duplex(16_384);
        let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let svc_clone = Arc::clone(&svc);
        let session_task = tokio::spawn(async move {
            let mut diag = SessionDiagnostics::default();
            let outcome = run_daemon_session_io(
                daemon_stream,
                &svc_clone,
                &mut shutdown_rx,
                &mut diag,
                &(),
            )
            .await;
            (outcome, diag)
        });

        let mut hub_reader = EnvelopeReader::new();
        complete_mock_handshake(&mut hub_reader, &mut hub_stream, 0).await?;

        let mut changed_payload = Map::new();
        changed_payload.insert("changed_keys".to_owned(), json!(["osrs.jre_path"]));
        let cfg_changed = Envelope::Notify {
            method: "events.emit".to_owned(),
            seq: None,
            ts_ms: None,
            params: to_params_map(&EventEmitParams {
                topic: "config.changed".to_owned(),
                source_service: "owod".to_owned(),
                payload: changed_payload,
                hub_epoch: None,
                seq: None,
                origin_host: None,
                hop_count: None,
            })?,
        };

        // 1. Trigger config.changed #1 and observe config.get #1 in flight.
        write_envelope(&mut hub_stream, &cfg_changed).await?;
        let cg1_id = match hub_reader
            .next_envelope(&mut hub_stream)
            .await?
            .ok_or("eof waiting for config.get #1")?
        {
            Envelope::Req { id, method, .. } => {
                assert_eq!(method, "config.get");
                id
            }
            other => return Err(format!("expected config.get #1, got {other:?}").into()),
        };

        // 2. While config.get #1 is in flight, send overlapping config.changed #2.
        write_envelope(&mut hub_stream, &cfg_changed).await?;

        // 3. Answer config.get #1 with v1 path.
        let mut res1 = Map::new();
        res1.insert("config_rev".to_owned(), Value::from(1u64));
        res1.insert(
            "config".to_owned(),
            json!({ "osrs.jre_path": "/nonexistent/osrs-v1/java" }),
        );
        write_envelope(
            &mut hub_stream,
            &Envelope::ResOk {
                id: cg1_id,
                result: res1,
            },
        )
        .await?;

        // 4. Daemon MUST immediately issue follow-up config.get #2.
        let cg2_id = match tokio::time::timeout(
            Duration::from_millis(500),
            hub_reader.next_envelope(&mut hub_stream),
        )
        .await
        .map_err(|_| "timed out waiting for coalesced follow-up config.get #2")??
        .ok_or("eof waiting for config.get #2")?
        {
            Envelope::Req { id, method, .. } => {
                assert_eq!(method, "config.get");
                assert_eq!(id, cg1_id + 2);
                id
            }
            other => return Err(format!("expected config.get #2, got {other:?}").into()),
        };

        // 5. Answer config.get #2 with v2 path.
        let mut res2 = Map::new();
        res2.insert("config_rev".to_owned(), Value::from(2u64));
        res2.insert(
            "config".to_owned(),
            json!({ "osrs.jre_path": "/nonexistent/osrs-v2/java" }),
        );
        write_envelope(
            &mut hub_stream,
            &Envelope::ResOk {
                id: cg2_id,
                result: res2,
            },
        )
        .await?;

        // 6. Prove OsrsService converged to /nonexistent/osrs-v2/java by invoking osrs.launch.
        write_envelope(&mut hub_stream, &service_call_req(20, "osrs.launch", Map::new())?).await?;
        let launch_reply = loop {
            let env = hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof waiting for launch reply")?;
            if let Envelope::ResErr { id: 20, error } = env {
                break error;
            }
        };
        assert!(
            launch_reply.message.contains("/nonexistent/osrs-v2/java"),
            "expected OsrsService to converge to v2 jre_path, got: {}",
            launch_reply.message
        );

        let _ = shutdown_tx.send(true);
        let (outcome, diag) = session_task.await?;
        assert_eq!(outcome?, SessionOutcome::Shutdown);
        assert!(diag.config_synced);
        assert_eq!(diag.applied_config_rev, Some(2));
        Ok(())
    }

    #[tokio::test]
    async fn hub_draining_honors_reconnect_ms_and_canonical_params_without_backoff_escalation()
    -> TestResult {
        // Part A: In-process session handles `{"reconnect_ms": 125}` -> Draining { reconnect_after_ms: 125 }.
        {
            let (daemon_stream, mut hub_stream) = duplex(16_384);
            let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
            let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

            let svc_clone = Arc::clone(&svc);
            let session_task = tokio::spawn(async move {
                let mut diag = SessionDiagnostics::default();
                run_daemon_session_io(
                    daemon_stream,
                    &svc_clone,
                    &mut shutdown_rx,
                    &mut diag,
                    &(),
                )
                .await
            });

            let mut hub_reader = EnvelopeReader::new();
            complete_mock_handshake(&mut hub_reader, &mut hub_stream, 1).await?;

            let mut drain_params = Map::new();
            drain_params.insert("reconnect_ms".to_owned(), Value::from(125u64));
            write_envelope(
                &mut hub_stream,
                &Envelope::Notify {
                    method: "hub.draining".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: drain_params,
                },
            )
            .await?;

            let outcome = session_task.await??;
            assert_eq!(
                outcome,
                SessionOutcome::Draining {
                    reconnect_after_ms: 125
                }
            );
        }

        // Part B: Canonical `HubDrainingParams` (`reconnect_after_ms`) and default fallback.
        let canonical = HubDrainingParams {
            target_version: "2.0.1".to_owned(),
            reason: HubDrainingReason::SelfUpdate,
            deadline_ms: 5_000,
            reconnect_after_ms: 250,
            handoff_mode: HubHandoffMode::LaunchdFd,
            hub_epoch: Some(2),
            seq: Some(7),
        };
        assert_eq!(parse_hub_draining_delay_ms(&to_params_map(&canonical)?), 250);
        assert_eq!(parse_hub_draining_delay_ms(&Map::new()), DEFAULT_DRAIN_RECONNECT_MS);

        // Part C: ReconnectMachine drain wait adds wake jitter without escalating failure attempt counter.
        let mut machine = ReconnectMachine::new(BackoffConfig::default(), 0x5150_6260);
        machine.on_connect_start();
        machine.on_handshake_complete();
        let wait = compute_drain_wait(&mut machine, 125);
        assert_eq!(machine.attempt(), 0, "hub.draining must not escalate backoff");
        assert!(
            wait >= Duration::from_millis(125 + WAKE_JITTER_MIN_MS)
                && wait <= Duration::from_millis(125 + WAKE_JITTER_MAX_MS),
            "expected drain wait in {}..={}ms, got {wait:?}",
            125 + WAKE_JITTER_MIN_MS,
            125 + WAKE_JITTER_MAX_MS
        );
        Ok(())
    }

    #[tokio::test]
    async fn max_inflight_saturation_returns_immediate_too_many_inflight_without_stalling()
    -> TestResult {
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp_home = PathBuf::from(format!("/tmp/owo-osrs-inflight-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_home);
        fs::create_dir_all(&temp_home)?;

        let (daemon_stream, mut hub_stream) = duplex(131_072);
        let svc = Arc::new(
            OsrsService::new(LauncherConfig {
                owo_home: Some(temp_home.clone()),
                ..LauncherConfig::default()
            })
            .with_capture_timeout(Duration::from_secs(10)),
        );
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let svc_clone = Arc::clone(&svc);
        let session_task = tokio::spawn(async move {
            let mut diag = SessionDiagnostics::default();
            run_daemon_session_io(
                daemon_stream,
                &svc_clone,
                &mut shutdown_rx,
                &mut diag,
                &(),
            )
            .await
        });

        let mut hub_reader = EnvelopeReader::new();
        complete_mock_handshake(&mut hub_reader, &mut hub_stream, 1).await?;

        // Mark RuneLite bridge connected so `osrs.capture` awaits pending screenshot responses.
        let mut bridge_args = Map::new();
        bridge_args.insert("bridge_connected".to_owned(), Value::Bool(true));
        write_envelope(&mut hub_stream, &service_call_req(2, "bridge_state", bridge_args)?).await?;
        loop {
            let env = hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof waiting for bridge_state reply")?;
            if let Envelope::ResOk { id: 2, .. } = env {
                break;
            }
        }

        // Saturate all 32 MAX_INFLIGHT_REQUESTS slots with concurrent `osrs.capture` calls.
        for i in 0..MAX_INFLIGHT_REQUESTS {
            let req_id = 10 + (i as u64) * 2;
            write_envelope(&mut hub_stream, &service_call_req(req_id, "osrs.capture", Map::new())?)
                .await?;
        }
        // Drain all 32 `osrs.cmd.screenshot` notifications to prove every permit is held in-flight.
        let mut screenshot_cmds = 0usize;
        while screenshot_cmds < MAX_INFLIGHT_REQUESTS {
            let env = tokio::time::timeout(
                Duration::from_secs(2),
                hub_reader.next_envelope(&mut hub_stream),
            )
            .await??
            .ok_or("eof waiting for screenshot commands")?;
            if let Envelope::Notify { method, params, .. } = env
                && method == "events.emit"
                && params.get("topic").and_then(Value::as_str) == Some("osrs.cmd.screenshot")
            {
                screenshot_cmds += 1;
            }
        }

        // Request #33 MUST fail fast with typed `ErrorCode::TooManyInflight` without stalling.
        let overflow_id = 1_000u64;
        write_envelope(
            &mut hub_stream,
            &service_call_req(overflow_id, "osrs.status", Map::new())?,
        )
        .await?;
        let overflow_err = loop {
            let env = tokio::time::timeout(
                Duration::from_millis(500),
                hub_reader.next_envelope(&mut hub_stream),
            )
            .await
            .map_err(|_| "request #33 stalled instead of returning immediate TooManyInflight")??
            .ok_or("eof waiting for TooManyInflight response")?;
            if let Envelope::ResErr { id, error } = env
                && id == overflow_id
            {
                break error;
            }
        };
        assert_eq!(overflow_err.code, ErrorCode::TooManyInflight);

        let _ = shutdown_tx.send(true);
        let outcome = tokio::time::timeout(Duration::from_secs(2), session_task).await???;
        assert_eq!(outcome, SessionOutcome::Shutdown);
        let _ = fs::remove_dir_all(&temp_home);
        Ok(())
    }

    #[tokio::test]
    async fn unknown_method_ping_pong_and_lifecycle_quit_drain_events() -> TestResult {
        let (daemon_stream, mut hub_stream) = duplex(16_384);
        let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let svc_clone = Arc::clone(&svc);
        let session_task = tokio::spawn(async move {
            let mut diag = SessionDiagnostics::default();
            run_daemon_session_io(
                daemon_stream,
                &svc_clone,
                &mut shutdown_rx,
                &mut diag,
                &(),
            )
            .await
        });

        let mut hub_reader = EnvelopeReader::new();
        complete_mock_handshake(&mut hub_reader, &mut hub_stream, 1).await?;

        // 1. Unknown inbound `req` method -> typed `ErrorCode::MethodNotFound`.
        write_envelope(
            &mut hub_stream,
            &Envelope::Req {
                id: 100,
                method: "bogus.unknown".to_owned(),
                params: Map::new(),
            },
        )
        .await?;
        match hub_reader
            .next_envelope(&mut hub_stream)
            .await?
            .ok_or("eof waiting for MethodNotFound")?
        {
            Envelope::ResErr { id: 100, error } => {
                assert_eq!(error.code, ErrorCode::MethodNotFound);
            }
            other => return Err(format!("expected ResErr MethodNotFound, got {other:?}").into()),
        }

        // 2. `ping` -> matching `pong` with identical `ts_ms`.
        write_envelope(&mut hub_stream, &Envelope::Ping { ts_ms: 424_242 }).await?;
        assert_eq!(
            hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof waiting for pong")?,
            Envelope::Pong { ts_ms: 424_242 }
        );

        // 3. Mark bridge connected so `lifecycle.quit` emits `osrs.cmd.close` and drains it before EOF.
        let mut bridge_args = Map::new();
        bridge_args.insert("bridge_connected".to_owned(), Value::Bool(true));
        write_envelope(&mut hub_stream, &service_call_req(102, "bridge_state", bridge_args)?).await?;
        loop {
            let env = hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof waiting for bridge_state reply")?;
            if let Envelope::ResOk { id: 102, .. } = env {
                break;
            }
        }

        write_envelope(
            &mut hub_stream,
            &Envelope::Notify {
                method: "lifecycle.quit".to_owned(),
                seq: None,
                ts_ms: None,
                params: Map::new(),
            },
        )
        .await?;

        let mut saw_cmd_close = false;
        while let Some(env) = hub_reader.next_envelope(&mut hub_stream).await? {
            if let Envelope::Notify { method, params, .. } = env
                && method == "events.emit"
                && params.get("topic").and_then(Value::as_str) == Some("osrs.cmd.close")
            {
                saw_cmd_close = true;
            }
        }
        assert!(
            saw_cmd_close,
            "lifecycle.quit must drain queued osrs.cmd.close event before closing stream"
        );

        let outcome = session_task.await??;
        assert_eq!(outcome, SessionOutcome::Shutdown);
        Ok(())
    }

    #[tokio::test]
    async fn handshake_degraded_errors_and_service_call_metadata_are_preserved() -> TestResult {
        // 1. Verify typed ForwardedServiceCall parsing retains idempotency_key, approval_token,
        //    call_stack, and kernel-stamped caller metadata without silent drops.
        let mut raw_call = Map::new();
        raw_call.insert("service_id".to_owned(), json!("osrs"));
        raw_call.insert("action".to_owned(), json!("osrs.launch"));
        raw_call.insert("arguments".to_owned(), json!({}));
        raw_call.insert("idempotency_key".to_owned(), json!("idem-42"));
        raw_call.insert("approval_token".to_owned(), json!("apr_0123456789abcdef"));
        raw_call.insert("call_stack".to_owned(), json!(["mcp", "cli"]));
        raw_call.insert("caller_pid".to_owned(), json!(4242));
        raw_call.insert("caller_role".to_owned(), json!("product"));
        raw_call.insert("caller_service_id".to_owned(), json!("mux"));
        let parsed = parse_service_call_params(raw_call)?;
        assert_eq!(parsed.idempotency_key.as_deref(), Some("idem-42"));
        assert_eq!(
            parsed.approval_token.as_deref(),
            Some("apr_0123456789abcdef")
        );
        assert_eq!(parsed.call_stack, vec!["mcp", "cli"]);
        assert_eq!(parsed.caller_pid, Some(4242));
        assert_eq!(parsed.caller_role, Some(PeerRole::Product));
        assert_eq!(parsed.caller_service_id.as_deref(), Some("mux"));

        // Misrouted service_id fails closed with InvalidParams.
        let mut wrong_svc = Map::new();
        wrong_svc.insert("service_id".to_owned(), json!("other"));
        wrong_svc.insert("action".to_owned(), json!("status"));
        assert!(matches!(
            parse_service_call_params(wrong_svc),
            Err(CtlError::InvalidParams(_))
        ));

        // 1b. Malformed JSON frame during handshake config.get fails closed instead of degrading.
        {
            let (daemon_stream, mut hub_stream) = duplex(8_192);
            let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
            let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
            let svc_clone = Arc::clone(&svc);
            let session_task = tokio::spawn(async move {
                let mut diag = SessionDiagnostics::default();
                run_daemon_session_io(daemon_stream, &svc_clone, &mut shutdown_rx, &mut diag, &())
                    .await
            });
            let mut hub_reader = EnvelopeReader::new();
            let _hello = hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof waiting for hello")?;
            write_envelope(
                &mut hub_stream,
                &Envelope::ResOk {
                    id: 1,
                    result: Map::new(),
                },
            )
            .await?;
            let _cfg_get = hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof waiting for config.get")?;
            crate::ctl_transport::write_raw_frame(&mut hub_stream, b"not-json").await?;
            let res = session_task.await?;
            assert!(
                matches!(res, Err(DaemonError::Json(_))),
                "expected framing/JSON error during handshake config.get to fail closed, got {res:?}"
            );
        }

        // 2. Verify non-fatal remote errors on initial config.get / events.subscribe surface
        //    in SessionDiagnostics rather than silently claiming synced state.
        let (daemon_stream, mut hub_stream) = duplex(16_384);
        let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let svc_clone = Arc::clone(&svc);
        let session_task = tokio::spawn(async move {
            let mut diag = SessionDiagnostics::default();
            let outcome = run_daemon_session_io(
                daemon_stream,
                &svc_clone,
                &mut shutdown_rx,
                &mut diag,
                &(),
            )
            .await;
            (outcome, diag)
        });

        let mut hub_reader = EnvelopeReader::new();
        for (expected_id, expected_method) in [
            (1u64, "hello"),
            (3, "config.get"),
            (5, "events.subscribe"),
            (7, "service.register"),
        ] {
            let _ = hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof")?;
            let reply = if expected_method == "config.get" || expected_method == "events.subscribe" {
                build_error_envelope(expected_id, ErrorCode::Unavailable, "store warming up")
            } else {
                Envelope::ResOk {
                    id: expected_id,
                    result: Map::new(),
                }
            };
            write_envelope(&mut hub_stream, &reply).await?;
        }
        let _initial_state = hub_reader.next_envelope(&mut hub_stream).await?;
        let _initial_cfg_err = hub_reader.next_envelope(&mut hub_stream).await?;

        // 3. Live config.get ResErr increments `config_reload_errors` and still flushes a
        //    queued `config_reload_dirty` follow-up reload.
        let mut changed_payload = Map::new();
        changed_payload.insert("changed_keys".to_owned(), json!(["osrs.jre_path"]));
        let cfg_changed = Envelope::Notify {
            method: "events.emit".to_owned(),
            seq: None,
            ts_ms: None,
            params: to_params_map(&EventEmitParams {
                topic: "config.changed".to_owned(),
                source_service: "owod".to_owned(),
                payload: changed_payload,
                hub_epoch: None,
                seq: None,
                origin_host: None,
                hop_count: None,
            })?,
        };
        write_envelope(&mut hub_stream, &cfg_changed).await?;
        let cg1_id = match hub_reader
            .next_envelope(&mut hub_stream)
            .await?
            .ok_or("eof waiting for live config.get #1")?
        {
            Envelope::Req { id, method, .. } => {
                assert_eq!(method, "config.get");
                id
            }
            other => return Err(format!("expected config.get, got {other:?}").into()),
        };
        write_envelope(&mut hub_stream, &cfg_changed).await?;
        write_envelope(
            &mut hub_stream,
            &build_error_envelope(cg1_id, ErrorCode::Unavailable, "transient store busy"),
        )
        .await?;
        let cg2_id = loop {
            let env = tokio::time::timeout(
                Duration::from_millis(500),
                hub_reader.next_envelope(&mut hub_stream),
            )
            .await??
            .ok_or("eof waiting for live config.get #2 after ResErr")?;
            match env {
                Envelope::Notify { ref method, .. } if method == "state.publish" => continue,
                Envelope::Req { id, method, .. } => {
                    assert_eq!(method, "config.get");
                    break id;
                }
                other => return Err(format!("expected follow-up config.get, got {other:?}").into()),
            }
        };
        let mut ok_res = Map::new();
        ok_res.insert("config_rev".to_owned(), Value::from(9u64));
        ok_res.insert("config".to_owned(), Value::Object(Map::new()));
        write_envelope(
            &mut hub_stream,
            &Envelope::ResOk {
                id: cg2_id,
                result: ok_res,
            },
        )
        .await?;
        // Synchronize with the session loop via ping/pong before signaling shutdown
        // (draining the `osrs.applied_config` state.publish first).
        write_envelope(&mut hub_stream, &Envelope::Ping { ts_ms: 77 }).await?;
        loop {
            let env = hub_reader
                .next_envelope(&mut hub_stream)
                .await?
                .ok_or("eof waiting for sync pong")?;
            if matches!(env, Envelope::Notify { ref method, .. } if method == "state.publish") {
                continue;
            }
            assert_eq!(env, Envelope::Pong { ts_ms: 77 });
            break;
        }

        let _ = shutdown_tx.send(true);
        let (outcome, diag) = session_task.await?;
        assert_eq!(outcome?, SessionOutcome::Shutdown);
        assert!(diag.handshaken);
        assert!(diag.config_synced);
        assert!(!diag.config_subscribed);
        assert_eq!(diag.applied_config_rev, Some(9));
        assert_eq!(diag.config_reload_errors, 1);
        Ok(())
    }
}
