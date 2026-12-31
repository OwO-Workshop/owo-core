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

#[test]
fn single_owner_disconnect_timeout_cancel_races_emit_at_most_one_terminal() -> TestResult {
    let tmp = TempDir::new("single-owner-races")?;
    write_launchable(tmp.path(), "coldsvc")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    cfg.cold_start_timeout_ms = 200;
    let clock = Arc::new(ManualClock::new(10_000));
    let mut hub =
        MicrokernelHub::open_with_clock(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?
            .with_launcher(Arc::new(RecordingLauncher::new()));

    assert!(
        hub.next_maintenance_deadline_ms().is_none(),
        "idle hub must report None maintenance/dispatch deadline"
    );
    let mut svc1 = product_ctx("ses-svc-1", "svc1");
    hub.attach_dispatch_session(svc1.clone());
    hub.dispatch_request(&mut svc1, "service.register", register_params("svc1")?)?;

    let mut caller = client_ctx("ses-caller-race");
    hub.attach_dispatch_session(caller.clone());
    hub.track_dispatch_request(&caller.session_id, 1)?;
    let svc1_effects = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "svc1",
            "action": "ping",
            "arguments": {},
            "timeout_ms": 100
        }))?,
        1,
    )?;
    assert!(
        svc1_effects
            .iter()
            .any(|e| matches!(e, DispatchEffect::ForwardCall { target_req_id: 2, .. })),
        "first forwarded call on target must allocate even target_req_id=2, got {svc1_effects:?}"
    );
    assert!(
        hub.next_maintenance_deadline_ms().is_some(),
        "active forwarded call must arm maintenance/dispatch deadline"
    );
    let _ = hub.cleanup_session(&svc1);
    let after_disc = hub.take_pending_terminals();
    assert_eq!(
        after_disc.len(),
        1,
        "target disconnect must emit exactly 1 terminal, got {after_disc:?}"
    );
    assert_eq!(after_disc[0].req_id, 1);
    assert!(matches!(
        &after_disc[0].outcome,
        Err(err) if err.code == ErrorCode::Unavailable
    ));

    clock.advance_ms(500);
    hub.sweep_dispatch_deadlines();
    assert!(
        hub.take_pending_terminals().is_empty(),
        "timeout sweep after target disconnect must emit 0 duplicate terminals"
    );
    assert!(
        !hub.complete_forwarded_call(&caller.session_id, 1, Ok(Map::new())),
        "late completion after target disconnect must be suppressed"
    );
    assert!(hub.take_pending_terminals().is_empty());
    assert_eq!(hub.health_snapshot()?.inflight_calls, 0);
    assert!(
        hub.next_maintenance_deadline_ms().is_none(),
        "idle hub after disconnect must clear maintenance/dispatch deadline"
    );

    let mut svc2 = product_ctx("ses-svc-2", "svc2");
    hub.attach_dispatch_session(svc2.clone());
    hub.dispatch_request(&mut svc2, "service.register", register_params("svc2")?)?;
    hub.track_dispatch_request(&caller.session_id, 3)?;
    let svc2_effects = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "svc2",
            "action": "ping",
            "arguments": {},
            "timeout_ms": 100
        }))?,
        3,
    )?;
    assert!(svc2_effects
        .iter()
        .any(|e| matches!(e, DispatchEffect::ForwardCall { .. })));
    clock.advance_ms(200);
    hub.sweep_dispatch_deadlines();
    let after_timeout = hub.take_pending_terminals();
    assert_eq!(
        after_timeout.len(),
        1,
        "timeout sweep must emit exactly 1 terminal, got {after_timeout:?}"
    );
    assert_eq!(after_timeout[0].req_id, 3);
    assert!(matches!(
        &after_timeout[0].outcome,
        Err(err) if err.code == ErrorCode::Timeout
    ));

    let _ = hub.cleanup_session(&svc2);
    assert!(
        hub.take_pending_terminals().is_empty(),
        "target disconnect after timeout must emit 0 duplicate terminals"
    );
    assert_eq!(hub.health_snapshot()?.inflight_calls, 0);
    assert!(
        hub.next_maintenance_deadline_ms().is_none(),
        "idle hub after timeout+disconnect must clear deadline"
    );

    let mut svc3 = product_ctx("ses-svc-3", "svc3");
    hub.attach_dispatch_session(svc3.clone());
    hub.dispatch_request(&mut svc3, "service.register", register_params("svc3")?)?;
    hub.track_dispatch_request(&caller.session_id, 5)?;
    let fwd_effects = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "svc3",
            "action": "ping",
            "arguments": { "probe": 1 },
            "timeout_ms": 100
        }))?,
        5,
    )?;
    let (fwd_target_id, fwd_wire_frame) = fwd_effects
        .iter()
        .find_map(|e| match e {
            DispatchEffect::ForwardCall {
                target_req_id,
                wire_frame,
                ..
            } => Some((*target_req_id, wire_frame.as_slice())),
            _ => None,
        })
        .ok_or("missing ForwardCall effect")?;
    assert!(
        fwd_target_id >= 2 && fwd_target_id % 2 == 0,
        "target_req_id must be even >= 2, got {fwd_target_id}"
    );
    assert!(fwd_wire_frame.len() > 4);
    let wire_len = u32::from_be_bytes([
        fwd_wire_frame[0],
        fwd_wire_frame[1],
        fwd_wire_frame[2],
        fwd_wire_frame[3],
    ]) as usize;
    assert_eq!(wire_len + 4, fwd_wire_frame.len());
    let wire_json: Value = serde_json::from_slice(&fwd_wire_frame[4..])?;
    assert_eq!(
        wire_json.get("id").and_then(Value::as_u64),
        Some(fwd_target_id),
        "wire_frame must embed exact target_req_id: {wire_json}"
    );
    let _ = hub.take_pending_notifies();
    hub.track_dispatch_request(&caller.session_id, 7)?;
    let cancel_effects = hub.dispatch_effects(
        &mut caller,
        "rpc.cancel",
        to_map(json!({ "target_id": 5, "reason": "race_cancel" }))?,
        7,
    )?;
    assert!(cancel_effects.iter().any(|e| matches!(
        e,
        DispatchEffect::CancelPeerRequest {
            target_id: 5,
            cancelled: true,
            forward_to_target: true
        }
    )));
    let cancel_notifies = hub.take_pending_notifies();
    assert_eq!(
        cancel_notifies.len(),
        1,
        "expected 1 forwarded rpc.cancel notify, got {cancel_notifies:?}"
    );
    assert_eq!(cancel_notifies[0].session_id, svc3.session_id);
    assert_eq!(cancel_notifies[0].method, "rpc.cancel");
    let target_cancel_id = cancel_notifies[0]
        .params
        .get("target_id")
        .and_then(Value::as_u64)
        .ok_or("missing target_id in forwarded rpc.cancel notify")?;
    assert_eq!(
        target_cancel_id, fwd_target_id,
        "forwarded rpc.cancel must reference exact target_req_id {fwd_target_id}, got {target_cancel_id}"
    );
    let cancel_terms = hub.take_pending_terminals();
    assert_eq!(cancel_terms.len(), 1);
    assert_eq!(cancel_terms[0].req_id, 5);
    assert!(matches!(
        &cancel_terms[0].outcome,
        Err(err) if err.code == ErrorCode::Cancelled
    ));
    clock.advance_ms(500);
    hub.sweep_dispatch_deadlines();
    let _ = hub.cleanup_session(&svc3);
    assert!(
        hub.take_pending_terminals().is_empty(),
        "timeout + disconnect after cancel must emit 0 duplicate terminals"
    );
    assert!(
        hub.next_maintenance_deadline_ms().is_none(),
        "idle hub after cancel+disconnect must clear deadline"
    );

    let mut caller_drop = client_ctx("ses-cold-drop");
    let mut caller_keep = client_ctx("ses-cold-keep");
    hub.attach_dispatch_session(caller_drop.clone());
    hub.attach_dispatch_session(caller_keep.clone());
    hub.track_dispatch_request(&caller_drop.session_id, 1)?;
    hub.track_dispatch_request(&caller_keep.session_id, 3)?;
    let leader_effects = hub.dispatch_effects(
        &mut caller_drop,
        "service.start",
        to_map(json!({ "service_id": "coldsvc" }))?,
        1,
    )?;
    assert!(
        leader_effects.iter().any(|e| matches!(
            e,
            DispatchEffect::EnqueueColdStart {
                service_id,
                should_launch: true,
                ..
            } if service_id == "coldsvc"
        )),
        "singleflight leader must set should_launch:true, got {leader_effects:?}"
    );
    let follower_effects = hub.dispatch_effects(
        &mut caller_keep,
        "service.start",
        to_map(json!({ "service_id": "coldsvc" }))?,
        3,
    )?;
    assert!(
        follower_effects.iter().any(|e| matches!(
            e,
            DispatchEffect::EnqueueColdStart {
                service_id,
                should_launch: false,
                ..
            } if service_id == "coldsvc"
        )),
        "coalesced follower must set should_launch:false, got {follower_effects:?}"
    );
    assert!(hub.next_maintenance_deadline_ms().is_some());
    let _ = hub.cleanup_session(&caller_drop);
    clock.advance_ms(500);
    hub.sweep_dispatch_deadlines();
    let cold_terms = hub.take_pending_terminals();
    assert_eq!(
        cold_terms.len(),
        1,
        "only surviving cold-start waiter may receive a terminal, got {cold_terms:?}"
    );
    assert_eq!(cold_terms[0].session_id, caller_keep.session_id);
    assert_eq!(cold_terms[0].req_id, 3);
    assert!(matches!(
        &cold_terms[0].outcome,
        Err(err) if err.code == ErrorCode::Timeout
    ));
    assert!(
        hub.next_maintenance_deadline_ms().is_none(),
        "idle hub after cold-start expiry must clear deadline"
    );
    Ok(())
}

