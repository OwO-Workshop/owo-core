//! End-to-end Tier 1/2 verification suite for the `owod` 5-primitive microkernel,
//! Functional State Ownership, `&RawValue` zero-parse forwarding latency budget,
//! `stream.open` 1-FD `SCM_RIGHTS` + `MSG_CTRUNC`, `call_stack` cycle protection,
//! `(owner_pid, pidversion)` PID-reuse immunity, `CLOCK_UPTIME_RAW` TTLs,
//! `1.5s` boot-reconcile window, macOS `EVFILT_PROC` exit cleanup, `2s` hung-daemon eviction,
//! and `hub.draining` graceful `launchd` handoff.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, ClientIdentity, Clock, CtlClient, Envelope, ErrorCode, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, HelloParams, HubDrainingParams,
    HubDrainingReason, HubHandoffMode, MAX_FRAME_BYTES, MAX_OPEN_STREAMS_PER_PEER, PROTOCOL_NAME,
    PROTOCOL_VERSION, PeerCodeSigningIdentity, PeerRole, RegisterParams, ServiceHealthStatus,
    ShmRegion, StreamFdKind, StreamOpenParams, StreamOpenResult, StreamTransport, UptimeClock,
    connect_verified, decode_borrowed_raw_payload, read_frame, recv_stream_fd, write_frame,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub, SessionContext};
use owod::log_store::LogSubscriptionItem;
use owod::registry::{CIRCUIT_BREAKER_COOLDOWN_MS, EvictionReason, OwnerIdentity};
use owod::state_bus::{EventBus, EventDelivery, StateDelivery, StateTable};
use owod::stream_broker::{create_socketpair, relay_one_fd};
use serde_json::{Map, Value, json};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let dir = std::env::temp_dir().join(format!("ok-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path: dir })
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

/// Deterministic monotonic clock for verifying `1.5s` boot-reconcile, `2s` hung-daemon eviction,
/// and `CLOCK_UPTIME_RAW`-backed TTL expiry without wall-clock sleeps.
struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    fn advance(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, duration: Duration) {
        self.advance(u64::try_from(duration.as_millis()).unwrap_or(0));
    }
}

fn make_session(
    id: &str,
    role: PeerRole,
    service_id: Option<&str>,
    pid: i32,
    pidversion: i32,
    subscriber_id: u64,
    scm_rights: bool,
) -> SessionContext {
    let mut features = vec![
        FEATURE_INBAND_STREAMS.to_owned(),
        FEATURE_RPC_CANCEL.to_owned(),
    ];
    if scm_rights {
        features.push(FEATURE_SCM_RIGHTS.to_owned());
    }
    SessionContext {
        session_id: format!("ses_{id}"),
        client_id: format!("cli_{id}"),
        subscriber_id,
        role,
        service_id: service_id.map(str::to_owned),
        owner: OwnerIdentity::new(pid, pidversion),
        direct_local_socket: scm_rights,
        negotiated_features: features,
        peer_code_signing: None,
        protocol_version: Some(PROTOCOL_VERSION.to_string()),
        negotiated_protocol_version: Some(PROTOCOL_VERSION.to_string()),
        protocol_compat: None,
    }
}

fn sample_register_params(service_id: &str, pid: u32) -> RegisterParams {
    RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid,
        host_id: None,
        capabilities: vec!["state".to_owned()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    }
}

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn make_hello(role: PeerRole, name: &str, service_id: Option<&str>, with_scm: bool) -> HelloParams {
    let mut features = vec![
        FEATURE_INBAND_STREAMS.to_owned(),
        FEATURE_RPC_CANCEL.to_owned(),
    ];
    if with_scm {
        features.push(FEATURE_SCM_RIGHTS.to_owned());
    }
    HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role,
        client: ClientIdentity {
            instance_id: name.to_owned(),
            version: "2.0.0".to_owned(),
            pid: std::process::id(),
            service_id: service_id.map(str::to_owned),
        },
        capabilities: Vec::new(),
        features,
        required_features: Vec::new(),
    }
}

fn connect_client(
    sock_path: &Path,
    role: PeerRole,
    name: &str,
    service_id: Option<&str>,
    with_scm: bool,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let (stream, peer) = connect_verified(sock_path, Duration::from_secs(2))?;
    let mut client = CtlClient::from_stream(stream, peer);
    let _hello = client.handshake(&make_hello(role, name, service_id, with_scm))?;
    Ok(client)
}

