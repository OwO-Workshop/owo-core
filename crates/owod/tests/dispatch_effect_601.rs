//! In-process DispatchEffect, cold-start/cancel, and hub health telemetry for ticket #601.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::{
    read_frame, write_frame, AbilityManifest, ClientIdentity, Clock, CtlClient, Envelope,
    ErrorCode, HelloParams, PeerRole, RegisterParams, FEATURE_RPC_CANCEL, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owod::hub::{
    ComponentLauncher, DispatchEffect, HubConfig, HubServer, LaunchFailure, LaunchOutcome,
    MicrokernelHub, SessionContext,
};
use owod::registry::{ComponentLaunchSpec, OwnerIdentity};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/owod601-{}-{tag}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, duration: Duration) {
        self.advance_ms(u64::try_from(duration.as_millis()).unwrap_or(0));
    }
}

struct RecordingLauncher {
    starts: AtomicU64,
    stops: AtomicU64,
}

impl RecordingLauncher {
    fn new() -> Self {
        Self {
            starts: AtomicU64::new(0),
            stops: AtomicU64::new(0),
        }
    }
}

impl ComponentLauncher for RecordingLauncher {
    fn start_component(
        &self,
        service_id: &str,
        _spec: &ComponentLaunchSpec,
        _socket_path: Option<&Path>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(LaunchOutcome {
            pid: Some(4242),
            method: "mock".into(),
            detail: Some(format!("started {service_id}")),
        })
    }

    fn stop_component(
        &self,
        _service_id: &str,
        _spec: Option<&ComponentLaunchSpec>,
        _running_pid: Option<i32>,
    ) -> Result<String, LaunchFailure> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Ok("stopped".into())
    }
}

fn client_ctx(session: &str) -> SessionContext {
    SessionContext {
        session_id: session.into(),
        client_id: format!("cli-{session}"),
        subscriber_id: 1,
        role: PeerRole::Client,
        service_id: None,
        owner: OwnerIdentity::new(std::process::id() as i32, 1),
        direct_local_socket: true,
        negotiated_features: Vec::new(),
        peer_code_signing: None,
        protocol_version: None,
        negotiated_protocol_version: None,
        protocol_compat: None,
    }
}

fn product_ctx(session: &str, service_id: &str) -> SessionContext {
    SessionContext {
        session_id: session.into(),
        client_id: format!("cli-{session}"),
        subscriber_id: 2,
        role: PeerRole::Product,
        service_id: Some(service_id.into()),
        owner: OwnerIdentity::new(std::process::id() as i32, 1),
        direct_local_socket: true,
        negotiated_features: Vec::new(),
        peer_code_signing: None,
        protocol_version: None,
        negotiated_protocol_version: None,
        protocol_compat: None,
    }
}

fn to_map(value: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("expected object".into()),
    }
}

fn write_launchable(root: &Path, service_id: &str) -> TestResult {
    let comp_dir = root.join("components");
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let path = comp_dir.join(format!("{service_id}.json"));
    fs::write(
        &path,
        serde_json::to_vec(&json!({
            "service_id": service_id,
            "display_name": service_id,
            "version": "2.0.0",
            "executable_rel": format!("libexec/{service_id}"),
            "launch": { "kind": "launch_agent" }
        }))?,
    )?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn register_params(service_id: &str) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    to_map(serde_json::to_value(RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["service.call".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    })?)
}