#[test]
fn half_open_probe_recovers_after_rpc_cancel_and_caller_disconnect() -> TestResult {
    let tmp = TempDir::new("half-open-recovery")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let clock = Arc::new(ManualClock::new(100_000));
    let mut hub =
        MicrokernelHub::open_with_clock(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?;

    let mut prod = product_ctx("ses-ho-svc", "ho-svc");
    hub.attach_dispatch_session(prod.clone());
    hub.dispatch_request(&mut prod, "service.register", register_params("ho-svc")?)?;

    let mut caller_a = client_ctx("ses-ho-a");
    let mut caller_b = client_ctx("ses-ho-b");
    let mut caller_c = client_ctx("ses-ho-c");
    hub.attach_dispatch_session(caller_a.clone());
    hub.attach_dispatch_session(caller_b.clone());
    hub.attach_dispatch_session(caller_c.clone());

    for i in 0..5u64 {
        let req_id = 1 + i * 2;
        hub.track_dispatch_request(&caller_a.session_id, req_id)?;
        let effects = hub.dispatch_effects(
            &mut caller_a,
            "service.call",
            to_map(json!({
                "service_id": "ho-svc",
                "action": "ping",
                "arguments": {}
            }))?,
            req_id,
        )?;
        assert!(effects
            .iter()
            .any(|e| matches!(e, DispatchEffect::ForwardCall { .. })));
        assert!(hub.complete_forwarded_call(
            &caller_a.session_id,
            req_id,
            Err(owo_ctl::ErrorObject::new(ErrorCode::Timeout, "boom")),
        ));
    }
    let _ = hub.take_pending_terminals();

    hub.track_dispatch_request(&caller_b.session_id, 1)?;
    let open_err = hub.dispatch_effects(
        &mut caller_b,
        "service.call",
        to_map(json!({
            "service_id": "ho-svc",
            "action": "ping",
            "arguments": {}
        }))?,
        1,
    );
    assert!(
        matches!(&open_err, Err(err) if err.error_code() == ErrorCode::Unavailable),
        "circuit must be open immediately after 5 failures, got {open_err:?}"
    );
    let _ = hub.dispatch_effects(
        &mut caller_b,
        "rpc.cancel",
        to_map(json!({ "target_id": 1 }))?,
        3,
    )?;
    let _ = hub.take_pending_terminals();

    clock.advance_ms(31_000);
    hub.track_dispatch_request(&caller_a.session_id, 11)?;
    let probe1 = hub.dispatch_effects(
        &mut caller_a,
        "service.call",
        to_map(json!({
            "service_id": "ho-svc",
            "action": "ping",
            "arguments": {}
        }))?,
        11,
    )?;
    assert!(probe1
        .iter()
        .any(|e| matches!(e, DispatchEffect::ForwardCall { .. })));

    let while_in_flight = hub.dispatch_effects(
        &mut caller_b,
        "service.call",
        to_map(json!({
            "service_id": "ho-svc",
            "action": "ping",
            "arguments": {}
        }))?,
        5,
    );
    assert!(
        matches!(&while_in_flight, Err(err) if err.error_code() == ErrorCode::Unavailable),
        "second caller must be rejected while HalfOpen probe is in flight, got {while_in_flight:?}"
    );

    hub.track_dispatch_request(&caller_a.session_id, 13)?;
    let _ = hub.dispatch_effects(
        &mut caller_a,
        "rpc.cancel",
        to_map(json!({ "target_id": 11 }))?,
        13,
    )?;
    let _ = hub.take_pending_notifies();
    let _ = hub.take_pending_terminals();

    hub.track_dispatch_request(&caller_b.session_id, 7)?;
    let probe2 = hub.dispatch_effects(
        &mut caller_b,
        "service.call",
        to_map(json!({
            "service_id": "ho-svc",
            "action": "ping",
            "arguments": {}
        }))?,
        7,
    )?;
    assert!(
        probe2
            .iter()
            .any(|e| matches!(e, DispatchEffect::ForwardCall { .. })),
        "HalfOpen probe must NOT wedge after rpc.cancel, got {probe2:?}"
    );
    let _ = hub.cleanup_session(&caller_b);

    hub.track_dispatch_request(&caller_c.session_id, 9)?;
    let probe3 = hub.dispatch_effects(
        &mut caller_c,
        "service.call",
        to_map(json!({
            "service_id": "ho-svc",
            "action": "ping",
            "arguments": {}
        }))?,
        9,
    )?;
    assert!(
        probe3
            .iter()
            .any(|e| matches!(e, DispatchEffect::ForwardCall { .. })),
        "HalfOpen probe must NOT wedge after caller disconnect, got {probe3:?}"
    );
    assert!(hub.complete_forwarded_call(&caller_c.session_id, 9, Ok(Map::new())));
    let _ = hub.take_pending_terminals();
    assert!(hub.next_maintenance_deadline_ms().is_none());
    Ok(())
}

#[test]
fn sync_cold_start_replay_enforces_approval_gating_and_completes_stream_open() -> TestResult {
    let tmp = TempDir::new("sync-cold-replay")?;
    write_launchable(tmp.path(), "gated-svc")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let clock = Arc::new(ManualClock::new(20_000));
    let mut hub =
        MicrokernelHub::open_with_clock(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?
            .with_launcher(Arc::new(RecordingLauncher::new()));

    let mut caller = client_ctx("ses-sync-replay");
    hub.attach_dispatch_session(caller.clone());
    hub.track_dispatch_request(&caller.session_id, 1)?;
    hub.track_dispatch_request(&caller.session_id, 3)?;

    let call_effects = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "gated-svc",
            "action": "wipe",
            "arguments": { "target": "all" }
        }))?,
        1,
    )?;
    assert!(call_effects.iter().any(|e| matches!(
        e,
        DispatchEffect::EnqueueColdStart {
            should_launch: true,
            kind,
            ..
        } if kind == "service.call"
    )));
    let stream_effects = hub.dispatch_effects(
        &mut caller,
        "stream.open",
        to_map(json!({
            "service_id": "gated-svc",
            "purpose": "frames",
            "transports": ["inband"]
        }))?,
        3,
    )?;
    assert!(stream_effects.iter().any(|e| matches!(
        e,
        DispatchEffect::EnqueueColdStart {
            should_launch: false,
            kind,
            ..
        } if kind == "stream.open"
    )));
    assert!(hub.next_maintenance_deadline_ms().is_some());

    let mut prod = product_ctx("ses-gated-svc", "gated-svc");
    let mut abilities = AbilityManifest::default();
    abilities.commands.push(owo_ctl::CommandSpec {
        name: "gated-svc.wipe".into(),
        description: "Destructive wipe".into(),
        input_schema: Map::new(),
        output_schema: Map::new(),
        risk_tier: owo_ctl::RiskTier::Privileged,
        requires_approval: true,
        async_job: false,
        idempotent: false,
        deprecated: false,
        since_version: None,
        reversibility: None,
        extra: Map::new(),
    });
    let reg_map = to_map(serde_json::to_value(RegisterParams {
        service_id: "gated-svc".into(),
        version: "2.0.0".into(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["service.call".into(), "streams".into()],
        abilities,
        extra: Map::new(),
    })?)?;
    let _ = hub.dispatch_request(&mut prod, "service.register", reg_map)?;
    hub.resume_cold_starts_after_register("gated-svc");

    let terminals = hub.take_pending_terminals();
    assert_eq!(
        terminals.len(),
        2,
        "expected ApprovalRequired for req 1 and Ok stream_id for req 3, got {terminals:?}"
    );
    let term_1 = terminals
        .iter()
        .find(|t| t.req_id == 1)
        .ok_or("missing req 1 terminal")?;
    assert!(
        matches!(&term_1.outcome, Err(err) if err.code == ErrorCode::ApprovalRequired),
        "sync cold-start service.call replay must enforce Pillar 5 approval, got {term_1:?}"
    );
    let term_3 = terminals
        .iter()
        .find(|t| t.req_id == 3)
        .ok_or("missing req 3 terminal")?;
    assert!(
        matches!(&term_3.outcome, Ok(map) if map.get("stream_id").and_then(Value::as_u64).is_some()),
        "sync cold-start stream.open replay must broker stream and complete inflight, got {term_3:?}"
    );

    hub.track_dispatch_request(&caller.session_id, 5)?;
    let cancel_after = hub.dispatch_effects(
        &mut caller,
        "rpc.cancel",
        to_map(json!({ "target_id": 3 }))?,
        5,
    )?;
    assert!(cancel_after.iter().any(|e| matches!(
        e,
        DispatchEffect::CancelPeerRequest {
            target_id: 3,
            cancelled: false,
            ..
        }
    )));
    assert_eq!(hub.health_snapshot()?.inflight_calls, 0);
    assert!(hub.next_maintenance_deadline_ms().is_none());
    Ok(())
}