#[test]
fn all_five_frozen_primitives_and_sixth_verb_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let shm_dir = tmp.path().join("shm");
    fs::create_dir_all(&shm_dir)?;
    fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;
    let comp_dir = tmp.path().join("components");
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let manifest_path = comp_dir.join("alpha.json");
    fs::write(
        &manifest_path,
        serde_json::to_string(&json!({
            "service_id": "alpha",
            "display_name": "Alpha Service",
            "version": "2.0.0",
            "executable_rel": "libexec/owo-alpha",
            "launch": { "kind": "launch_agent" }
        }))?,
    )?;
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;

    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut svc_ctx = make_session("alpha", PeerRole::Product, Some("alpha"), 1001, 1, 1, true);
    let mut cli_ctx = make_session("cli", PeerRole::Client, None, 1002, 1, 2, true);

    // 1. service.* (register, discover, health, component.rescan)
    let client_reg_err = hub
        .dispatch_request(
            &mut cli_ctx,
            "service.register",
            to_map(serde_json::to_value(sample_register_params("alpha", 1002))?)?,
        )
        .err()
        .ok_or("expected Forbidden when Client tries service.register")?;
    assert_eq!(client_reg_err.error_code(), ErrorCode::Forbidden);

    let reg = hub.dispatch_request(
        &mut svc_ctx,
        "service.register",
        to_map(serde_json::to_value(sample_register_params("alpha", 1001))?)?,
    )?;
    assert_eq!(reg.get("registered"), Some(&Value::Bool(true)));
    assert_eq!(reg.get("service_id"), Some(&Value::String("alpha".into())));

    let disc = hub.dispatch_request(&mut cli_ctx, "service.discover", Map::new())?;
    let products = disc
        .get("products")
        .and_then(Value::as_array)
        .ok_or("missing products array")?;
    assert_eq!(products.len(), 1);
    assert_eq!(
        products[0].get("service_id"),
        Some(&Value::String("alpha".into()))
    );

    let comps = hub.dispatch_request(&mut cli_ctx, "service.component.rescan", Map::new())?;
    let comp_arr = comps
        .get("components")
        .and_then(Value::as_array)
        .ok_or("missing components array")?;
    assert_eq!(comp_arr.len(), 1);
    assert_eq!(
        comp_arr[0].get("state"),
        Some(&Value::String("running".into()))
    );

    // 2. config.* (schema, set, get, export, reload, import_batch, tag, history, undo, rollback, write-scope)
    let schema = hub.dispatch_request(&mut cli_ctx, "config.schema", Map::new())?;
    assert!(
        schema
            .get("fields")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    );

    // Product daemons MUST NOT overwrite protected `display.*` or global undo/rollback.
    let prod_cfg_err = hub
        .dispatch_request(
            &mut svc_ctx,
            "config.set",
            to_map(json!({
                "entries": [{ "key": "display.mode", "value": "fun" }]
            }))?,
        )
        .err()
        .ok_or("expected product write-scope denial on display.mode")?;
    assert_eq!(prod_cfg_err.error_code(), ErrorCode::Forbidden);

    let prod_undo_err = hub
        .dispatch_request(&mut svc_ctx, "config.undo", Map::new())
        .err()
        .ok_or("expected Forbidden on product config.undo")?;
    assert_eq!(prod_undo_err.error_code(), ErrorCode::Forbidden);

    let set_res = hub.dispatch_request(
        &mut cli_ctx,
        "config.set",
        to_map(json!({
            "entries": [{ "key": "display.mode", "value": "boring" }]
        }))?,
    )?;
    assert_eq!(set_res.get("no_op"), Some(&Value::Bool(false)));
    let rev1 = set_res
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing config_rev")?;
    assert!(rev1 >= 1);

    // Optimistic concurrency `expected_rev` conflict fails closed.
    let conflict_err = hub
        .dispatch_request(
            &mut cli_ctx,
            "config.set",
            to_map(json!({
                "entries": [{ "key": "display.mode", "value": "fun" }],
                "expected_rev": rev1.saturating_add(99)
            }))?,
        )
        .err()
        .ok_or("expected Conflict on stale expected_rev")?;
    assert_eq!(conflict_err.error_code(), ErrorCode::Conflict);

    let _tag = hub.dispatch_request(
        &mut cli_ctx,
        "config.tag",
        to_map(json!({ "rev": rev1, "tag": "baseline" }))?,
    )?;
    let _imp = hub.dispatch_request(
        &mut cli_ctx,
        "config.import_batch",
        to_map(json!({
            "entries": [{ "key": "display.mode", "value": "fun" }]
        }))?,
    )?;
    let history = hub.dispatch_request(&mut cli_ctx, "config.history", Map::new())?;
    assert!(
        history
            .get("rows")
            .and_then(Value::as_array)
            .is_some_and(|r| r.len() >= 2)
    );

    let _rb = hub.dispatch_request(
        &mut cli_ctx,
        "config.rollback",
        to_map(json!({ "tag": "baseline" }))?,
    )?;
    let get_res = hub.dispatch_request(
        &mut cli_ctx,
        "config.get",
        to_map(json!({ "key": "display.mode" }))?,
    )?;
    assert_eq!(get_res.get("value"), Some(&Value::String("boring".into())));

    let export_res = hub.dispatch_request(&mut cli_ctx, "config.export", Map::new())?;
    assert_eq!(
        export_res
            .get("config")
            .and_then(|c| c.get("display.mode")),
        Some(&Value::String("boring".into()))
    );

    let reload_res = hub.dispatch_request(&mut cli_ctx, "config.reload", Map::new())?;
    assert!(reload_res.get("config_rev").and_then(Value::as_u64).is_some());

    // 3. state.* / events.* (publish, get, watch, emit, subscribe, unsubscribe, anti-spoof)
    let _pub_res = hub.dispatch_request(
        &mut svc_ctx,
        "state.publish",
        to_map(json!({
            "service_id": "alpha",
            "key": "status",
            "summary_state": "working",
            "payload": { "jobs": 3 }
        }))?,
    )?;
    let state_get = hub.dispatch_request(
        &mut cli_ctx,
        "state.get",
        to_map(json!({ "service_id": "alpha" }))?,
    )?;
    let entries = state_get
        .get("entries")
        .and_then(Value::as_array)
        .ok_or("missing state entries")?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].get("key"), Some(&Value::String("status".into())));

    // Client peers MUST NOT spoof `events.emit` (including `source_service: "owod"`).
    let spoof_ev = hub
        .dispatch_request(
            &mut cli_ctx,
            "events.emit",
            to_map(json!({
                "topic": "config.changed",
                "source_service": "owod",
                "payload": {}
            }))?,
        )
        .err()
        .ok_or("expected Forbidden when Client spoofs events.emit")?;
    assert_eq!(spoof_ev.error_code(), ErrorCode::Forbidden);

    let _sub_res = hub.dispatch_request(
        &mut cli_ctx,
        "events.subscribe",
        to_map(json!({ "topics": ["alpha.*"] }))?,
    )?;
    let emit_res = hub.dispatch_request(
        &mut svc_ctx,
        "events.emit",
        to_map(json!({
            "topic": "alpha.ready",
            "source_service": "alpha",
            "payload": { "ok": true }
        }))?,
    )?;
    let ev1_seq = emit_res
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or("missing event seq")?;
    let delivered = hub.drain_event_subscriber(cli_ctx.subscriber_id);
    assert_eq!(delivered.len(), 1);
    assert!(matches!(&delivered[0], EventDelivery::Event(e) if e.topic == "alpha.ready"));

    let _emit2 = hub.dispatch_request(
        &mut svc_ctx,
        "events.emit",
        to_map(json!({
            "topic": "alpha.done",
            "source_service": "alpha",
            "payload": { "ok": true }
        }))?,
    )?;
    let replayed_sub = hub.dispatch_request(
        &mut cli_ctx,
        "events.subscribe",
        to_map(json!({
            "topics": ["alpha.*"],
            "hub_epoch": hub.hub_epoch(),
            "since_seq": ev1_seq
        }))?,
    )?;
    assert_eq!(
        replayed_sub.get("resync_required"),
        Some(&Value::Bool(false))
    );
    assert_eq!(
        replayed_sub
            .get("replayed_events")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    let unsub = hub.dispatch_request(
        &mut cli_ctx,
        "events.unsubscribe",
        to_map(json!({ "topics": ["alpha.*"] }))?,
    )?;
    assert_eq!(
        unsub
            .get("subscribed")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );

    // 4. log.* via `dispatch_request` (persistent `log.subscribe` + self-log suppression + FTS5)
    let _cli_log_sub = hub.dispatch_request(
        &mut cli_ctx,
        "log.subscribe",
        to_map(json!({ "service": "alpha", "ring_capacity": 8 }))?,
    )?;
    // Product `alpha` subscribing defaults `exclude_service = Some("alpha")` (CHARTER §6 #2).
    let _svc_log_sub = hub.dispatch_request(
        &mut svc_ctx,
        "log.subscribe",
        to_map(json!({ "ring_capacity": 8 }))?,
    )?;
    hub.dispatch_notify(
        &mut svc_ctx,
        "log.emit",
        to_map(json!({
            "level": "info",
            "service": "alpha",
            "kind": "event",
            "message": "microkernel ready marker",
            "payload": { "phase": 1 }
        }))?,
    )?;
    let cli_items = hub.drain_log_subscriber(cli_ctx.subscriber_id);
    assert!(matches!(
        cli_items.first(),
        Some(LogSubscriptionItem::Record(rec)) if rec.message.contains("microkernel ready marker")
    ));
    assert!(
        hub.drain_log_subscriber(svc_ctx.subscriber_id).is_empty(),
        "product log.subscribe must suppress self-emitted logs by default"
    );

    let log_query = hub.dispatch_request(
        &mut cli_ctx,
        "log.query",
        to_map(json!({ "fts_query": "microkernel" }))?,
    )?;
    let records = log_query
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing log records")?;
    assert_eq!(records.len(), 1);

    // 5. stream.open (fd, shm, inband)
    let stream_fd = hub.dispatch_request(
        &mut cli_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "alpha",
            "purpose": "pty.main",
            "transports": ["fd", "inband"],
            "fd_kind": "socket"
        }))?,
    )?;
    assert_eq!(stream_fd.get("transport"), Some(&Value::String("fd".into())));

    let stream_shm = hub.dispatch_request(
        &mut cli_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "alpha",
            "purpose": "frames.v1",
            "transports": ["shm"],
            "fd_kind": "shm",
            "max_bytes": 4096
        }))?,
    )?;
    assert_eq!(
        stream_shm.get("transport"),
        Some(&Value::String("shm".into()))
    );

    let mut remote_ctx = make_session("remote", PeerRole::Client, None, 1003, 1, 3, false);
    let stream_inband = hub.dispatch_request(
        &mut remote_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "alpha",
            "purpose": "pty.remote",
            "transports": ["fd", "inband"]
        }))?,
    )?;
    assert_eq!(
        stream_inband.get("transport"),
        Some(&Value::String("inband".into()))
    );

    // Strict 5-primitive freeze: 6th kernel verb / retired visual RPC MUST fail closed.
    for forbidden in ["theme.set", "visual.set", "sixth.verb"] {
        let err = hub
            .dispatch_request(&mut cli_ctx, forbidden, Map::new())
            .err()
            .ok_or("expected MethodNotFound")?;
        assert_eq!(err.error_code(), ErrorCode::MethodNotFound);
    }

    Ok(())
}