#[test]
fn dispatch_request_rpc_cancel_tracks_inflight_instead_of_hardcoded_false() -> TestResult {
    let tmp = TempDir::new("cancel")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let mut hub = MicrokernelHub::open(cfg)?;
    let mut ctx = client_ctx("ses-cancel");
    hub.attach_dispatch_session(ctx.clone());
    hub.track_dispatch_request(&ctx.session_id, 3)?;
    let effects = hub.dispatch_effects(
        &mut ctx,
        "rpc.cancel",
        to_map(json!({ "target_id": 3 }))?,
        5,
    )?;
    let cancelled = effects.iter().any(|effect| {
        matches!(
            effect,
            DispatchEffect::CancelPeerRequest {
                target_id: 3,
                cancelled: true,
                ..
            }
        )
    });
    assert!(
        cancelled,
        "active inflight cancel must report cancelled:true, got {effects:?}"
    );
    let terminals = hub.take_pending_terminals();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].req_id, 3);
    match &terminals[0].outcome {
        Err(err) => assert_eq!(err.code, ErrorCode::Cancelled),
        Ok(_) => return Err("cancelled waiter must receive Cancelled".into()),
    }
    let repeat = hub.dispatch_effects(
        &mut ctx,
        "rpc.cancel",
        to_map(json!({ "target_id": 3 }))?,
        7,
    )?;
    let repeat_false = repeat.iter().any(|effect| {
        matches!(
            effect,
            DispatchEffect::CancelPeerRequest {
                target_id: 3,
                cancelled: false,
                ..
            }
        )
    });
    assert!(
        repeat_false,
        "repeat cancel must be idempotent cancelled:false"
    );
    Ok(())
}

#[test]
fn in_process_cold_start_cancel_is_not_replayed_on_register() -> TestResult {
    let tmp = TempDir::new("cold")?;
    write_launchable(tmp.path(), "svca")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let launcher = Arc::new(RecordingLauncher::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let mut hub = MicrokernelHub::open_with_clock(cfg, clock)?.with_launcher(launcher);
    let mut ctx = client_ctx("ses-cold");
    hub.attach_dispatch_session(ctx.clone());
    hub.track_dispatch_request(&ctx.session_id, 1)?;
    hub.track_dispatch_request(&ctx.session_id, 3)?;
    let first = hub.dispatch_effects(
        &mut ctx,
        "service.call",
        to_map(json!({
            "service_id": "svca",
            "action": "ping",
            "arguments": {}
        }))?,
        1,
    )?;
    assert!(
        first.iter().any(
            |e| matches!(e, DispatchEffect::EnqueueColdStart { kind, .. } if kind == "service.call")
        ),
        "offline service.call must enqueue cold-start, got {first:?}"
    );
    let second = hub.dispatch_effects(
        &mut ctx,
        "service.call",
        to_map(json!({
            "service_id": "svca",
            "action": "ping",
            "arguments": {}
        }))?,
        3,
    )?;
    assert!(
        second
            .iter()
            .any(|e| matches!(e, DispatchEffect::EnqueueColdStart { .. })),
        "second waiter must join the same cold-start"
    );
    let _ = hub.dispatch_effects(
        &mut ctx,
        "rpc.cancel",
        to_map(json!({ "target_id": 1 }))?,
        5,
    )?;
    let cancelled = hub.take_pending_terminals();
    assert!(
        cancelled.iter().any(|t| {
            t.req_id == 1 && matches!(&t.outcome, Err(err) if err.code == ErrorCode::Cancelled)
        }),
        "cancelled waiter must receive Cancelled, got {cancelled:?}"
    );

    let mut product = product_ctx("ses-svc-a", "svca");
    let _ = hub.dispatch_request(&mut product, "service.register", register_params("svca")?)?;
    hub.resume_cold_starts_after_register("svca");
    let replayed = hub.take_pending_terminals();
    assert!(
        replayed.iter().all(|t| t.req_id != 1),
        "cancelled waiter must not replay on register, got {replayed:?}"
    );
    Ok(())
}

#[test]
fn cold_start_deadline_emits_one_timeout() -> TestResult {
    let tmp = TempDir::new("deadline")?;
    write_launchable(tmp.path(), "svca")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    cfg.cold_start_timeout_ms = 100;
    let clock = Arc::new(ManualClock::new(5_000));
    let mut hub =
        MicrokernelHub::open_with_clock(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?
            .with_launcher(Arc::new(RecordingLauncher::new()));
    let mut ctx = client_ctx("ses-deadline");
    hub.attach_dispatch_session(ctx.clone());
    hub.track_dispatch_request(&ctx.session_id, 1)?;
    let _ = hub.dispatch_effects(
        &mut ctx,
        "stream.open",
        to_map(json!({
            "service_id": "svca",
            "purpose": "test",
            "transports": ["inband"]
        }))?,
        1,
    )?;
    clock.advance_ms(250);
    hub.sweep_dispatch_deadlines();
    let first = hub.take_pending_terminals();
    assert_eq!(
        first.len(),
        1,
        "deadline expiry must emit one terminal, got {first:?}"
    );
    match &first[0].outcome {
        Err(err) => assert_eq!(err.code, ErrorCode::Timeout),
        Ok(_) => return Err("expired waiter must time out".into()),
    }
    hub.sweep_dispatch_deadlines();
    let second = hub.take_pending_terminals();
    assert!(
        second.is_empty(),
        "timeout must not emit a duplicate terminal"
    );
    Ok(())
}

#[test]
fn service_stop_emits_lifecycle_quit_and_fails_waiters() -> TestResult {
    let tmp = TempDir::new("stop")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let mut hub = MicrokernelHub::open(cfg)?.with_launcher(Arc::new(RecordingLauncher::new()));
    let mut product = product_ctx("ses-svc-b", "svcb");
    hub.dispatch_request(&mut product, "service.register", register_params("svcb")?)?;
    let mut caller = client_ctx("ses-caller");
    hub.attach_dispatch_session(caller.clone());
    hub.track_dispatch_request(&caller.session_id, 9)?;
    let _ = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "svcb",
            "action": "ping",
            "arguments": {}
        }))?,
        9,
    )?;
    let mut stopper = client_ctx("ses-stop");
    let effects = hub.dispatch_effects(
        &mut stopper,
        "service.stop",
        to_map(json!({ "service_id": "svcb" }))?,
        11,
    )?;
    assert!(
        effects.iter().any(|e| matches!(
            e,
            DispatchEffect::StopService {
                notify_quit: true,
                fail_waiters: true,
                fail_cold_starts: true,
                ..
            }
        )),
        "external stop must notify quit and fail waiters, got {effects:?}"
    );
    let notifies = hub.take_pending_notifies();
    assert!(
        notifies.iter().any(|n| n.method == "lifecycle.quit"),
        "stop must emit lifecycle.quit, got {notifies:?}"
    );
    let terminals = hub.take_pending_terminals();
    assert!(
        terminals.iter().any(|t| t.req_id == 9),
        "stop must fail the in-flight waiter, got {terminals:?}"
    );
    Ok(())
}