#[test]
fn sync_dispatch_service_call_journals_redacted_arguments_and_respects_skip_journal() -> TestResult {
    let tmp = TempDir::new("sync-journal-redact")?;
    let comp_dir = tmp.path().join("components");
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let manifest_path = comp_dir.join("policy-svc.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "policy-svc",
            "display_name": "Policy Svc",
            "version": "2.0.0",
            "kernel": {
                "commands": {
                    "write": { "redact_args": ["input"] },
                    "blit": { "journal_policy": "skip" }
                }
            }
        }))?,
    )?;
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;

    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let mut hub = MicrokernelHub::open(cfg)?;
    let mut prod = product_ctx("ses-policy-svc", "policy-svc");
    hub.attach_dispatch_session(prod.clone());
    hub.dispatch_request(
        &mut prod,
        "service.register",
        register_params("policy-svc")?,
    )?;

    let mut caller = client_ctx("ses-journal-caller");
    hub.attach_dispatch_session(caller.clone());

    hub.track_dispatch_request(&caller.session_id, 1)?;
    let _ = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "policy-svc",
            "action": "write",
            "arguments": {
                "input": "my-secret-keystroke",
                "api_key": "sk-top-secret-value",
                "session_id": "s-1"
            },
            "timeout_ms": 2500
        }))?,
        1,
    )?;

    hub.track_dispatch_request(&caller.session_id, 3)?;
    let _ = hub.dispatch_effects(
        &mut caller,
        "service.call",
        to_map(json!({
            "service_id": "policy-svc",
            "action": "blit",
            "arguments": { "frame": "never_journal_me" }
        }))?,
        3,
    )?;

    let queried = hub.dispatch_request(
        &mut caller,
        "log.query",
        to_map(json!({ "kind": "rpc", "limit": 20 }))?,
    )?;
    let records = queried
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing rpc records")?;
    assert_eq!(
        records.len(),
        1,
        "expected only 1 journaled service.call (blit skipped), got {records:?}"
    );
    let serialized = serde_json::to_string(records)?;
    assert!(
        !serialized.contains("my-secret-keystroke"),
        "redact_args value must never appear in journal: {serialized}"
    );
    assert!(
        !serialized.contains("sk-top-secret-value"),
        "secret argument must be redacted in journal: {serialized}"
    );
    assert!(
        !serialized.contains("never_journal_me"),
        "skip_journal action must never appear in journal: {serialized}"
    );
    let params_redacted = records[0]
        .get("payload")
        .and_then(|p| p.get("params_redacted"))
        .and_then(Value::as_object)
        .ok_or("missing params_redacted object")?;
    assert_eq!(
        params_redacted.get("service_id").and_then(Value::as_str),
        Some("policy-svc")
    );
    assert_eq!(
        params_redacted.get("action").and_then(Value::as_str),
        Some("write")
    );
    assert_eq!(
        params_redacted.get("timeout_ms").and_then(Value::as_u64),
        Some(2500)
    );
    let args = params_redacted
        .get("arguments")
        .and_then(Value::as_object)
        .ok_or("missing journaled arguments object")?;
    assert_eq!(args.get("input_bytes").and_then(Value::as_u64), Some(19));
    assert!(args.get("input").is_none());
    assert_eq!(
        args.get("api_key").and_then(Value::as_str),
        Some(owo_ctl::REDACTED)
    );
    assert_eq!(
        args.get("session_id").and_then(Value::as_str),
        Some("s-1")
    );
    Ok(())
}