#[test]
fn stream_open_one_fd_scm_rights_msg_ctrunc_quota_and_team_id_shm()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let shm_dir = tmp.path().join("shm");
    fs::create_dir_all(&shm_dir)?;
    fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;

    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Connect a product service peer and register it.
    let mut svc_client = connect_client(
        &sock_path,
        PeerRole::Product,
        "owo-ptyd-test",
        Some("ptyd"),
        true,
    )?;
    let _reg = svc_client.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "ptyd",
            std::process::id(),
        ))?)?,
    )?;

    // Connect a caller peer and request `stream.open` with `fd` (`socketpair`).
    let caller = connect_client(&sock_path, PeerRole::Client, "owo-mux-test", None, true)?;
    let mut caller_io = caller.into_inner();
    let req_env = Envelope::Req {
        id: 3,
        method: "stream.open".into(),
        params: to_map(json!({
            "service_id": "ptyd",
            "purpose": "pty.s1",
            "transports": ["fd"],
            "fd_kind": "socket"
        }))?,
    };
    write_frame(&mut caller_io, &req_env, MAX_FRAME_BYTES)?;

    // Caller receives ResOk + 1 FD via `SCM_RIGHTS`.
    let res_env = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
    let Envelope::ResOk { result, .. } = res_env else {
        return Err(format!("expected ResOk for stream.open, got {res_env:?}").into());
    };
    let opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(opened.transport, StreamTransport::Fd);
    assert_eq!(opened.fd_kind, Some(StreamFdKind::Socket));

    let mut caller_tag = [0u8; 4];
    let (n_caller, caller_data_fd) =
        recv_stream_fd(caller_io.as_raw_fd(), &mut caller_tag, StreamFdKind::Socket)?;
    assert_eq!(n_caller, 4);
    assert_eq!(u32::from_be_bytes(caller_tag), opened.stream_id);

    // Service peer receives `stream.open` notify + its paired 1 FD via `SCM_RIGHTS`.
    let mut svc_io = svc_client.into_inner();
    let svc_notify = read_frame(&mut svc_io, MAX_FRAME_BYTES)?;
    assert!(matches!(svc_notify, Envelope::Notify { ref method, .. } if method == "stream.open"));
    let mut svc_tag = [0u8; 4];
    let (n_svc, svc_data_fd) =
        recv_stream_fd(svc_io.as_raw_fd(), &mut svc_tag, StreamFdKind::Socket)?;
    assert_eq!(n_svc, 4);
    assert_eq!(u32::from_be_bytes(svc_tag), opened.stream_id);

    // Stop the hub completely — live `socketpair` data plane MUST survive with 0% hub CPU.
    server.stop();

    let mut caller_sock = UnixStream::from(caller_data_fd);
    let mut svc_sock = UnixStream::from(svc_data_fd);
    caller_sock.write_all(b"hello-zero-hub-cpu")?;
    let mut recv_buf = [0u8; 18];
    svc_sock.read_exact(&mut recv_buf)?;
    assert_eq!(&recv_buf, b"hello-zero-hub-cpu");

    // Verify `shm` unlinked 0600 seqlock FD relay.
    let (region, shm_fd) = ShmRegion::create_unlinked(&shm_dir, 256)?;
    let _seq = region.write_slot(b"frame-60hz", 0)?;
    let (a, b) = create_socketpair()?;
    let (c, d) = create_socketpair()?;
    owo_ctl::send_stream_fd(a.as_raw_fd(), b"S", std::os::fd::AsFd::as_fd(&shm_fd))?;
    drop(shm_fd);
    let mut relay_buf = [0u8; 4];
    let relayed = relay_one_fd(b.as_raw_fd(), c.as_raw_fd(), StreamFdKind::Shm, &mut relay_buf)?;
    assert_eq!(relayed, 1);
    let mut dst_buf = [0u8; 4];
    let (_n, dst_shm_fd) = recv_stream_fd(d.as_raw_fd(), &mut dst_buf, StreamFdKind::Shm)?;
    let mapped = ShmRegion::map_from_fd(&dst_shm_fd, false)?;
    let mut payload_out = Vec::new();
    let (_read_seq, _flags) = mapped.read_slot(&mut payload_out, 8)?;
    assert_eq!(payload_out, b"frame-60hz");

    // Reject smuggled legacy `direct_socket_path` fail-closed.
    let bad_params: StreamOpenParams = serde_json::from_value(json!({
        "service_id": "ptyd",
        "purpose": "pty.legacy",
        "transports": ["fd"],
        "direct_socket_path": "/tmp/forbidden.sock"
    }))?;
    assert_eq!(
        bad_params.validate().err().map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedTransport)
    );

    // Enforce Team-ID SHM gate on BOTH `transports: ["shm"]` AND `transports: ["fd"], fd_kind: "shm"`.
    let mut team_cfg = HubConfig::in_dir(&tmp.path().join("team"));
    team_cfg.shm_dir = Some(shm_dir.clone());
    team_cfg.server.enforce_team_id_for_owo = true;
    team_cfg.server.required_team_id = Some("TEAM123456".to_owned());
    let mut team_hub = MicrokernelHub::open(team_cfg)?;
    let mut unsigned_ctx = make_session("unsigned", PeerRole::Client, None, 7101, 1, 1, true);
    let shm_via_fd_err = team_hub
        .dispatch_request(
            &mut unsigned_ctx,
            "stream.open",
            to_map(json!({
                "service_id": "ptyd",
                "purpose": "frames.v1",
                "transports": ["fd"],
                "fd_kind": "shm",
                "max_bytes": 4096
            }))?,
        )
        .err()
        .ok_or("expected UnsupportedTransport when unsigned peer requests fd+shm")?;
    assert_eq!(
        shm_via_fd_err.error_code(),
        ErrorCode::UnsupportedTransport
    );

    // Signed matching Team-ID peer succeeds and enforces 32-stream per-peer quota.
    unsigned_ctx.peer_code_signing = Some(PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.mux".into()),
        team_identifier: Some("TEAM123456".into()),
        is_adhoc: false,
        is_valid: true,
    });
    for i in 0..MAX_OPEN_STREAMS_PER_PEER {
        let _ = team_hub.dispatch_request(
            &mut unsigned_ctx,
            "stream.open",
            to_map(json!({
                "service_id": "ptyd",
                "purpose": format!("stream.s{i}"),
                "transports": ["inband"]
            }))?,
        )?;
    }
    let quota_err = team_hub
        .dispatch_request(
            &mut unsigned_ctx,
            "stream.open",
            to_map(json!({
                "service_id": "ptyd",
                "purpose": "stream.overflow",
                "transports": ["inband"]
            }))?,
        )
        .err()
        .ok_or("expected TooManyInflight on 33rd stream")?;
    assert_eq!(quota_err.error_code(), ErrorCode::TooManyInflight);

    // Real kernel `MSG_CTRUNC` test: send 16 FDs (> MAX_RECV_CMSG_FDS = 8) in a single
    // `sendmsg(SCM_RIGHTS)` so Darwin sets `MSG_CTRUNC` on `recvmsg(2)` -> fail-closed
    // `InvalidFrame` with zero leaked FDs.
    let (tx_sock, rx_sock) = create_socketpair()?;
    let mut pipes: Vec<OwnedFd> = Vec::with_capacity(16);
    for _ in 0..8 {
        let (p0, p1) = create_socketpair()?;
        pipes.push(p0);
        pipes.push(p1);
    }
    let raw_fds: Vec<RawFd> = pipes.iter().map(AsRawFd::as_raw_fd).collect();
    send_many_fds(tx_sock.as_raw_fd(), b"X", &raw_fds)?;
    drop(pipes);

    let mut trunc_buf = [0u8; 4];
    let trunc_err = recv_stream_fd(rx_sock.as_raw_fd(), &mut trunc_buf, StreamFdKind::Socket)
        .err()
        .ok_or("expected MSG_CTRUNC failure")?;
    assert_eq!(trunc_err.error_code(), ErrorCode::InvalidFrame);

    // Sending 0 FDs (plain byte write without ancillary FD) also fails closed with `InvalidFrame`.
    let (plain_tx, plain_rx) = create_socketpair()?;
    let mut plain_writer = UnixStream::from(plain_tx);
    plain_writer.write_all(b"Z")?;
    let mut zero_fd_buf = [0u8; 4];
    let zero_err = recv_stream_fd(plain_rx.as_raw_fd(), &mut zero_fd_buf, StreamFdKind::Socket)
        .err()
        .ok_or("expected 0-FD failure")?;
    assert_eq!(zero_err.error_code(), ErrorCode::InvalidFrame);

    Ok(())
}