#[test]
fn health_snapshot_reports_timeouts_and_dead_log_writer() -> TestResult {
    let tmp = TempDir::new("health")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let clock = Arc::new(ManualClock::new(10_000));
    let mut hub = MicrokernelHub::open_with_clock(cfg, clock.clone())?;
    let mut product = product_ctx("ses-svc-health", "svca");
    hub.dispatch_request(&mut product, "service.register", register_params("svca")?)?;
    let mut caller = client_ctx("ses-health");
    hub.attach_dispatch_session(caller.clone());
    hub.track_dispatch_request(&caller.session_id, 3)?;
    let _ = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "svca",
            "action": "ping",
            "arguments": {}
        }))?,
        3,
    )?;
    clock.advance_ms(31_000);
    hub.sweep_dispatch_deadlines();
    let queried = hub.dispatch_request(
        &mut caller,
        "log.query",
        to_map(json!({ "kind": "rpc", "limit": 20 }))?,
    )?;
    let records = queried
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing rpc records")?;
    let messages: Vec<&str> = records
        .iter()
        .filter_map(|r| r.get("message").and_then(Value::as_str))
        .collect();
    assert!(
        messages.contains(&"service.call") && messages.contains(&"service.call.timeout"),
        "log.query must show dispatch and timeout outcomes, got {messages:?}"
    );
    hub.log_store_handle()
        .inject_writer_fault("injected writer fault")?;
    let snap = hub.health_snapshot()?;
    assert_eq!(snap.inflight_calls, 0);
    assert!(
        snap.expired_calls >= 1,
        "expired_calls must increment on timeout"
    );
    assert!(snap.log_writer_dead, "health must report writer_dead");
    assert_eq!(
        snap.log_last_write_error.as_deref(),
        Some("injected writer fault")
    );
    assert!(snap.log_failed_batches >= 1);
    Ok(())
}