#[test]
fn ratchet_reactor_runtime_has_zero_shadow_dispatch_maps_or_effect_discards() -> TestResult {
    let src = include_str!("../src/hub.rs");
    let prod_src = src
        .split("\n#[cfg(test)]")
        .next()
        .ok_or("missing #[cfg(test)] split in hub.rs")?;
    assert!(
        prod_src.len() < src.len(),
        "hub.rs must contain a #[cfg(test)] module split so prod ratchet does not scan tests"
    );

    let extract_block = |anchor: &str| -> Result<&str, Box<dyn std::error::Error>> {
        let start = prod_src
            .find(anchor)
            .ok_or_else(|| format!("missing '{anchor}' in hub.rs"))?;
        let rest = &prod_src[start..];
        let end = rest
            .find("\n}")
            .ok_or_else(|| format!("unterminated block for '{anchor}'"))?;
        Ok(&rest[..=end + 1])
    };

    let active_peer_struct = extract_block("\nstruct ActivePeer {")?;
    let active_fields: Vec<&str> = active_peer_struct
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                None
            } else {
                trimmed.split_once(':').map(|(k, _)| k.trim())
            }
        })
        .collect();
    assert_eq!(
        active_fields,
        vec![
            "ctx",
            "max_frame_bytes",
            "pending_blob",
            "registered_service"
        ],
        "ActivePeer must only hold connection/framing metadata (no shadow dispatch fields):\n{active_peer_struct}"
    );
    for forbidden_type in ["HashMap", "BTreeMap", "HashSet", "InflightTracker"] {
        assert!(
            !active_peer_struct.contains(forbidden_type),
            "ActivePeer must not embed '{forbidden_type}':\n{active_peer_struct}"
        );
    }

    let peer_state_struct = extract_block("\nstruct PeerState {")?;
    for forbidden_type in ["HashMap", "BTreeMap", "HashSet", "InflightTracker"] {
        assert!(
            !peer_state_struct.contains(forbidden_type),
            "PeerState must not embed '{forbidden_type}':\n{peer_state_struct}"
        );
    }

    let reactor_struct = extract_block("\nstruct ReactorRuntime {")?;
    let reactor_map_fields: Vec<&str> = reactor_struct
        .lines()
        .skip(1)
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.contains("HashMap")
                || trimmed.contains("BTreeMap")
                || trimmed.contains("HashSet")
                || trimmed.contains("InflightTracker")
            {
                trimmed.split(':').next().map(str::trim)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        reactor_map_fields,
        vec!["peers", "session_to_token"],
        "ReactorRuntime must hold no shadow dispatch/cold-start maps:\n{reactor_struct}"
    );

    let reactor_impl = extract_block("\nimpl ReactorRuntime {")?;
    for forbidden_in_reactor in [
        "redact_journal_arguments",
        "MAX_JOURNALED_SERVICE_CALL_BYTES",
        "let _ = self.live_dispatch_effects",
        "let _ = guard.dispatch_effects",
        "let _ = guard.dispatch_live_",
        "let _ = effects",
        "drop(effects)",
    ] {
        assert!(
            !reactor_impl.contains(forbidden_in_reactor),
            "impl ReactorRuntime must not contain '{forbidden_in_reactor}'"
        );
    }

    for required in [
        "#[must_use = \"DispatchEffect must be executed and never discarded\"]\n#[derive(Debug, Clone, PartialEq)]\npub enum DispatchEffect",
        "#[must_use = \"returned DispatchEffects must be executed by the caller\"]\n    pub fn dispatch_effects(",
        "#[must_use = \"returned DispatchEffects must be executed by the caller\"]\n    fn dispatch_live_service_call_effects(",
        "#[must_use = \"returned DispatchEffects must be executed by the caller\"]\n    fn dispatch_live_stream_open_effects(",
        "#[must_use = \"returned DispatchEffects must be executed by the caller\"]\n    fn live_dispatch_effects(",
    ] {
        assert!(
            prod_src.contains(required),
            "hub.rs must keep #[must_use] contract: '{required}'"
        );
    }
    for forbidden in [
        "last_effects",
        "last_dispatch_effects",
        "struct PendingForward",
        "struct ForwardedCallHandle",
        "struct InflightColdStart",
        "struct ColdStartWaiter",
        "fn drain_dispatch_io",
        "fn cancel_peer_request",
        "fn try_enqueue_cold_start",
        "fn resume_cold_start_waiters",
        "fn fail_all_waiters",
        "let _ = effects;",
    ] {
        assert!(
            !prod_src.contains(forbidden),
            "hub.rs must not contain shadow dispatch machinery, dead wire caches, or discarded effects: '{forbidden}'"
        );
    }

    let compact_prod: String = prod_src.chars().filter(|c| !c.is_whitespace()).collect();
    let direct_removals = compact_prod.matches(".forwarded_calls.remove(").count();
    assert_eq!(
        direct_removals, 3,
        "only evict_uncompleted_forwarded_call, take_completed_forwarded_call_by_caller, and take_forwarded_call_by_target may call forwarded_calls.remove, found {direct_removals}"
    );
    Ok(())
}