/// Test helper that sends `fds.len()` descriptors in one `SCM_RIGHTS` control message
/// to provoke real kernel `MSG_CTRUNC` on the receiver.
fn send_many_fds(
    sock_fd: RawFd,
    payload: &[u8],
    fds: &[RawFd],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let fd_bytes = std::mem::size_of_val(fds) as libc::c_uint;
    // SAFETY: `CMSG_SPACE` is a pure size calculation.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(std::mem::size_of::<u64>())];
    // SAFETY: `msghdr` is a plain C POD struct where all-zero initialization is valid.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space as _;

    // SAFETY: `msg_control` is aligned and sized via `CMSG_SPACE`.
    let cmsg = std::ptr::NonNull::new(unsafe { libc::CMSG_FIRSTHDR(&msg) })
        .ok_or("CMSG_FIRSTHDR returned null")?;
    // SAFETY: `cmsg` points within `cmsg_buf` with room for `fds.len()` `RawFd` values.
    unsafe {
        (*cmsg.as_ptr()).cmsg_level = libc::SOL_SOCKET;
        (*cmsg.as_ptr()).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg.as_ptr()).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
        let data = libc::CMSG_DATA(cmsg.as_ptr());
        for (i, &fd) in fds.iter().enumerate() {
            std::ptr::write_unaligned(
                data.add(i * std::mem::size_of::<RawFd>()).cast::<RawFd>(),
                fd,
            );
        }
        let rc = libc::sendmsg(sock_fd, &msg, 0);
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[test]
fn zero_parse_raw_value_forwarding_meets_latency_budget_and_nonblocking_mutual_calls()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut target_ctx = make_session("echo", PeerRole::Product, Some("echo"), 2001, 1, 1, true);
    let caller_ctx = make_session("caller", PeerRole::Client, None, 2002, 1, 2, true);

    hub.dispatch_request(
        &mut target_ctx,
        "service.register",
        to_map(serde_json::to_value(sample_register_params("echo", 2001))?)?,
    )?;

    // Realistic hot-path control-plane RPC (`service.call` + `&RawValue` response rewrite).
    let raw_req_json = serde_json::to_vec(&json!({
        "type": "req",
        "id": 11,
        "method": "service.call",
        "params": {
            "service_id": "echo",
            "action": "transform",
            "arguments": { "key": "k1", "pressed": true, "meta": { "source": "pad", "seq": 42 } },
            "timeout_ms": 5000
        }
    }))?;
    let raw_res_json = serde_json::to_vec(&json!({
        "type": "res",
        "id": 42,
        "ok": true,
        "result": { "ok": true, "applied": true, "seq": 42 }
    }))?;

    // Warmup
    for _ in 0..200 {
        let fwd =
            hub.prepare_zero_parse_service_call(&caller_ctx, &raw_req_json, 42, MAX_FRAME_BYTES)?;
        let (_resp, err_code) = MicrokernelHub::rewrite_zero_parse_response(
            &raw_res_json,
            fwd.caller_req_id,
            MAX_FRAME_BYTES,
        )?;
        assert!(err_code.is_none());
    }

    // Measure 1,000 zero-parse round-trip microkernel forwardings (request + response rewrite).
    let mut samples_ns = Vec::with_capacity(1_000);
    for _ in 0..1_000 {
        let start = Instant::now();
        let fwd = hub.prepare_zero_parse_service_call(
            &caller_ctx,
            &raw_req_json,
            42,
            MAX_FRAME_BYTES,
        )?;
        let (resp_frame, err_code) = MicrokernelHub::rewrite_zero_parse_response(
            &raw_res_json,
            fwd.caller_req_id,
            MAX_FRAME_BYTES,
        )?;
        let elapsed_ns = start.elapsed().as_nanos();
        assert!(err_code.is_none());
        assert!(resp_frame.len() > 4);
        samples_ns.push(elapsed_ns);
    }
    samples_ns.sort_unstable();
    let p50_us = samples_ns[samples_ns.len() / 2] as f64 / 1_000.0;
    let p99_us = samples_ns[(samples_ns.len() * 99) / 100] as f64 / 1_000.0;
    let (p50_budget_us, p99_budget_us) = if cfg!(debug_assertions) {
        (250.0, 1_000.0)
    } else {
        (50.0, 150.0)
    };
    assert!(
        p50_us < p50_budget_us,
        "zero-parse forwarding p50 {p50_us:.2}us exceeded {p50_budget_us:.0}us budget"
    );
    assert!(
        p99_us < p99_budget_us,
        "zero-parse forwarding p99 {p99_us:.2}us exceeded {p99_budget_us:.0}us budget"
    );

    // Verify large nested payload preserves untouched `&RawValue` JSON verbatim.
    let nested_items: Vec<Value> = (0..32)
        .map(|i| json!({ "idx": i, "label": format!("slot-{i}"), "tags": ["a", "b", "c"] }))
        .collect();
    let large_req_json = serde_json::to_vec(&json!({
        "type": "req",
        "id": 13,
        "method": "service.call",
        "params": {
            "service_id": "echo",
            "action": "transform",
            "arguments": { "batch": nested_items, "meta": { "preserve": true } },
            "timeout_ms": 5000
        }
    }))?;
    let fwd =
        hub.prepare_zero_parse_service_call(&caller_ctx, &large_req_json, 42, MAX_FRAME_BYTES)?;
    let decoded = decode_borrowed_raw_payload(&fwd.wire_frame[4..])?;
    assert!(matches!(
        decoded,
        owo_ctl::BorrowedRawEnvelope::Req { id: 42, ref method, .. } if method == "service.call"
    ));

    // Prove live non-blocking mutual concurrent `A <-> B` `service.call` over `HubServer`
    // completes with zero deadlock.
    let sock_path = tmp.path().join("owod.sock");
    let live_hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("live")))?;
    let mut server = HubServer::bind(&sock_path, live_hub)?;

    let mut svc_a = connect_client(&sock_path, PeerRole::Product, "svc-a", Some("svc-a"), true)?;
    let _ = svc_a.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "svc-a",
            std::process::id(),
        ))?)?,
    )?;
    let mut svc_b = connect_client(&sock_path, PeerRole::Product, "svc-b", Some("svc-b"), true)?;
    let _ = svc_b.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "svc-b",
            std::process::id(),
        ))?)?,
    )?;

    // Both A and B send simultaneous `service.call`s to each other BEFORE either replies!
    let mut a_io = svc_a.into_inner();
    let mut b_io = svc_b.into_inner();
    write_frame(
        &mut a_io,
        &Envelope::Req {
            id: 5,
            method: "service.call".into(),
            params: to_map(json!({
                "service_id": "svc-b",
                "action": "ping",
                "arguments": { "from": "a" }
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    write_frame(
        &mut b_io,
        &Envelope::Req {
            id: 5,
            method: "service.call".into(),
            params: to_map(json!({
                "service_id": "svc-a",
                "action": "ping",
                "arguments": { "from": "b" }
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;

    // Both receive each other's forwarded call (with caller seeded in `call_stack`!) and reply.
    let req_at_b = read_frame(&mut b_io, MAX_FRAME_BYTES)?;
    let Envelope::Req {
        id: b_fwd_id,
        params: b_params,
        ..
    } = req_at_b
    else {
        return Err(format!("expected Req at svc-b, got {req_at_b:?}").into());
    };
    assert_eq!(b_params.get("call_stack"), Some(&json!(["svc-a", "svc-b"])));

    let req_at_a = read_frame(&mut a_io, MAX_FRAME_BYTES)?;
    let Envelope::Req {
        id: a_fwd_id,
        params: a_params,
        ..
    } = req_at_a
    else {
        return Err(format!("expected Req at svc-a, got {req_at_a:?}").into());
    };
    assert_eq!(a_params.get("call_stack"), Some(&json!(["svc-b", "svc-a"])));

    write_frame(
        &mut b_io,
        &Envelope::ResOk {
            id: b_fwd_id,
            result: to_map(json!({ "reply": "from-b" }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    write_frame(
        &mut a_io,
        &Envelope::ResOk {
            id: a_fwd_id,
            result: to_map(json!({ "reply": "from-a" }))?,
        },
        MAX_FRAME_BYTES,
    )?;

    let res_at_a = read_frame(&mut a_io, MAX_FRAME_BYTES)?;
    assert!(matches!(
        res_at_a,
        Envelope::ResOk { id: 5, ref result } if result.get("reply") == Some(&json!("from-b"))
    ));
    let res_at_b = read_frame(&mut b_io, MAX_FRAME_BYTES)?;
    assert!(matches!(
        res_at_b,
        Envelope::ResOk { id: 5, ref result } if result.get("reply") == Some(&json!("from-a"))
    ));

    server.stop();
    Ok(())
}

#[test]
fn functional_state_ownership_forbids_cross_owner_and_non_product_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;

    let mut buddy = make_session("buddy", PeerRole::Product, Some("buddy"), 3001, 1, 1, true);
    let mut other = make_session("mux", PeerRole::Product, Some("mux"), 3002, 1, 2, true);
    let mut consumer = make_session("client", PeerRole::Client, None, 3003, 1, 3, true);

    // Owner publishes immutable snapshot -> succeeds.
    let delta1 = hub.dispatch_request(
        &mut buddy,
        "state.publish",
        to_map(json!({
            "service_id": "buddy",
            "key": "mood",
            "summary_state": "happy",
            "payload": { "xp": 10 }
        }))?,
    )?;
    let first_seq = delta1
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or("missing seq")?;

    // Cross-owner product write fails closed with `FORBIDDEN`.
    let cross_err = hub
        .dispatch_request(
            &mut other,
            "state.publish",
            to_map(json!({
                "service_id": "buddy",
                "key": "mood",
                "payload": { "xp": 9999 }
            }))?,
        )
        .err()
        .ok_or("expected cross-owner FORBIDDEN")?;
    assert_eq!(cross_err.error_code(), ErrorCode::Forbidden);

    // Read-only `PeerRole::Client` fails closed with `FORBIDDEN` on `state.publish` and `state.lease`.
    let client_pub_err = hub
        .dispatch_request(
            &mut consumer,
            "state.publish",
            to_map(json!({
                "service_id": "buddy",
                "key": "mood",
                "payload": { "tampered": true }
            }))?,
        )
        .err()
        .ok_or("expected non-product FORBIDDEN")?;
    assert_eq!(client_pub_err.error_code(), ErrorCode::Forbidden);

    let client_lease_err = hub
        .dispatch_request(
            &mut consumer,
            "state.lease",
            to_map(json!({
                "namespace": "buddy",
                "key": "oled",
                "tier": 3,
                "ttl_ms": 5_000
            }))?,
        )
        .err()
        .ok_or("expected non-product FORBIDDEN on state.lease")?;
    assert_eq!(client_lease_err.error_code(), ErrorCode::Forbidden);

    // Consumers (`Client` and other `Product`s) can read `state.get` and subscribe via `state.watch`.
    for reader in [&mut other, &mut consumer] {
        let got = hub.dispatch_request(
            reader,
            "state.get",
            to_map(json!({ "service_id": "buddy", "key": "mood" }))?,
        )?;
        let entries = got
            .get("entries")
            .and_then(Value::as_array)
            .ok_or("missing entries")?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].get("payload"), Some(&json!({ "xp": 10 })));
    }

    // Publish second update and verify `{ hub_epoch, since_seq }` replay vs stale-epoch resync.
    let _delta2 = hub.dispatch_request(
        &mut buddy,
        "state.publish",
        to_map(json!({
            "service_id": "buddy",
            "key": "mood",
            "summary_state": "working",
            "payload": { "xp": 20 }
        }))?,
    )?;

    let replay_watch = hub.dispatch_request(
        &mut consumer,
        "state.watch",
        to_map(json!({
            "service_id": "buddy",
            "hub_epoch": hub.hub_epoch(),
            "since_seq": first_seq
        }))?,
    )?;
    assert_eq!(
        replay_watch.get("resync_required"),
        Some(&Value::Bool(false))
    );
    let replayed = replay_watch
        .get("replayed_deltas")
        .and_then(Value::as_array)
        .ok_or("missing replayed_deltas")?;
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].get("payload"), Some(&json!({ "xp": 20 })));

    let stale_watch = hub.dispatch_request(
        &mut other,
        "state.watch",
        to_map(json!({
            "service_id": "buddy",
            "hub_epoch": hub.hub_epoch().wrapping_add(99),
            "since_seq": first_seq
        }))?,
    )?;
    assert_eq!(stale_watch.get("resync_required"), Some(&Value::Bool(true)));

    Ok(())
}

#[test]
fn drop_oldest_rings_emit_monotonic_lagged_notices() -> Result<(), Box<dyn std::error::Error>> {
    let seq = Arc::new(AtomicU64::new(1));
    let mut table = StateTable::new(7, Arc::clone(&seq));
    let _ = table.watch(
        1,
        owo_ctl::StateWatchParams {
            service_id: Some("alpha".into()),
            ..Default::default()
        },
        2,
        1_000,
    )?;

    for i in 0..5u64 {
        let _ = table.publish(
            PeerRole::Product,
            Some("alpha"),
            OwnerIdentity::new(100, 1),
            "ses_1".into(),
            None,
            owo_ctl::StatePublishParams {
                service_id: "alpha".into(),
                key: format!("k{i}"),
                summary_state: None,
                payload: to_map(json!({ "i": i }))?,
                host_id: None,
            },
            None,
            1_000 + i,
            1_000 + i,
        )?;
    }

    let state_items = table.drain_watcher(1);
    assert_eq!(state_items.len(), 3); // 1 Lagged + 2 newest Deltas
    let StateDelivery::Lagged(lag) = &state_items[0] else {
        return Err("expected StateDelivery::Lagged first".into());
    };
    let StateDelivery::Delta(first_retained) = &state_items[1] else {
        return Err("expected StateDelivery::Delta second".into());
    };
    assert_eq!(lag.dropped_count, 3);
    assert!(
        lag.seq < first_retained.seq,
        "lag watermark seq must remain strictly monotonic before retained deltas"
    );

    let mut bus = EventBus::new(7, Arc::clone(&seq), None);
    let _ = bus.subscribe(
        2,
        owo_ctl::EventSubscribeParams {
            topics: vec!["alpha.*".into()],
            hub_epoch: None,
            since_seq: None,
            extra: Map::new(),
        },
        2,
    )?;
    for i in 0..4u64 {
        let _ = bus.emit_from_peer(
            PeerRole::Product,
            Some("alpha"),
            owo_ctl::EventEmitParams {
                topic: format!("alpha.ev{i}"),
                source_service: "alpha".into(),
                payload: to_map(json!({ "i": i }))?,
                hub_epoch: None,
                seq: None,
                origin_host: None,
                hop_count: None,
            },
        )?;
    }
    let ev_items = bus.drain_subscriber(2);
    assert_eq!(ev_items.len(), 3);
    let EventDelivery::Lagged(ev_lag) = &ev_items[0] else {
        return Err("expected EventDelivery::Lagged first".into());
    };
    let EventDelivery::Event(first_ev) = &ev_items[1] else {
        return Err("expected EventDelivery::Event second".into());
    };
    assert_eq!(ev_lag.dropped_count, 2);
    assert!(ev_lag.seq < first_ev.seq);
    Ok(())
}

#[test]
fn call_stack_cycle_detection_and_circuit_breaker_half_open_recovery()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let clock = Arc::new(ManualClock::new(20_000));
    let mut hub = MicrokernelHub::open_with_clock(
        HubConfig::in_dir(tmp.path()),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;

    let mut svc_a = make_session("a", PeerRole::Product, Some("svc-a"), 4001, 1, 1, true);
    let mut svc_b = make_session("b", PeerRole::Product, Some("svc-b"), 4002, 1, 2, true);
    hub.dispatch_request(
        &mut svc_a,
        "service.register",
        to_map(serde_json::to_value(sample_register_params("svc-a", 4001))?)?,
    )?;
    hub.dispatch_request(
        &mut svc_b,
        "service.register",
        to_map(serde_json::to_value(sample_register_params("svc-b", 4002))?)?,
    )?;

    // 1. Direct self-call A -> A returns `CycleDetected`.
    let self_call = serde_json::to_vec(&json!({
        "type": "req",
        "id": 1,
        "method": "service.call",
        "params": { "service_id": "svc-a", "action": "ping", "arguments": {} }
    }))?;
    let err = hub
        .prepare_zero_parse_service_call(&svc_a, &self_call, 2, MAX_FRAME_BYTES)
        .err()
        .ok_or("expected direct self-call CycleDetected")?;
    assert_eq!(err.error_code(), ErrorCode::CycleDetected);

    // 2. Chained A -> B (empty initial `call_stack`) seeds `svc-a` so B -> A fails closed!
    let a_to_b = serde_json::to_vec(&json!({
        "type": "req",
        "id": 2,
        "method": "service.call",
        "params": { "service_id": "svc-b", "action": "step", "arguments": {} }
    }))?;
    let fwd_ab = hub.prepare_zero_parse_service_call(&svc_a, &a_to_b, 4, MAX_FRAME_BYTES)?;
    assert_eq!(fwd_ab.routing.next_call_stack, vec!["svc-a", "svc-b"]);

    let b_to_a = serde_json::to_vec(&json!({
        "type": "req",
        "id": 3,
        "method": "service.call",
        "params": {
            "service_id": "svc-a",
            "action": "ping",
            "arguments": {},
            "call_stack": fwd_ab.routing.next_call_stack
        }
    }))?;
    for _ in 0..6 {
        let loop_err = hub
            .prepare_zero_parse_service_call(&svc_b, &b_to_a, 6, MAX_FRAME_BYTES)
            .err()
            .ok_or("expected chained loop CycleDetected")?;
        assert_eq!(loop_err.error_code(), ErrorCode::CycleDetected);
        let now = hub.now_mono_ms();
        hub.registry_mut()
            .record_call_error("svc-a", ErrorCode::CycleDetected, now);
    }

    // 3. Depth > 8 (`MAX_CALL_STACK_DEPTH`) fails closed with `CycleDetected`.
    let deep_call = serde_json::to_vec(&json!({
        "type": "req",
        "id": 4,
        "method": "service.call",
        "params": {
            "service_id": "svc-a",
            "action": "ping",
            "arguments": {},
            "call_stack": ["s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8"]
        }
    }))?;
    let deep_err = hub
        .prepare_zero_parse_service_call(&svc_b, &deep_call, 8, MAX_FRAME_BYTES)
        .err()
        .ok_or("expected depth overflow CycleDetected")?;
    assert_eq!(deep_err.error_code(), ErrorCode::CycleDetected);

    // 4. Five `Timeout` faults trip the breaker (`Open`), cooldown opens `HalfOpen`, a non-fault
    //    `InvalidParams` probe does NOT wedge `HalfOpen`, and a success closes the breaker!
    let valid_call = serde_json::to_vec(&json!({
        "type": "req",
        "id": 5,
        "method": "service.call",
        "params": {
            "service_id": "svc-a",
            "action": "ping",
            "arguments": { "clean": true }
        }
    }))?;
    let t0 = clock.now_ms();
    for _ in 0..5 {
        hub.registry_mut()
            .record_call_error("svc-a", ErrorCode::Timeout, t0);
    }
    let open_err = hub
        .prepare_zero_parse_service_call(&svc_b, &valid_call, 10, MAX_FRAME_BYTES)
        .err()
        .ok_or("expected circuit_open Unavailable")?;
    assert_eq!(open_err.error_code(), ErrorCode::Unavailable);

    // Advance past 30s cooldown -> HalfOpen allows single probe.
    clock.advance(CIRCUIT_BREAKER_COOLDOWN_MS);
    let _probe1 = hub.prepare_zero_parse_service_call(&svc_b, &valid_call, 12, MAX_FRAME_BYTES)?;
    // Non-fault error (`InvalidParams`) must release `HalfOpen.probe_in_flight`, never wedging!
    hub.registry_mut()
        .record_call_error("svc-a", ErrorCode::InvalidParams, clock.now_ms());
    let _probe2 = hub.prepare_zero_parse_service_call(&svc_b, &valid_call, 14, MAX_FRAME_BYTES)?;
    hub.registry_mut()
        .record_call_success("svc-a", clock.now_ms());
    // Now Closed: multiple calls pass freely.
    let _after1 = hub.prepare_zero_parse_service_call(&svc_b, &valid_call, 16, MAX_FRAME_BYTES)?;
    let _after2 = hub.prepare_zero_parse_service_call(&svc_b, &valid_call, 18, MAX_FRAME_BYTES)?;

    Ok(())
}

#[test]
fn component_rescan_fails_closed_on_symlinks_permissions_traversal_and_oversize()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. Symlink directory refused.
    let tmp1 = TempDir::new()?;
    let real_dir = tmp1.path().join("real");
    fs::create_dir_all(&real_dir)?;
    fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o700))?;
    let link_dir = tmp1.path().join("components");
    symlink(&real_dir, &link_dir)?;
    let mut hub1 = MicrokernelHub::open(HubConfig::in_dir(tmp1.path()))?;
    let mut cli = make_session("cli", PeerRole::Client, None, 8001, 1, 1, true);
    let err1 = hub1
        .dispatch_request(&mut cli, "service.component.rescan", Map::new())
        .err()
        .ok_or("expected symlink dir refusal")?;
    assert_eq!(err1.error_code(), ErrorCode::Unauthorized);

    // 2. World-writable manifest (0o666) refused.
    let tmp2 = TempDir::new()?;
    let comp2 = tmp2.path().join("components");
    fs::create_dir_all(&comp2)?;
    fs::set_permissions(&comp2, fs::Permissions::from_mode(0o700))?;
    let bad_perm = comp2.join("bad.json");
    fs::write(&bad_perm, r#"{"service_id":"bad"}"#)?;
    fs::set_permissions(&bad_perm, fs::Permissions::from_mode(0o666))?;
    let mut hub2 = MicrokernelHub::open(HubConfig::in_dir(tmp2.path()))?;
    let err2 = hub2
        .dispatch_request(&mut cli, "service.component.rescan", Map::new())
        .err()
        .ok_or("expected 0o666 refusal")?;
    assert_eq!(err2.error_code(), ErrorCode::Unauthorized);

    // 3. `..` traversal in `executable_rel` refused.
    let tmp3 = TempDir::new()?;
    let comp3 = tmp3.path().join("components");
    fs::create_dir_all(&comp3)?;
    fs::set_permissions(&comp3, fs::Permissions::from_mode(0o700))?;
    let trav = comp3.join("trav.json");
    fs::write(
        &trav,
        r#"{"service_id":"trav","executable_rel":"../escape"}"#,
    )?;
    fs::set_permissions(&trav, fs::Permissions::from_mode(0o600))?;
    let mut hub3 = MicrokernelHub::open(HubConfig::in_dir(tmp3.path()))?;
    let err3 = hub3
        .dispatch_request(&mut cli, "service.component.rescan", Map::new())
        .err()
        .ok_or("expected traversal refusal")?;
    assert_eq!(err3.error_code(), ErrorCode::InvalidParams);

    // 4. Oversized (> 64 KiB) manifest refused.
    let tmp4 = TempDir::new()?;
    let comp4 = tmp4.path().join("components");
    fs::create_dir_all(&comp4)?;
    fs::set_permissions(&comp4, fs::Permissions::from_mode(0o700))?;
    let big = comp4.join("big.json");
    fs::write(&big, "x".repeat(70_000))?;
    fs::set_permissions(&big, fs::Permissions::from_mode(0o600))?;
    let mut hub4 = MicrokernelHub::open(HubConfig::in_dir(tmp4.path()))?;
    let err4 = hub4
        .dispatch_request(&mut cli, "service.component.rescan", Map::new())
        .err()
        .ok_or("expected oversize refusal")?;
    assert_eq!(err4.error_code(), ErrorCode::InvalidParams);

    Ok(())
}

#[test]
fn owner_pid_pidversion_prevents_pid_reuse_aliasing() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let clock = Arc::new(ManualClock::new(50_000));
    let mut hub = MicrokernelHub::open_with_clock(HubConfig::in_dir(tmp.path()), clock)?;

    let mut orig = make_session("orig", PeerRole::Product, Some("hw"), 4242, 1, 1, true);
    let mut reused = make_session("reused", PeerRole::Product, Some("hw"), 4242, 2, 2, true);

    hub.dispatch_request(
        &mut orig,
        "service.register",
        to_map(serde_json::to_value(sample_register_params("hw", 4242))?)?,
    )?;
    hub.dispatch_request(
        &mut orig,
        "state.publish",
        to_map(json!({
            "service_id": "hw",
            "key": "oled",
            "payload": { "owner": "v1" }
        }))?,
    )?;
    hub.dispatch_request(
        &mut orig,
        "state.lease",
        to_map(json!({
            "namespace": "hw",
            "key": "surface",
            "tier": 2,
            "ttl_ms": 10_000
        }))?,
    )?;

    // Process reusing PID 4242 with pidversion=2 CANNOT register duplicate live, overwrite state,
    // release original lease, or spoof health ack!
    let dup_reg = hub
        .dispatch_request(
            &mut reused,
            "service.register",
            to_map(serde_json::to_value(sample_register_params("hw", 4242))?)?,
        )
        .err()
        .ok_or("expected Conflict for duplicate live register")?;
    assert_eq!(dup_reg.error_code(), ErrorCode::Conflict);

    let spoof_pub = hub
        .dispatch_request(
            &mut reused,
            "state.publish",
            to_map(json!({
                "service_id": "hw",
                "key": "oled",
                "payload": { "owner": "hijacked" }
            }))?,
        )
        .err()
        .ok_or("expected Forbidden on pidversion mismatch")?;
    assert_eq!(spoof_pub.error_code(), ErrorCode::Forbidden);

    let spoof_rel = hub
        .dispatch_request(
            &mut reused,
            "state.release",
            to_map(json!({ "namespace": "hw", "key": "surface" }))?,
        )
        .err()
        .ok_or("expected Forbidden on lease release pidversion mismatch")?;
    assert_eq!(spoof_rel.error_code(), ErrorCode::Forbidden);

    let spoof_health = hub
        .registry_mut()
        .ack_health_probe("hw", reused.owner, ServiceHealthStatus::Healthy, None, 50_100)
        .err()
        .ok_or("expected Forbidden on health report pidversion mismatch")?;
    assert_eq!(spoof_health.error_code(), ErrorCode::Forbidden);

    // Cleanup of (4242, 1) releases original state & lease; late duplicate cleanup leaves (4242, 2) intact.
    let report = hub.cleanup_owner(orig.owner);
    assert_eq!(report.evicted_services.len(), 1);
    assert_eq!(report.removed_state_deltas.len(), 1);
    assert_eq!(report.released_leases, 1);

    hub.dispatch_request(
        &mut reused,
        "state.publish",
        to_map(json!({
            "service_id": "hw",
            "key": "oled",
            "payload": { "owner": "v2" }
        }))?,
    )?;
    hub.dispatch_request(
        &mut reused,
        "state.lease",
        to_map(json!({
            "namespace": "hw",
            "key": "surface",
            "tier": 2,
            "ttl_ms": 10_000
        }))?,
    )?;

    let late = hub.cleanup_owner(orig.owner);
    assert!(late.removed_state_deltas.is_empty());
    assert_eq!(late.released_leases, 0);
    assert!(
        hub.state_table()
            .active_lease("hw", "surface", 50_200)
            .is_some_and(|l| l.owner == reused.owner)
    );

    Ok(())
}

#[test]
fn clock_uptime_raw_ttl_expiry_for_state_and_leases() -> Result<(), Box<dyn std::error::Error>> {
    // Sanity-check real macOS `CLOCK_UPTIME_RAW` monotonicity via `UptimeClock`.
    let real_clock = UptimeClock::new();
    let real_t0 = real_clock.now_ms();
    assert!(real_t0 > 0);
    assert!(real_clock.now_ms() >= real_t0);

    let tmp = TempDir::new()?;
    let clock = Arc::new(ManualClock::new(100_000));
    let mut hub = MicrokernelHub::open_with_clock(
        HubConfig::in_dir(tmp.path()),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;

    let mut prod = make_session("speak", PeerRole::Product, Some("speak"), 5001, 1, 1, true);
    let mut ui = make_session("ui", PeerRole::Client, None, 5002, 1, 2, true);
    hub.dispatch_request(
        &mut ui,
        "state.watch",
        to_map(json!({ "service_id": "speak" }))?,
    )?;

    // Tier 3 overlay lease enforces `<= 60_000ms` cap (`CHARTER.md` §6).
    let overlay_cap_err = hub
        .dispatch_request(
            &mut prod,
            "state.lease",
            to_map(json!({
                "namespace": "speak",
                "key": "oled",
                "tier": 3,
                "ttl_ms": 60_001
            }))?,
        )
        .err()
        .ok_or("expected InvalidParams on Tier 3 TTL > 60s")?;
    assert_eq!(overlay_cap_err.error_code(), ErrorCode::InvalidParams);

    hub.dispatch_request(
        &mut prod,
        "state.publish",
        to_map(json!({
            "service_id": "speak",
            "key": "overlay",
            "summary_state": "working",
            "payload": { "listening": true },
            "ttl_ms": 500
        }))?,
    )?;
    hub.dispatch_request(
        &mut prod,
        "state.lease",
        to_map(json!({
            "namespace": "speak",
            "key": "oled",
            "tier": 3,
            "ttl_ms": 500
        }))?,
    )?;
    let _ = hub.drain_state_watcher(ui.subscriber_id);

    // At +499ms: still live; renew lease for another 500ms.
    clock.advance(499);
    let live_state = hub.dispatch_request(
        &mut ui,
        "state.get",
        to_map(json!({ "service_id": "speak", "key": "overlay" }))?,
    )?;
    assert_eq!(
        live_state
            .get("entries")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    hub.dispatch_request(
        &mut prod,
        "state.lease",
        to_map(json!({
            "namespace": "speak",
            "key": "oled",
            "tier": 3,
            "ttl_ms": 500
        }))?,
    )?;

    // At +500ms: state entry expires, renewed lease stays alive.
    clock.advance(1);
    let report1 = hub.run_maintenance(Duration::ZERO)?;
    assert_eq!(report1.removed_state_deltas.len(), 1);
    assert!(report1.removed_state_deltas[0].removed);
    assert_eq!(report1.released_leases, 0);
    let deltas = hub.drain_state_watcher(ui.subscriber_id);
    assert!(matches!(&deltas[0], StateDelivery::Delta(d) if d.removed && d.key == "overlay"));

    // Advance past renewed lease TTL -> lease expires cleanly.
    clock.advance(500);
    let report2 = hub.run_maintenance(Duration::ZERO)?;
    assert_eq!(report2.released_leases, 1);
    assert!(
        hub.state_table()
            .active_lease("speak", "oled", clock.now_ms())
            .is_none()
    );

    Ok(())
}

#[test]
fn boot_reconcile_window_and_two_second_hung_daemon_eviction()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let clock = Arc::new(ManualClock::new(10_000));
    let mut hub = MicrokernelHub::open_with_clock(
        HubConfig::in_dir(tmp.path()),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;

    let mut wedged = make_session("wedged", PeerRole::Product, Some("wedged"), 6001, 1, 1, true);
    let mut cli = make_session("cli", PeerRole::Client, None, 6002, 1, 2, true);

    // Inside 1.5s boot-reconcile window (`t = 10_500ms`).
    clock.advance(500);
    assert!(hub.is_in_boot_reconcile());
    let health_boot = hub.health_snapshot()?;
    assert!(health_boot.boot_reconciling);
    assert_eq!(health_boot.boot_reconcile_remaining_ms, 1_000);

    // Calling a cold service during boot-reconcile returns retryable `boot_reconciling`.
    let cold_req = serde_json::to_vec(&json!({
        "type": "req",
        "id": 1,
        "method": "service.call",
        "params": { "service_id": "cold-svc", "action": "ping", "arguments": {} }
    }))?;
    let cold_err = hub
        .prepare_zero_parse_service_call(&cli, &cold_req, 2, MAX_FRAME_BYTES)
        .err()
        .ok_or("expected Unavailable during boot-reconcile")?;
    let err_obj = cold_err.to_error_object();
    assert_eq!(err_obj.code, ErrorCode::Unavailable);
    assert!(err_obj.retryable);
    assert_eq!(
        err_obj
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str),
        Some("boot_reconciling")
    );

    // Register `wedged`, publish state, acquire lease.
    hub.dispatch_request(
        &mut wedged,
        "service.register",
        to_map(serde_json::to_value(sample_register_params("wedged", 6001))?)?,
    )?;
    hub.dispatch_request(
        &mut wedged,
        "state.publish",
        to_map(json!({
            "service_id": "wedged",
            "key": "heartbeat",
            "payload": { "alive": true }
        }))?,
    )?;
    hub.dispatch_request(
        &mut wedged,
        "state.lease",
        to_map(json!({
            "namespace": "wedged",
            "key": "lock",
            "tier": 1,
            "ttl_ms": 60_000
        }))?,
    )?;

    // Hung eviction is suppressed while inside the 1.5s boot-reconcile window.
    hub.registry_mut()
        .begin_health_probe("wedged", clock.now_ms())?;
    let boot_maint = hub.run_maintenance(Duration::ZERO)?;
    assert!(boot_maint.evicted_services.is_empty());

    // Advance past the 1.5s boot-reconcile window (`t = 11_500ms`), reset probe timer at `11_500ms`.
    clock.advance(1_000);
    assert!(!hub.is_in_boot_reconcile());
    assert!(!hub.health_snapshot()?.boot_reconciling);
    hub.registry_mut().ack_health_probe(
        "wedged",
        wedged.owner,
        ServiceHealthStatus::Healthy,
        None,
        clock.now_ms(),
    )?;
    hub.registry_mut()
        .begin_health_probe("wedged", clock.now_ms())?;

    // At +1,999ms: still within 2s eviction budget -> NOT evicted yet.
    clock.advance(1_999);
    let before = hub.run_maintenance(Duration::ZERO)?;
    assert!(before.evicted_services.is_empty());
    assert!(hub.registry().get("wedged").is_some_and(|s| s.online));

    // At +2,000ms: hung daemon evicted immediately, state & lease cleaned up!
    clock.advance(1);
    let after = hub.run_maintenance(Duration::ZERO)?;
    assert_eq!(after.evicted_services.len(), 1);
    assert_eq!(after.evicted_services[0].service_id, "wedged");
    assert_eq!(after.evicted_services[0].reason, EvictionReason::HungTimeout);
    assert_eq!(after.removed_state_deltas.len(), 1);
    assert!(after.removed_state_deltas[0].removed);
    assert_eq!(after.released_leases, 1);
    assert!(hub.registry().get("wedged").is_some_and(|s| !s.online));

    let empty_state = hub.dispatch_request(
        &mut cli,
        "state.get",
        to_map(json!({ "service_id": "wedged" }))?,
    )?;
    assert_eq!(
        empty_state
            .get("entries")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );

    Ok(())
}

#[test]
fn evfilt_proc_kqueue_cleans_up_exited_child_process() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;

    // Spawn a deterministic real child process (`/bin/cat`) that exits as soon as stdin closes.
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let child_pid = i32::try_from(child.id())?;
    let mut svc_ctx = make_session(
        "ephemeral",
        PeerRole::Product,
        Some("ephemeral"),
        child_pid,
        7,
        1,
        true,
    );
    let mut watcher = make_session("watcher", PeerRole::Client, None, 9001, 1, 2, true);
    hub.dispatch_request(
        &mut watcher,
        "state.watch",
        to_map(json!({ "service_id": "ephemeral" }))?,
    )?;

    hub.dispatch_request(
        &mut svc_ctx,
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "ephemeral",
            child.id(),
        ))?)?,
    )?;
    hub.dispatch_request(
        &mut svc_ctx,
        "state.publish",
        to_map(json!({
            "service_id": "ephemeral",
            "key": "live",
            "payload": { "running": true }
        }))?,
    )?;
    hub.dispatch_request(
        &mut svc_ctx,
        "state.lease",
        to_map(json!({
            "namespace": "ephemeral",
            "key": "display",
            "tier": 1,
            "ttl_ms": 60_000
        }))?,
    )?;
    let _ = hub.drain_state_watcher(watcher.subscriber_id);

    // Close stdin so `/bin/cat` exits cleanly, triggering kernel `EVFILT_PROC NOTE_EXIT`.
    drop(child.stdin.take());
    let _status = child.wait()?;

    let report = hub.run_maintenance(Duration::from_millis(500))?;
    assert_eq!(report.exited_owners, vec![svc_ctx.owner]);
    assert_eq!(report.evicted_services.len(), 1);
    assert_eq!(
        report.evicted_services[0].reason,
        EvictionReason::ProcessExited
    );
    assert_eq!(report.removed_state_deltas.len(), 1);
    assert!(report.removed_state_deltas[0].removed);
    assert_eq!(report.released_leases, 1);

    let deltas = hub.drain_state_watcher(watcher.subscriber_id);
    assert!(
        matches!(&deltas[0], StateDelivery::Delta(d) if d.removed && d.service_id == "ephemeral")
    );
    assert!(hub.registry().get("ephemeral").is_some_and(|s| !s.online));

    Ok(())
}

#[test]
fn hub_draining_graceful_launchd_handoff_preserves_socket()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");

    // Simulate `launchd` pre-binding a `0600` `AF_UNIX` listening socket and handing off its FD.
    let raw_listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    // SAFETY: `raw_listener` is a live socket FD; `dup` returns a new independent descriptor.
    let dup_fd = unsafe { libc::dup(raw_listener.as_raw_fd()) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: `dup_fd` is a valid freshly duplicated listening socket descriptor.
    let launchd_owned = unsafe { OwnedFd::from_raw_fd(dup_fd) };
    drop(raw_listener);

    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let expected_epoch = hub.hub_epoch();
    let mut server = HubServer::from_launchd_fd(launchd_owned, &sock_path, hub)?;
    assert!(server.is_launchd_managed());

    // Connect a client over the `launchd`-managed socket and verify RPCs work before drain.
    let mut client = connect_client(&sock_path, PeerRole::Client, "owo-mux-drain", None, true)?;
    let health = client.call("service.health", Map::new())?;
    assert_eq!(health.get("draining"), Some(&Value::Bool(false)));
    assert_eq!(health.get("hub_epoch"), Some(&Value::from(expected_epoch)));

    // Trigger `hub.draining` graceful `launchd` handoff.
    let drain_params = server.drain_and_stop(
        "2.0.1".into(),
        HubDrainingReason::SelfUpdate,
        5_000,
        250,
    )?;
    assert_eq!(drain_params.handoff_mode, HubHandoffMode::LaunchdFd);
    assert_eq!(drain_params.hub_epoch, Some(expected_epoch));

    // Connected client receives the `hub.draining` notification with `launchd_fd` handoff mode.
    let mut client_stream = client.into_inner();
    let frame = read_frame(&mut client_stream, MAX_FRAME_BYTES)?;
    let Envelope::Notify { method, params, .. } = frame else {
        return Err(format!("expected hub.draining Notify, got {frame:?}").into());
    };
    assert_eq!(method, "hub.draining");
    let received: HubDrainingParams = serde_json::from_value(Value::Object(params))?;
    assert_eq!(received.handoff_mode, HubHandoffMode::LaunchdFd);
    assert_eq!(received.reason, HubDrainingReason::SelfUpdate);
    assert_eq!(received.reconnect_after_ms, 250);
    assert_eq!(received.hub_epoch, Some(expected_epoch));

    // Critical invariant: `launchd`-managed `owod.sock` MUST remain on disk after drain/drop!
    assert!(
        sock_path.exists(),
        "launchd-managed owod.sock must NOT be unlinked on graceful drain"
    );

    Ok(())
}