#[test]
fn live_socket_even_hello_id_fails_closed() -> TestResult {
    let tmp = TempDir::new("hello")?;
    let sock = tmp.path().join("owod.sock");
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock, hub)?;
    let mut stream = UnixStream::connect(&sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    write_frame(
        &mut stream,
        &Envelope::Req {
            id: 2,
            method: "hello".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut stream, MAX_FRAME_BYTES)? {
        Envelope::ResErr { id, error } => {
            assert_eq!(id, 2);
            assert_eq!(error.code, ErrorCode::InvalidFrame);
        }
        other => return Err(format!("expected ResErr INVALID_FRAME, got {other:?}").into()),
    }
    server.stop();
    Ok(())
}

#[test]
fn live_and_sync_service_health_share_snapshot_fields() -> TestResult {
    let tmp = TempDir::new("parity")?;
    let sock = tmp.path().join("owod.sock");
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock, hub)?;
    let mut client = CtlClient::connect_with_policy(
        &sock,
        Duration::from_secs(5),
        &owo_ctl::PeerAuthPolicy::default(),
    )?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: "inst_health_601".to_owned(),
        },
        capabilities: Vec::new(),
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;
    let live = client.call("service.health", Map::new())?;
    assert!(live.get("inflight_calls").is_some());
    assert!(live.get("expired_calls").is_some());
    assert!(live.get("log_writer_dead").is_some());
    server.stop();
    Ok(())
}

#[test]
fn stream_open_unknown_service_returns_unavailable() -> TestResult {
    let tmp = TempDir::new("stream-miss")?;
    let sock = tmp.path().join("owod.sock");
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let mut hub = MicrokernelHub::open(cfg)?;
    let mut ctx = client_ctx("ses-stream-miss");
    // In-process origin path still brokers unregistered targets so Team-ID and
    // transport checks run; invalid ids fail closed at StreamOpenParams::validate.
    match hub.dispatch_request(
        &mut ctx,
        "stream.open",
        to_map(json!({
            "service_id": "nonexistent_service",
            "purpose": "print_camera",
            "transports": ["inband"]
        }))?,
    ) {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::InvalidParams),
        Ok(ok) => {
            return Err(format!("invalid in-process stream.open id must fail, got {ok:?}").into())
        }
    }
    let opened = hub.dispatch_request(
        &mut ctx,
        "stream.open",
        to_map(json!({
            "service_id": "buddy",
            "purpose": "frames.v1",
            "transports": ["inband"]
        }))?,
    )?;
    assert!(
        opened.get("stream_id").and_then(Value::as_u64).is_some(),
        "in-process stream.open to an unregistered reserved id must still broker, got {opened:?}"
    );

    let hub = MicrokernelHub::open({
        let mut cfg = HubConfig::in_dir(&tmp.path().join("live"));
        cfg.boot_reconcile_window_ms = 0;
        cfg
    })?;
    let mut server = HubServer::bind(&sock, hub)?;
    let mut client = CtlClient::connect_with_policy(
        &sock,
        Duration::from_secs(5),
        &owo_ctl::PeerAuthPolicy::default(),
    )?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: "inst_stream_601".to_owned(),
        },
        capabilities: Vec::new(),
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;
    match client.call(
        "stream.open",
        to_map(json!({
            "service_id": "nonexistent_service",
            "purpose": "print_camera",
            "transports": ["shm"],
            "fd_kind": "shm"
        }))?,
    ) {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::Unavailable),
        Ok(ok) => {
            return Err(format!("live unknown stream.open target must fail, got {ok:?}").into())
        }
    }
    server.stop();
    Ok(())
}
