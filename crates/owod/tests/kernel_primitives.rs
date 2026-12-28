//! End-to-end Tier 1/2 verification suite for the `owod` 5-primitive microkernel,
//! Functional State Ownership, `&RawValue` zero-parse forwarding latency budget,
//! `stream.open` 1-FD `SCM_RIGHTS` + `MSG_CTRUNC`, `call_stack` cycle protection,
//! `(owner_pid, pidversion)` PID-reuse immunity, `CLOCK_UPTIME_RAW` TTLs,
//! `1.5s` boot-reconcile window, macOS `EVFILT_PROC` exit cleanup, `2s` hung-daemon eviction,
//! and `hub.draining` graceful `launchd` handoff.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use owo_ctl::{
    connect_verified, decode_borrowed_raw_payload, read_frame, read_wire_frame, recv_stream_fd,
    send_stream_fd, write_frame, write_inband_frame, AbilityManifest, ClientIdentity, Clock,
    CtlClient, Envelope, ErrorCode, HelloParams, HubDrainingParams, HubDrainingReason,
    HubHandoffMode, PeerCodeSigningIdentity, PeerRole, RegisterParams, RpcCancelResult,
    ServiceHealthStatus, ShmRegion, StreamCloseParams, StreamCreditParams, StreamFdKind,
    StreamOpenNotify, StreamOpenParams, StreamOpenResult, StreamTransport, UptimeClock, WireFrame,
    CBOR_RESERVED_BIT, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS,
    FEATURE_STREAM_CREDIT, MAX_CREDIT_WINDOW_BYTES, MAX_FRAME_BYTES, MAX_INFLIGHT_REQUESTS,
    MAX_OPEN_STREAMS_PER_PEER, METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT, PROTOCOL_NAME,
    PROTOCOL_VERSION,
};
use owod::config_store::parse_workspace_uri;
use owod::hub::{HubConfig, HubServer, MicrokernelHub, SessionContext};
use owod::log_store::LogSubscriptionItem;
use owod::registry::{EvictionReason, OwnerIdentity, CIRCUIT_BREAKER_COOLDOWN_MS};
use owod::state_bus::{EventBus, EventDelivery, StateDelivery, StateTable};
use owod::stream_broker::{create_socketpair, relay_one_fd};
use serde_json::{json, Map, Value};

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
    assert!(schema
        .get("fields")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty()));

    // Product daemons MUST NOT overwrite protected `display.*` or global undo/rollback.
    let prod_cfg_err = hub
        .dispatch_request(
            &mut svc_ctx,
            "config.set",
            to_map(json!({
                "entries": [{ "key": "display.biome", "value": "ancient-temple" }]
            }))?,
        )
        .err()
        .ok_or("expected product write-scope denial on display.biome")?;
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
            "entries": [{ "key": "display.biome", "value": "slate-dark" }]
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
                "entries": [{ "key": "display.biome", "value": "ancient-temple" }],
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
            "entries": [{ "key": "display.biome", "value": "ancient-temple" }]
        }))?,
    )?;
    let history = hub.dispatch_request(&mut cli_ctx, "config.history", Map::new())?;
    assert!(history
        .get("rows")
        .and_then(Value::as_array)
        .is_some_and(|r| r.len() >= 2));

    let _rb = hub.dispatch_request(
        &mut cli_ctx,
        "config.rollback",
        to_map(json!({ "tag": "baseline" }))?,
    )?;
    let get_res = hub.dispatch_request(
        &mut cli_ctx,
        "config.get",
        to_map(json!({ "key": "display.biome" }))?,
    )?;
    assert_eq!(
        get_res.get("value"),
        Some(&Value::String("slate-dark".into()))
    );

    let export_res = hub.dispatch_request(&mut cli_ctx, "config.export", Map::new())?;
    assert_eq!(
        export_res.get("config").and_then(|c| c.get("display.biome")),
        Some(&Value::String("slate-dark".into()))
    );

    let reload_res = hub.dispatch_request(&mut cli_ctx, "config.reload", Map::new())?;
    assert!(reload_res
        .get("config_rev")
        .and_then(Value::as_u64)
        .is_some());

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
    assert_eq!(
        stream_fd.get("transport"),
        Some(&Value::String("fd".into()))
    );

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
fn stream_open_one_fd_scm_rights_msg_ctrunc_quota_and_team_id_shm(
) -> Result<(), Box<dyn std::error::Error>> {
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
    let relayed = relay_one_fd(
        b.as_raw_fd(),
        c.as_raw_fd(),
        StreamFdKind::Shm,
        &mut relay_buf,
    )?;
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
    assert_eq!(shm_via_fd_err.error_code(), ErrorCode::UnsupportedTransport);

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
        .ok_or("expected ResourceExhausted on 33rd stream")?;
    assert_eq!(quota_err.error_code(), ErrorCode::ResourceExhausted);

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
fn zero_parse_raw_value_forwarding_meets_latency_budget_and_nonblocking_mutual_calls(
) -> Result<(), Box<dyn std::error::Error>> {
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
        let fwd =
            hub.prepare_zero_parse_service_call(&caller_ctx, &raw_req_json, 42, MAX_FRAME_BYTES)?;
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
fn functional_state_ownership_forbids_cross_owner_and_non_product_writes(
) -> Result<(), Box<dyn std::error::Error>> {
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
fn call_stack_cycle_detection_and_circuit_breaker_half_open_recovery(
) -> Result<(), Box<dyn std::error::Error>> {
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
fn component_rescan_fails_closed_on_symlinks_permissions_traversal_and_oversize(
) -> Result<(), Box<dyn std::error::Error>> {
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
        .ack_health_probe(
            "hw",
            reused.owner,
            ServiceHealthStatus::Healthy,
            None,
            50_100,
        )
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
    assert!(hub
        .state_table()
        .active_lease("hw", "surface", 50_200)
        .is_some_and(|l| l.owner == reused.owner));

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
    assert!(hub
        .state_table()
        .active_lease("speak", "oled", clock.now_ms())
        .is_none());

    Ok(())
}

#[test]
fn boot_reconcile_window_and_two_second_hung_daemon_eviction(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let clock = Arc::new(ManualClock::new(10_000));
    let mut hub = MicrokernelHub::open_with_clock(
        HubConfig::in_dir(tmp.path()),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;

    let mut wedged = make_session(
        "wedged",
        PeerRole::Product,
        Some("wedged"),
        6001,
        1,
        1,
        true,
    );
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
        to_map(serde_json::to_value(sample_register_params(
            "wedged", 6001,
        ))?)?,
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
    assert_eq!(
        after.evicted_services[0].reason,
        EvictionReason::HungTimeout
    );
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
fn hub_draining_graceful_launchd_handoff_preserves_socket() -> Result<(), Box<dyn std::error::Error>>
{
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
    let drain_params =
        server.drain_and_stop("2.0.1".into(), HubDrainingReason::SelfUpdate, 5_000, 250)?;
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

#[test]
fn live_inband_round_trip_and_bit30_unknown_stream_fail_closed(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Register target service.
    let mut svc = connect_client(
        &sock_path,
        PeerRole::Product,
        "inband-svc",
        Some("inband-svc"),
        true,
    )?;
    let _ = svc.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "inband-svc",
            std::process::id(),
        ))?)?,
    )?;

    // Connect caller and unauthorized third-party peer.
    let caller = connect_client(&sock_path, PeerRole::Client, "inband-caller", None, false)?;
    let intruder = connect_client(&sock_path, PeerRole::Client, "inband-intruder", None, false)?;

    let mut caller_io = caller.into_inner();
    let mut svc_io = svc.into_inner();
    let mut intruder_io = intruder.into_inner();

    // Open an `inband` stream over live HubServer.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 3,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "inband-svc",
                "purpose": "pty.inband",
                "transports": ["inband"]
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;

    let res = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
    let Envelope::ResOk { id: 3, result } = res else {
        return Err(format!("expected ResOk for inband stream.open, got {res:?}").into());
    };
    let opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(opened.transport, StreamTransport::Inband);
    assert_eq!(opened.fd_kind, None);
    let sid = opened.stream_id;

    // Target MUST receive `stream.open` notification (no FD).
    let target_notify = read_frame(&mut svc_io, MAX_FRAME_BYTES)?;
    match target_notify {
        Envelope::Notify { method, params, .. } if method == "stream.open" => {
            assert_eq!(params.get("stream_id"), Some(&json!(sid)));
            assert_eq!(params.get("purpose"), Some(&json!("pty.inband")));
            assert_eq!(params.get("transport"), Some(&json!("inband")));
        }
        other => {
            return Err(format!("expected stream.open Notify at target, got {other:?}").into());
        }
    }

    // Send `bit 31` InbandFrame payloads in BOTH directions without disconnect.
    write_inband_frame(
        &mut caller_io,
        sid,
        b"caller-to-svc-bin\x00\xff",
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut svc_io, MAX_FRAME_BYTES)? {
        WireFrame::Inband(frame) => {
            assert_eq!(frame.stream_id, sid);
            assert_eq!(frame.payload, b"caller-to-svc-bin\x00\xff");
        }
        other => return Err(format!("expected Inband frame at target, got {other:?}").into()),
    }

    write_inband_frame(&mut svc_io, sid, b"svc-to-caller-reply", MAX_FRAME_BYTES)?;
    match read_wire_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        WireFrame::Inband(frame) => {
            assert_eq!(frame.stream_id, sid);
            assert_eq!(frame.payload, b"svc-to-caller-reply");
        }
        other => return Err(format!("expected Inband frame at caller, got {other:?}").into()),
    }

    // Unknown stream_id (9999), stream_id=0, and unauthorized intruder frame targeting `sid`
    // MUST fail closed (never forwarded to target).
    write_inband_frame(
        &mut intruder_io,
        sid,
        b"spoofed-by-intruder",
        MAX_FRAME_BYTES,
    )?;
    write_inband_frame(&mut caller_io, 9999, b"unknown-stream-id", MAX_FRAME_BYTES)?;
    write_inband_frame(&mut caller_io, 0, b"zero-stream-id", MAX_FRAME_BYTES)?;
    // Send a legitimate sentinel frame afterward; target MUST receive ONLY the sentinel.
    write_inband_frame(
        &mut caller_io,
        sid,
        b"sentinel-after-invalid",
        MAX_FRAME_BYTES,
    )?;
    match read_wire_frame(&mut svc_io, MAX_FRAME_BYTES)? {
        WireFrame::Inband(frame) => {
            assert_eq!(frame.stream_id, sid);
            assert_eq!(frame.payload, b"sentinel-after-invalid");
        }
        other => return Err(format!("expected sentinel Inband frame, got {other:?}").into()),
    }

    // Reserved `bit 30` CBOR header MUST fail closed and disconnect the peer.
    let bad_client = connect_client(&sock_path, PeerRole::Client, "bit30-peer", None, false)?;
    let mut bad_io = bad_client.into_inner();
    let cbor_word = CBOR_RESERVED_BIT | 8u32;
    let mut raw_bad = Vec::with_capacity(12);
    raw_bad.extend_from_slice(&cbor_word.to_be_bytes());
    raw_bad.extend_from_slice(b"12345678");
    bad_io.write_all(&raw_bad)?;
    bad_io.flush()?;
    bad_io.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut eof_probe = [0u8; 1];
    let n = bad_io.read(&mut eof_probe)?;
    assert_eq!(
        n, 0,
        "bit 30 reserved frame must disconnect peer fail-closed"
    );

    // Existing healthy caller connection remains fully alive after inband traffic.
    write_frame(
        &mut caller_io,
        &Envelope::Ping { ts_ms: 42 },
        MAX_FRAME_BYTES,
    )?;
    assert_eq!(
        read_frame(&mut caller_io, MAX_FRAME_BYTES)?,
        Envelope::Pong { ts_ms: 42 }
    );

    server.stop();
    Ok(())
}

#[test]
fn live_stream_credit_and_stream_close_routing_and_quota_release(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");

    // Headless validation check on MicrokernelHub::dispatch_notify for invalid stream.credit.
    {
        let mut unit_hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("unit")))?;
        let mut ctx = make_session("credit-cli", PeerRole::Client, None, 8101, 1, 1, false);
        let opened = unit_hub.dispatch_request(
            &mut ctx,
            "stream.open",
            to_map(json!({
                "service_id": "alpha",
                "purpose": "pty.u",
                "transports": ["inband"]
            }))?,
        )?;
        let sid = opened
            .get("stream_id")
            .and_then(Value::as_u64)
            .ok_or("missing stream_id")? as u32;
        for bad_params in [
            json!({ "stream_id": 0, "grant_bytes": 1024 }),
            json!({ "stream_id": sid, "grant_bytes": 0 }),
            json!({ "stream_id": sid, "grant_bytes": MAX_CREDIT_WINDOW_BYTES + 1 }),
        ] {
            let err = unit_hub
                .dispatch_notify(&mut ctx, METHOD_STREAM_CREDIT, to_map(bad_params)?)
                .err()
                .ok_or("expected InvalidParams for bad stream.credit")?;
            assert_eq!(err.error_code(), ErrorCode::InvalidParams);
        }
    }

    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Verify `hello` negotiates `stream_credit` feature.
    let mut svc_hello = make_hello(PeerRole::Product, "credit-svc", Some("credit-svc"), false);
    svc_hello.features.push(FEATURE_STREAM_CREDIT.to_owned());
    svc_hello
        .required_features
        .push(FEATURE_STREAM_CREDIT.to_owned());
    let (svc_stream, svc_peer) = connect_verified(&sock_path, Duration::from_secs(2))?;
    let mut svc = CtlClient::from_stream(svc_stream, svc_peer);
    let svc_hello_res = svc.handshake(&svc_hello)?;
    assert!(
        svc_hello_res
            .features
            .iter()
            .any(|f| f == FEATURE_STREAM_CREDIT),
        "hello must negotiate stream_credit"
    );
    let _ = svc.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "credit-svc",
            std::process::id(),
        ))?)?,
    )?;

    let mut cli_hello = make_hello(PeerRole::Client, "credit-cli", None, false);
    cli_hello.features.push(FEATURE_STREAM_CREDIT.to_owned());
    cli_hello
        .required_features
        .push(FEATURE_STREAM_CREDIT.to_owned());
    let (cli_stream, cli_peer) = connect_verified(&sock_path, Duration::from_secs(2))?;
    let mut cli = CtlClient::from_stream(cli_stream, cli_peer);
    let cli_hello_res = cli.handshake(&cli_hello)?;
    assert!(cli_hello_res
        .features
        .iter()
        .any(|f| f == FEATURE_STREAM_CREDIT));

    let mut caller_io = cli.into_inner();
    let mut svc_io = svc.into_inner();

    // Open MAX_OPEN_STREAMS_PER_PEER (32) inband streams so quota is full.
    let mut stream_ids = Vec::with_capacity(MAX_OPEN_STREAMS_PER_PEER);
    let mut next_id = 3u64;
    for i in 0..MAX_OPEN_STREAMS_PER_PEER {
        write_frame(
            &mut caller_io,
            &Envelope::Req {
                id: next_id,
                method: "stream.open".into(),
                params: to_map(json!({
                    "service_id": "credit-svc",
                    "purpose": format!("pty.s{i}"),
                    "transports": ["inband"]
                }))?,
            },
            MAX_FRAME_BYTES,
        )?;
        next_id += 2;
        let Envelope::ResOk { result, .. } = read_frame(&mut caller_io, MAX_FRAME_BYTES)? else {
            return Err(format!("expected ResOk for stream #{i}").into());
        };
        let opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
        stream_ids.push(opened.stream_id);
        let notify = read_frame(&mut svc_io, MAX_FRAME_BYTES)?;
        assert!(matches!(notify, Envelope::Notify { ref method, .. } if method == "stream.open"));
    }

    // 33rd stream fails with ResourceExhausted.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: next_id,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "credit-svc",
                "purpose": "pty.overflow",
                "transports": ["inband"]
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    next_id += 2;
    let overflow_res = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
    assert!(matches!(
        overflow_res,
        Envelope::ResErr { ref error, .. } if error.code == ErrorCode::ResourceExhausted
    ));

    let sid = stream_ids[0];

    // Unauthorized third-party peer MUST NOT be able to inject stream.credit or close `sid`.
    let intruder = connect_client(&sock_path, PeerRole::Client, "credit-intruder", None, false)?;
    let mut intruder_io = intruder.into_inner();
    write_frame(
        &mut intruder_io,
        &Envelope::Notify {
            method: METHOD_STREAM_CREDIT.to_owned(),
            seq: None,
            ts_ms: None,
            params: StreamCreditParams {
                stream_id: sid,
                grant_bytes: 1_024,
                origin_host: None,
                hop_count: None,
            }
            .to_json_map()?,
        },
        MAX_FRAME_BYTES,
    )?;
    write_frame(
        &mut intruder_io,
        &Envelope::Notify {
            method: METHOD_STREAM_CLOSE.to_owned(),
            seq: None,
            ts_ms: None,
            params: StreamCloseParams {
                stream_id: sid,
                reason: Some("spoof".into()),
                origin_host: None,
                hop_count: None,
            }
            .to_json_map()?,
        },
        MAX_FRAME_BYTES,
    )?;

    // Send invalid stream.credit notifies first (stream_id=0, grant_bytes=0, > 4 MiB) — MUST fail closed.
    for bad in [
        json!({ "stream_id": 0, "grant_bytes": 1024 }),
        json!({ "stream_id": sid, "grant_bytes": 0 }),
        json!({ "stream_id": sid, "grant_bytes": MAX_CREDIT_WINDOW_BYTES + 1 }),
    ] {
        write_frame(
            &mut caller_io,
            &Envelope::Notify {
                method: METHOD_STREAM_CREDIT.to_owned(),
                seq: None,
                ts_ms: None,
                params: to_map(bad)?,
            },
            MAX_FRAME_BYTES,
        )?;
    }

    // Valid stream.credit (caller -> target) arrives cleanly without any of the invalid ones.
    let grant_c2s = StreamCreditParams {
        stream_id: sid,
        grant_bytes: 65_536,
        origin_host: None,
        hop_count: None,
    };
    write_frame(
        &mut caller_io,
        &Envelope::Notify {
            method: METHOD_STREAM_CREDIT.to_owned(),
            seq: None,
            ts_ms: None,
            params: grant_c2s.to_json_map()?,
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut svc_io, MAX_FRAME_BYTES)? {
        Envelope::Notify { method, params, .. } if method == METHOD_STREAM_CREDIT => {
            let parsed: StreamCreditParams = serde_json::from_value(Value::Object(params))?;
            assert_eq!(parsed, grant_c2s);
        }
        other => return Err(format!("expected stream.credit at target, got {other:?}").into()),
    }

    // Valid stream.credit at 4 MiB max boundary (target -> caller).
    let grant_s2c = StreamCreditParams {
        stream_id: sid,
        grant_bytes: MAX_CREDIT_WINDOW_BYTES,
        origin_host: None,
        hop_count: None,
    };
    write_frame(
        &mut svc_io,
        &Envelope::Notify {
            method: METHOD_STREAM_CREDIT.to_owned(),
            seq: None,
            ts_ms: None,
            params: grant_s2c.to_json_map()?,
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::Notify { method, params, .. } if method == METHOD_STREAM_CREDIT => {
            let parsed: StreamCreditParams = serde_json::from_value(Value::Object(params))?;
            assert_eq!(parsed, grant_s2c);
        }
        other => return Err(format!("expected stream.credit at caller, got {other:?}").into()),
    }

    // stream.close forwards to target AND frees the StreamBroker quota slot!
    let close_msg = StreamCloseParams {
        stream_id: sid,
        reason: Some("eof".into()),
        origin_host: None,
        hop_count: None,
    };
    write_frame(
        &mut caller_io,
        &Envelope::Notify {
            method: METHOD_STREAM_CLOSE.to_owned(),
            seq: None,
            ts_ms: None,
            params: close_msg.to_json_map()?,
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut svc_io, MAX_FRAME_BYTES)? {
        Envelope::Notify { method, params, .. } if method == METHOD_STREAM_CLOSE => {
            let parsed: StreamCloseParams = serde_json::from_value(Value::Object(params))?;
            assert_eq!(parsed, close_msg);
        }
        other => return Err(format!("expected stream.close at target, got {other:?}").into()),
    }

    // Opening a new stream now succeeds because the quota slot was released!
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: next_id,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "credit-svc",
                "purpose": "pty.reopened",
                "transports": ["inband"]
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let reopened = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
    assert!(
        matches!(reopened, Envelope::ResOk { .. }),
        "stream.close must free StreamBroker quota slot, got {reopened:?}"
    );

    server.stop();
    Ok(())
}

#[test]
fn live_inflight_tracker_limits_and_rpc_cancel_req_and_notify(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // Register a slow target service that holds forwarded calls until we inspect/reply.
    let mut svc = connect_client(
        &sock_path,
        PeerRole::Product,
        "slow-svc",
        Some("slow-svc"),
        false,
    )?;
    let _ = svc.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "slow-svc",
            std::process::id(),
        ))?)?,
    )?;
    let mut svc_io = svc.into_inner();

    let caller = connect_client(&sock_path, PeerRole::Client, "cancel-caller", None, false)?;
    let mut caller_io = caller.into_inner();

    // 1. Even client req.id MUST be rejected with InvalidFrame.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 4,
            method: "service.health".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::ResErr { id: 4, error } => {
            assert_eq!(error.code, ErrorCode::InvalidFrame);
        }
        other => {
            return Err(format!("expected InvalidFrame for even req.id, got {other:?}").into());
        }
    }

    // 2. Send active forwarded service.call (id=3) and verify duplicate req.id=3 is rejected.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 3,
            method: "service.call".into(),
            params: to_map(json!({
                "service_id": "slow-svc",
                "action": "sleep",
                "arguments": { "n": 1 }
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let Envelope::Req {
        id: target_id_1,
        method: fwd_method_1,
        ..
    } = read_frame(&mut svc_io, MAX_FRAME_BYTES)?
    else {
        return Err("expected forwarded service.call #1 at slow-svc".into());
    };
    assert_eq!(fwd_method_1, "service.call");
    assert_eq!(target_id_1 % 2, 0);

    // Duplicate in-flight id=3 -> InvalidFrame (does NOT cancel original id=3).
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 3,
            method: "service.health".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::ResErr { id: 3, error } => {
            assert_eq!(error.code, ErrorCode::InvalidFrame);
        }
        other => {
            return Err(
                format!("expected InvalidFrame for duplicate req.id, got {other:?}").into(),
            );
        }
    }

    // 3. Cancel active forwarded service.call (id=3) via Req rpc.cancel.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 5,
            method: "rpc.cancel".into(),
            params: to_map(json!({ "target_id": 3, "reason": "user_abort" }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let r1 = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
    let r2 = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
    let mut saw_cancelled_3 = false;
    let mut saw_cancel_ok_5 = false;
    for frame in [r1, r2] {
        match frame {
            Envelope::ResErr { id: 3, error } => {
                assert_eq!(error.code, ErrorCode::Cancelled);
                saw_cancelled_3 = true;
            }
            Envelope::ResOk { id: 5, result } => {
                let parsed: RpcCancelResult = serde_json::from_value(Value::Object(result))?;
                assert_eq!(parsed.target_id, 3);
                assert!(parsed.cancelled);
                assert!(!parsed.already_completed);
                saw_cancel_ok_5 = true;
            }
            other => return Err(format!("unexpected frame after Req rpc.cancel: {other:?}").into()),
        }
    }
    assert!(saw_cancelled_3 && saw_cancel_ok_5);

    // Target service MUST receive forwarded rpc.cancel notification for target_id_1.
    match read_frame(&mut svc_io, MAX_FRAME_BYTES)? {
        Envelope::Notify { method, params, .. } if method == "rpc.cancel" => {
            assert_eq!(params.get("target_id"), Some(&json!(target_id_1)));
            assert_eq!(params.get("reason"), Some(&json!("user_abort")));
        }
        other => {
            return Err(
                format!("expected forwarded rpc.cancel Notify at target, got {other:?}").into(),
            );
        }
    }

    // Target sends a LATE ResOk for target_id_1 — MUST be suppressed!
    write_frame(
        &mut svc_io,
        &Envelope::ResOk {
            id: target_id_1,
            result: to_map(json!({ "late": true }))?,
        },
        MAX_FRAME_BYTES,
    )?;

    // Duplicate Req rpc.cancel for id=3 -> cancelled: false, already_completed: true
    // (and if late ResOk had leaked, we would read id=3 here instead of id=7!).
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 7,
            method: "rpc.cancel".into(),
            params: to_map(json!({ "target_id": 3 }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::ResOk { id: 7, result } => {
            let parsed: RpcCancelResult = serde_json::from_value(Value::Object(result))?;
            assert_eq!(parsed.target_id, 3);
            assert!(!parsed.cancelled);
            assert!(parsed.already_completed);
        }
        other => {
            return Err(format!("expected ResOk for duplicate rpc.cancel, got {other:?}").into());
        }
    }

    // 4. Cancel active forwarded service.call (id=9) via one-way Notify rpc.cancel.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 9,
            method: "service.call".into(),
            params: to_map(json!({
                "service_id": "slow-svc",
                "action": "sleep",
                "arguments": { "n": 2 }
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let Envelope::Req {
        id: target_id_2, ..
    } = read_frame(&mut svc_io, MAX_FRAME_BYTES)?
    else {
        return Err("expected forwarded service.call #2 at slow-svc".into());
    };

    write_frame(
        &mut caller_io,
        &Envelope::Notify {
            method: "rpc.cancel".into(),
            seq: None,
            ts_ms: None,
            params: to_map(json!({ "target_id": 9, "reason": "notify_abort" }))?,
        },
        MAX_FRAME_BYTES,
    )?;

    // Caller receives exactly one ResErr(Cancelled) for id=9.
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::ResErr { id: 9, error } => {
            assert_eq!(error.code, ErrorCode::Cancelled);
        }
        other => return Err(format!("expected ResErr(Cancelled) for id=9, got {other:?}").into()),
    }

    // Target receives forwarded rpc.cancel for target_id_2 and emits a LATE ResErr (suppressed).
    match read_frame(&mut svc_io, MAX_FRAME_BYTES)? {
        Envelope::Notify { method, params, .. } if method == "rpc.cancel" => {
            assert_eq!(params.get("target_id"), Some(&json!(target_id_2)));
            assert_eq!(params.get("reason"), Some(&json!("notify_abort")));
        }
        other => {
            return Err(
                format!("expected forwarded rpc.cancel #2 at target, got {other:?}").into(),
            );
        }
    }
    write_frame(
        &mut svc_io,
        &Envelope::ResErr {
            id: target_id_2,
            error: owo_ctl::ErrorObject::new(ErrorCode::InternalError, "late error"),
        },
        MAX_FRAME_BYTES,
    )?;

    // Late cancel after normal completion (id=11) -> cancelled: false, already_completed: true.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 11,
            method: "service.health".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    assert!(matches!(
        read_frame(&mut caller_io, MAX_FRAME_BYTES)?,
        Envelope::ResOk { id: 11, .. }
    ));
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 13,
            method: "rpc.cancel".into(),
            params: to_map(json!({ "target_id": 11 }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::ResOk { id: 13, result } => {
            let parsed: RpcCancelResult = serde_json::from_value(Value::Object(result))?;
            assert_eq!(parsed.target_id, 11);
            assert!(!parsed.cancelled);
            assert!(parsed.already_completed);
        }
        other => return Err(format!("expected late cancel ResOk for id=11, got {other:?}").into()),
    }

    // 5. Exceeding MAX_INFLIGHT_REQUESTS (32) MUST return TooManyInflight, and Notify rpc.cancel
    // frees a slot even at 32/32!
    for i in 0..MAX_INFLIGHT_REQUESTS {
        let req_id = 101 + (i as u64) * 2;
        write_frame(
            &mut caller_io,
            &Envelope::Req {
                id: req_id,
                method: "service.call".into(),
                params: to_map(json!({
                    "service_id": "slow-svc",
                    "action": "hold",
                    "arguments": { "slot": i }
                }))?,
            },
            MAX_FRAME_BYTES,
        )?;
        let _ = read_frame(&mut svc_io, MAX_FRAME_BYTES)?;
    }

    let overflow_id = 101 + (MAX_INFLIGHT_REQUESTS as u64) * 2;
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: overflow_id,
            method: "service.health".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::ResErr { id, error } if id == overflow_id => {
            assert_eq!(error.code, ErrorCode::TooManyInflight);
        }
        other => {
            return Err(format!("expected TooManyInflight on 33rd req, got {other:?}").into());
        }
    }

    // One-way Notify rpc.cancel frees slot 101 so the next request succeeds.
    write_frame(
        &mut caller_io,
        &Envelope::Notify {
            method: "rpc.cancel".into(),
            seq: None,
            ts_ms: None,
            params: to_map(json!({ "target_id": 101 }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
        Envelope::ResErr { id: 101, error } => {
            assert_eq!(error.code, ErrorCode::Cancelled);
        }
        other => return Err(format!("expected Cancelled for id=101, got {other:?}").into()),
    }

    let recovered_id = overflow_id + 2;
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: recovered_id,
            method: "service.health".into(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    assert!(matches!(
        read_frame(&mut caller_io, MAX_FRAME_BYTES)?,
        Envelope::ResOk { id, .. } if id == recovered_id
    ));

    server.stop();
    Ok(())
}

#[test]
fn workspace_uri_parser_and_config_workspace_rpc_resolve_without_log_leak(
) -> Result<(), Box<dyn std::error::Error>> {
    // 1. Unit checks for `<host>:<workspace>[/<rel>]` parser.
    let spec = parse_workspace_uri("mini:owo-spec/CHARTER.md")?;
    assert_eq!(spec.host_id, "mini");
    assert_eq!(spec.workspace_id, "owo-spec");
    assert_eq!(spec.rel_path.as_deref(), Some("CHARTER.md"));
    assert_eq!(spec.canonical(), "mini:owo-spec/CHARTER.md");

    let local_app = parse_workspace_uri("local:app")?;
    assert_eq!(local_app.host_id, "local");
    assert_eq!(local_app.workspace_id, "app");
    assert_eq!(local_app.rel_path, None);
    assert_eq!(local_app.canonical(), "local:app");

    for bad in [
        "",
        "no-colon",
        ":app",
        "local:",
        "local:/etc/passwd",
        "local:app/",
        "local:app//nested",
        "local:app/../secret",
        "local:app/.",
        "local:../secret",
        "all:app",
        "BAD_HOST:app",
        "mini:ws:extra",
        "local:app\\sub",
    ] {
        assert!(
            parse_workspace_uri(bad).is_err(),
            "expected malformed workspace URI '{bad}' to be rejected"
        );
    }

    // 2. Live `owod` `config.workspace_set` / `config.workspace_list` / `config.workspace_resolve`.
    let scratch = TempDir::new()?;
    let sock_path = scratch.path().join("owod.sock");
    let ws_root = scratch.path().join("owo-spec-root");
    fs::create_dir_all(&ws_root)?;

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(scratch.path()))?,
    )?;

    let mut cli = connect_client(&sock_path, PeerRole::Client, "ws-cli", None, false)?;
    let set_res = cli.call(
        "config.workspace_set",
        to_map(json!({
            "host_id": "mini",
            "workspace_id": "owo-spec",
            "local_root_path": ws_root.display().to_string(),
        }))?,
    )?;
    assert_eq!(set_res["host_id"], json!("mini"));
    assert_eq!(set_res["workspace_id"], json!("owo-spec"));

    let list_res = cli.call(
        "config.workspace_list",
        to_map(json!({ "host_id": "mini" }))?,
    )?;
    assert_eq!(list_res["workspaces"].as_array().map(Vec::len), Some(1));

    // Product daemon cannot mutate global workspaces, but CAN resolve them read-only.
    let mut prod = connect_client(
        &sock_path,
        PeerRole::Product,
        "ws-ptyd",
        Some("ptyd"),
        false,
    )?;
    let prod_write = prod.call(
        "config.workspace_set",
        to_map(json!({
            "host_id": "local",
            "workspace_id": "hijack",
            "local_root_path": ws_root.display().to_string(),
        }))?,
    );
    assert!(prod_write.is_err());

    let resolved = prod.call(
        "config.workspace_resolve",
        to_map(json!({ "uri": "mini:owo-spec/CHARTER.md" }))?,
    )?;
    assert_eq!(resolved["host_id"], json!("mini"));
    assert_eq!(resolved["workspace_id"], json!("owo-spec"));
    assert_eq!(resolved["rel_path"], json!("CHARTER.md"));
    assert_eq!(
        resolved["resolved_path"],
        json!(ws_root.join("CHARTER.md").display().to_string())
    );

    // Traversal rejected over RPC too.
    assert!(prod
        .call(
            "config.workspace_resolve",
            to_map(json!({ "uri": "mini:owo-spec/../etc/passwd" }))?,
        )
        .is_err());

    // Verify zero raw OS root path was written to `owo-log.db`.
    let logs = cli.call("log.query", to_map(json!({ "limit": 200 }))?)?;
    let ws_root_str = ws_root.display().to_string();
    for rec in logs["records"].as_array().into_iter().flatten() {
        let encoded = serde_json::to_string(rec)?;
        assert!(
            !encoded.contains(&ws_root_str),
            "raw workspace OS root leaked into owo-log.db: {encoded}"
        );
    }

    drop(prod);
    drop(cli);
    server.stop();
    Ok(())
}

#[test]
fn release_policy_builder_enforces_team_id_on_reserved_namespace_and_shm(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;

    let dev_id_self = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.owod".into()),
        team_identifier: Some("TEAM123456".into()),
        is_adhoc: false,
        is_valid: true,
    };
    let dev_id_missing_team = PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.owod".into()),
        team_identifier: None,
        is_adhoc: false,
        is_valid: true,
    };

    // 1. Developer ID release build lacking Team ID fails closed before serving.
    assert!(matches!(
        owo_ctl::resolve_peer_auth_for_build(true, None, Some(&dev_id_missing_team), false, false),
        Err(owo_ctl::CtlError::PeerAuth(_))
    ));

    // 2. Valid release policy enables both listener code-signing and hub Team-ID enforcement.
    let resolved =
        owo_ctl::resolve_peer_auth_for_build(true, None, Some(&dev_id_self), false, false)?;
    assert!(resolved.peer_policy.verify_code_signing);
    assert!(resolved.enforce_team_id_for_owo);
    assert_eq!(
        resolved.peer_policy.required_team_id.as_deref(),
        Some("TEAM123456")
    );

    let cfg = HubConfig::in_dir(tmp.path()).with_signing_policy(&resolved);
    assert!(cfg.server.enforce_team_id_for_owo);
    assert_eq!(cfg.server.required_team_id.as_deref(), Some("TEAM123456"));
    let mut hub = MicrokernelHub::open(cfg)?;

    let register_owo_params = || -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        to_map(serde_json::to_value(sample_register_params(
            "owo-macros",
            std::process::id(),
        ))?)
    };

    // 3. Ad-hoc and mismatched-Team-ID peers fail closed on reserved `owo-*` registration.
    let mut adhoc_ctx = make_session("adhoc-prod", PeerRole::Product, None, 8101, 1, 1, true);
    adhoc_ctx.peer_code_signing = Some(PeerCodeSigningIdentity {
        signing_identifier: Some("local.macros".into()),
        team_identifier: None,
        is_adhoc: true,
        is_valid: true,
    });
    let adhoc_reg_err = hub
        .dispatch_request(&mut adhoc_ctx, "service.register", register_owo_params()?)
        .err()
        .ok_or("expected Forbidden for ad-hoc peer registering reserved owo-macros")?;
    assert_eq!(adhoc_reg_err.error_code(), ErrorCode::Forbidden);

    let mut wrong_team_ctx = make_session("wrong-team", PeerRole::Product, None, 8102, 2, 2, true);
    wrong_team_ctx.peer_code_signing = Some(PeerCodeSigningIdentity {
        signing_identifier: Some("com.evil.macros".into()),
        team_identifier: Some("OTHER99999".into()),
        is_adhoc: false,
        is_valid: true,
    });
    let wrong_reg_err = hub
        .dispatch_request(
            &mut wrong_team_ctx,
            "service.register",
            register_owo_params()?,
        )
        .err()
        .ok_or("expected Forbidden for mismatched Team ID registering reserved owo-macros")?;
    assert_eq!(wrong_reg_err.error_code(), ErrorCode::Forbidden);

    // 4. Matching Developer ID Team-ID peer succeeds on reserved `owo-*` registration.
    let mut matching_ctx = make_session("valid-team", PeerRole::Product, None, 8103, 3, 3, true);
    matching_ctx.peer_code_signing = Some(PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.macros".into()),
        team_identifier: Some("TEAM123456".into()),
        is_adhoc: false,
        is_valid: true,
    });
    let reg_res = hub.dispatch_request(
        &mut matching_ctx,
        "service.register",
        register_owo_params()?,
    )?;
    assert_eq!(reg_res["registered"], json!(true));

    // 5. Ad-hoc and mismatched-Team-ID peers fail closed on `shm` stream.open, while matching succeeds.
    for (label, ctx) in [
        ("adhoc", &mut adhoc_ctx),
        ("wrong-team", &mut wrong_team_ctx),
    ] {
        let shm_err = hub
            .dispatch_request(
                ctx,
                "stream.open",
                to_map(json!({
                    "service_id": "owo-macros",
                    "purpose": "audio.rms",
                    "transports": ["shm"],
                    "max_bytes": 4096
                }))?,
            )
            .err()
            .ok_or_else(|| format!("expected UnsupportedTransport for {label} peer shm open"))?;
        assert_eq!(shm_err.error_code(), ErrorCode::UnsupportedTransport);
    }

    let shm_ok = hub.dispatch_request(
        &mut matching_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "owo-macros",
            "purpose": "audio.rms",
            "transports": ["shm"],
            "max_bytes": 4096
        }))?,
    )?;
    assert_eq!(shm_ok["transport"], json!("shm"));

    Ok(())
}

#[test]
fn ticket_147_hello_snapshot_omits_legacy_theme_preset_and_open_stream_transport_negotiates_fail_closed(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;

    // 1. MicrokernelHub::hello_snapshot() returns theme_preset: None and omits it on the wire.
    let snap = hub.hello_snapshot();
    assert_eq!(snap.theme_preset, None);
    let snap_wire = serde_json::to_value(&snap)?;
    assert!(snap_wire.get("theme_preset").is_none());
    assert_eq!(snap_wire.get("config_rev"), Some(&json!(snap.config_rev)));

    // 2. Register a target service and test reserved/future StreamTransport negotiation.
    let mut svc_ctx = make_session(
        "t147-svc",
        PeerRole::Product,
        Some("ptyd"),
        7001,
        1,
        1,
        true,
    );
    hub.dispatch_request(
        &mut svc_ctx,
        "service.register",
        to_map(serde_json::to_value(sample_register_params("ptyd", 7001))?)?,
    )?;

    let mut caller_ctx = make_session("t147-caller", PeerRole::Client, None, 7002, 1, 2, true);

    // Reserved/future transports without a supported fallback fail closed with UnsupportedTransport.
    for token in ["shm_ring", "mach_port", "future_rdma"] {
        let err = hub
            .dispatch_request(
                &mut caller_ctx,
                "stream.open",
                to_map(json!({
                    "service_id": "ptyd",
                    "purpose": "pty.io",
                    "transports": [token]
                }))?,
            )
            .err()
            .ok_or_else(|| format!("expected UnsupportedTransport for '{token}'"))?;
        assert_eq!(err.error_code(), ErrorCode::UnsupportedTransport);
    }

    // Reserved/future transport paired with inband cleanly falls back to inband.
    let fallback = hub.dispatch_request(
        &mut caller_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "ptyd",
            "purpose": "pty.io",
            "transports": ["shm_ring", "mach_port", "inband"]
        }))?,
    )?;
    assert_eq!(fallback["transport"], json!("inband"));

    // Legacy side-socket transport keys in `stream.open` fail closed with UnsupportedTransport.
    let smuggled_err = hub
        .dispatch_request(
            &mut caller_ctx,
            "stream.open",
            to_map(json!({
                "service_id": "ptyd",
                "purpose": "pty.io",
                "transports": ["inband"],
                "unix_path": "/tmp/legacy.sock"
            }))?,
        )
        .err()
        .ok_or("expected UnsupportedTransport for legacy unix_path")?;
    assert_eq!(smuggled_err.error_code(), ErrorCode::UnsupportedTransport);

    Ok(())
}

/// Regression for #318 / A6.4: release builds with `enforce_team_id_for_owo = true` and
/// `required_team_id = None` (ad-hoc/local signed) must allow same-UID `stream.open(shm)`,
/// reject invalid signatures, and still enforce Team ID when `required_team_id = Some(...)`.
#[test]
fn a6_4_release_shm_allows_same_uid_when_team_id_unconfigured_and_enforces_when_set(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let shm_dir = tmp.path().join("shm");
    fs::create_dir_all(&shm_dir)?;
    fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;

    // 1. `enforce_team_id_for_owo = true` with `required_team_id = None`:
    //    valid ad-hoc or unsigned same-UID peers succeed; invalid signature fails closed.
    let mut local_cfg = HubConfig::in_dir(&tmp.path().join("local-release"));
    local_cfg.shm_dir = Some(shm_dir.clone());
    local_cfg.server.enforce_team_id_for_owo = true;
    local_cfg.server.required_team_id = None;
    let mut local_hub = MicrokernelHub::open(local_cfg)?;

    let mut adhoc_ctx = make_session("adhoc-mux", PeerRole::Client, None, 7201, 1, 1, true);
    adhoc_ctx.peer_code_signing = Some(PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.mux".into()),
        team_identifier: None,
        is_adhoc: true,
        is_valid: true,
    });
    let opened_adhoc = local_hub.dispatch_request(
        &mut adhoc_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "buddy",
            "purpose": "frames.v1",
            "transports": ["shm"],
            "max_bytes": 4096
        }))?,
    )?;
    assert_eq!(opened_adhoc["transport"], json!("shm"));

    let mut nosig_ctx = make_session("nosig-mux", PeerRole::Client, None, 7202, 1, 2, true);
    nosig_ctx.peer_code_signing = None;
    let opened_nosig = local_hub.dispatch_request(
        &mut nosig_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "buddy",
            "purpose": "frames.v1",
            "transports": ["shm"],
            "max_bytes": 4096
        }))?,
    )?;
    assert_eq!(opened_nosig["transport"], json!("shm"));

    let mut invalid_sig_ctx = make_session("bad-sig", PeerRole::Client, None, 7203, 1, 3, true);
    invalid_sig_ctx.peer_code_signing = Some(PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.mux".into()),
        team_identifier: None,
        is_adhoc: true,
        is_valid: false,
    });
    let bad_err = local_hub
        .dispatch_request(
            &mut invalid_sig_ctx,
            "stream.open",
            to_map(json!({
                "service_id": "buddy",
                "purpose": "frames.v1",
                "transports": ["shm"],
                "max_bytes": 4096
            }))?,
        )
        .err()
        .ok_or("expected invalid signature to be rejected for shm")?;
    assert_eq!(bad_err.error_code(), ErrorCode::UnsupportedTransport);

    // 2. `required_team_id = Some("TEAM123456")`: ad-hoc is rejected, matching Team ID succeeds.
    let mut signed_cfg = HubConfig::in_dir(&tmp.path().join("signed-release"));
    signed_cfg.shm_dir = Some(shm_dir);
    signed_cfg.server.enforce_team_id_for_owo = true;
    signed_cfg.server.required_team_id = Some("TEAM123456".to_owned());
    let mut signed_hub = MicrokernelHub::open(signed_cfg)?;

    let adhoc_rejected = signed_hub
        .dispatch_request(
            &mut adhoc_ctx,
            "stream.open",
            to_map(json!({
                "service_id": "buddy",
                "purpose": "frames.v1",
                "transports": ["shm"],
                "max_bytes": 4096
            }))?,
        )
        .err()
        .ok_or("expected ad-hoc peer rejected when required_team_id is configured")?;
    assert_eq!(adhoc_rejected.error_code(), ErrorCode::UnsupportedTransport);

    let mut team_ctx = make_session("team-mux", PeerRole::Client, None, 7204, 1, 4, true);
    team_ctx.peer_code_signing = Some(PeerCodeSigningIdentity {
        signing_identifier: Some("dev.owo.mux".into()),
        team_identifier: Some("TEAM123456".into()),
        is_adhoc: false,
        is_valid: true,
    });
    let opened_team = signed_hub.dispatch_request(
        &mut team_ctx,
        "stream.open",
        to_map(json!({
            "service_id": "buddy",
            "purpose": "frames.v1",
            "transports": ["shm"],
            "max_bytes": 4096
        }))?,
    )?;
    assert_eq!(opened_team["transport"], json!("shm"));
    Ok(())
}

/// A5.8: the 6 zero-caller legacy RPC aliases are deleted and return `MethodNotFound`.
#[test]
fn a5_8_deleted_dead_rpc_aliases_return_method_not_found() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempDir::new()?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut ctx = make_session("alias-check", PeerRole::Client, None, 7301, 1, 1, true);
    for dead_alias in [
        "register",
        "health.report",
        "component.rescan",
        "component.list",
        "event.subscribe",
        "event.unsubscribe",
    ] {
        let err = hub
            .dispatch_request(&mut ctx, dead_alias, Map::new())
            .err()
            .ok_or_else(|| format!("expected MethodNotFound for deleted alias '{dead_alias}'"))?;
        assert_eq!(
            err.error_code(),
            ErrorCode::MethodNotFound,
            "deleted alias '{dead_alias}' must return MethodNotFound"
        );
    }
    Ok(())
}

/// #527: `create_socketpair` tunes `SO_SNDBUF`/`SO_RCVBUF` to full `MAX_FRAME_BYTES + 4` MTU
/// so both ends can simultaneously enqueue a full 256 KiB wire frame without deadlock.
#[test]
fn create_socketpair_tunes_af_unix_mtu_buffers_and_passes_256kib_roundtrip(
) -> Result<(), Box<dyn std::error::Error>> {
    let (fd_a, fd_b) = create_socketpair()?;

    let mut sock_a = UnixStream::from(fd_a);
    let mut sock_b = UnixStream::from(fd_b);
    sock_a.set_read_timeout(Some(Duration::from_secs(2)))?;
    sock_a.set_write_timeout(Some(Duration::from_secs(2)))?;
    sock_b.set_read_timeout(Some(Duration::from_secs(2)))?;
    sock_b.set_write_timeout(Some(Duration::from_secs(2)))?;

    let payload_a: Vec<u8> = (0..(MAX_FRAME_BYTES + owo_ctl::FRAME_HEADER_LEN))
        .map(|i| (i % 251) as u8)
        .collect();
    let payload_b: Vec<u8> = (0..(MAX_FRAME_BYTES + owo_ctl::FRAME_HEADER_LEN))
        .map(|i| ((i * 7 + 13) % 251) as u8)
        .collect();

    // Both ends write a full 262_148 B wire frame before either reads (deadlocks/times out on
    // untuned 8 KiB Darwin buffers).
    sock_a.write_all(&payload_a)?;
    sock_b.write_all(&payload_b)?;

    let mut recv_on_b = vec![0u8; payload_a.len()];
    let mut recv_on_a = vec![0u8; payload_b.len()];
    sock_b.read_exact(&mut recv_on_b)?;
    sock_a.read_exact(&mut recv_on_a)?;
    assert_eq!(recv_on_b, payload_a);
    assert_eq!(recv_on_a, payload_b);
    Ok(())
}

/// #527: live `HubServer` + `CtlClient` round-trip a full-MTU (~256 KiB) `service.call`
/// request and response over a real `AF_UNIX` socket without deadlock or truncation.
#[test]
fn hub_server_roundtrips_full_mtu_256kib_service_call() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let mut svc_client = connect_client(
        &sock_path,
        PeerRole::Product,
        "owo-mtu-svc",
        Some("buddy"),
        true,
    )?;
    let _reg = svc_client.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "buddy",
            std::process::id(),
        ))?)?,
    )?;

    let mut svc_io = svc_client.into_inner();
    svc_io.set_read_timeout(Some(Duration::from_secs(5)))?;
    svc_io.set_write_timeout(Some(Duration::from_secs(5)))?;

    let svc_thread = std::thread::spawn(move || -> Result<(), String> {
        let req = read_frame(&mut svc_io, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        let Envelope::Req { id, params, .. } = req else {
            return Err(format!("expected Req on service peer, got {req:?}"));
        };
        let echoed = params
            .get("arguments")
            .and_then(|a| a.get("blob"))
            .and_then(Value::as_str)
            .ok_or_else(|| "missing arguments.blob".to_owned())?
            .to_owned();
        let mut res_map = Map::new();
        res_map.insert("echo".into(), Value::String(echoed));
        let res = Envelope::ResOk {
            id,
            result: res_map,
        };
        write_frame(&mut svc_io, &res, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        Ok(())
    });

    let mut caller = connect_client(&sock_path, PeerRole::Client, "owo-mtu-caller", None, true)?;
    let big_blob = "m".repeat(240 * 1024);
    let reply = caller.call(
        "service.call",
        to_map(json!({
            "service_id": "buddy",
            "action": "ping",
            "arguments": { "blob": big_blob }
        }))?,
    )?;

    let svc_res = svc_thread
        .join()
        .map_err(|_| "service echo thread panicked")?;
    svc_res.map_err(|msg| format!("service thread failed: {msg}"))?;
    assert_eq!(
        reply.get("echo").and_then(Value::as_str),
        Some(big_blob.as_str())
    );

    server.stop();
    Ok(())
}

/// #527 regression: a peer negotiating `MIN_NEGOTIATED_FRAME_BYTES` (`4_096` B, decoder
/// `hard_cap = 8_200` B) that pipelines `> 24 KiB` of valid small frames in one burst — both
/// immediately behind `hello` and post-`hello` — must never suffer spurious `FrameTooLarge`
/// disconnects under 256 KiB socket buffers and 64 KiB reactor reads.
#[test]
fn hub_server_pipelines_small_mtu_frames_without_false_frame_too_large(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let (mut stream, _peer) = connect_verified(&sock_path, Duration::from_secs(5))?;
    let small_mtu = owo_ctl::MIN_NEGOTIATED_FRAME_BYTES as usize;

    let mut hello = make_hello(PeerRole::Client, "small-mtu-pipe", None, false);
    hello.max_frame_bytes = small_mtu as u32;
    let hello_env = Envelope::Req {
        id: 1,
        method: "hello".into(),
        params: to_map(serde_json::to_value(&hello)?)?,
    };

    // Build valid ~3 KiB requests (each well under 4_096 B, total burst > 24 KiB >> 8_200 B).
    let pad = "p".repeat(3_000);
    let mut initial_burst = owo_ctl::encode_frame(&hello_env, small_mtu)?;
    for idx in 0..8u64 {
        let req = Envelope::Req {
            id: 3 + idx * 2,
            method: "service.discover".into(),
            params: to_map(json!({ "pad": pad }))?,
        };
        initial_burst.extend_from_slice(&owo_ctl::encode_frame(&req, small_mtu)?);
    }
    stream.write_all(&initial_burst)?;

    let hello_res = read_frame(&mut stream, small_mtu)?;
    assert!(
        matches!(hello_res, Envelope::ResOk { id: 1, .. }),
        "expected hello ResOk, got {hello_res:?}"
    );
    for idx in 0..8u64 {
        let expected_id = 3 + idx * 2;
        let res = read_frame(&mut stream, small_mtu)?;
        assert!(
            matches!(res, Envelope::ResOk { id, .. } | Envelope::ResErr { id, .. } if id == expected_id),
            "expected response for pipelined req {expected_id}, got {res:?}"
        );
    }

    // Active phase: pipeline 10 more ~3 KiB frames (~30 KiB >> 8_200 B hard_cap) in one write.
    let mut active_burst = Vec::new();
    for idx in 0..10u64 {
        let req = Envelope::Req {
            id: 21 + idx * 2,
            method: "service.discover".into(),
            params: to_map(json!({ "pad": pad }))?,
        };
        active_burst.extend_from_slice(&owo_ctl::encode_frame(&req, small_mtu)?);
    }
    stream.write_all(&active_burst)?;
    for idx in 0..10u64 {
        let expected_id = 21 + idx * 2;
        let res = read_frame(&mut stream, small_mtu)?;
        assert!(
            matches!(res, Envelope::ResOk { id, .. } | Envelope::ResErr { id, .. } if id == expected_id),
            "expected active pipelined response {expected_id}, got {res:?}"
        );
    }

    server.stop();
    Ok(())
}

/// #527 regression: `drain_final_replies` uses the raised `266_240` B per-turn budget so an
/// exiting service's `> 64 KiB` (`200 KiB`) final response survives a failed concurrent hub write
/// (fails with `Unavailable` under the old `64 KiB` `MAX_READ_BYTES_PER_TURN`).
#[test]
fn hub_server_drains_over_64kib_final_reply_on_service_teardown(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let mut svc = connect_client(
        &sock_path,
        PeerRole::Product,
        "final-mtu-svc",
        Some("buddy"),
        true,
    )?;
    svc.call("state.watch", Map::new())?;
    svc.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "buddy",
            std::process::id(),
        ))?)?,
    )?;
    let mut svc_io = svc.into_inner();
    let mut caller_io = connect_client(&sock_path, PeerRole::Client, "final-mtu-caller", None, true)?
        .into_inner();

    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 77,
            method: "service.call".into(),
            params: to_map(json!({
                "service_id": "buddy",
                "action": "ping",
                "arguments": {},
                "timeout_ms": 5000
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let Envelope::Req { id: fwd_id, .. } = read_frame(&mut svc_io, MAX_FRAME_BYTES)? else {
        return Err("expected forwarded Req on service peer".into());
    };

    // Hold the hub lock so the hub's concurrent `state.delta` write fails after `svc_io` drops,
    // forcing `close_peer(write_failed=true)` -> `drain_final_replies` to drain the 200 KiB reply.
    let big_reply = "r".repeat(200 * 1024);
    let hub_handle = server.hub_handle().ok_or("hub handle missing")?;
    let guard = hub_handle.lock().map_err(|_| "hub lock poisoned")?;
    write_frame(
        &mut svc_io,
        &Envelope::Notify {
            method: "state.publish".into(),
            seq: None,
            ts_ms: None,
            params: to_map(json!({
                "service_id": "buddy",
                "key": "ambient",
                "payload": { "closing": true }
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    write_frame(
        &mut svc_io,
        &Envelope::ResOk {
            id: fwd_id,
            result: to_map(json!({ "blob": big_reply }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    drop(svc_io);
    drop(guard);

    let final_res = read_frame(&mut caller_io, MAX_FRAME_BYTES)?;
    match final_res {
        Envelope::ResOk { id: 77, result } => {
            assert_eq!(result.get("blob").and_then(Value::as_str), Some(big_reply.as_str()));
        }
        other => return Err(format!("expected 200 KiB ResOk for id 77, got {other:?}").into()),
    }

    server.stop();
    Ok(())
}

#[test]
fn stream_open_notify_forwards_extra_across_all_four_modes_and_fails_closed(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::fd::AsFd as _;

    let tmp = TempDir::new()?;
    let sock_path = tmp.path().join("owod.sock");
    let shm_dir = tmp.path().join("shm");
    fs::create_dir_all(&shm_dir)?;
    fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;

    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.shm_dir = Some(shm_dir);
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let mut svc = connect_client(&sock_path, PeerRole::Product, "print", Some("print"), true)?;
    let _ = svc.call(
        "service.register",
        to_map(serde_json::to_value(sample_register_params(
            "print",
            std::process::id(),
        ))?)?,
    )?;
    let mut svc_io = svc.into_inner();

    let caller = connect_client(&sock_path, PeerRole::Client, "mux-530", None, true)?;
    let mut caller_io = caller.into_inner();

    // 1. Inband mode forwards validated `extra.device_id`.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 11,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "device_id": "x1c-inband",
                "quality": "hd"
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let Envelope::ResOk { id: 11, result } = read_frame(&mut caller_io, MAX_FRAME_BYTES)? else {
        return Err("expected ResOk for inband stream.open".into());
    };
    let inband_opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(inband_opened.transport, StreamTransport::Inband);
    let Envelope::Notify { method, params, .. } = read_frame(&mut svc_io, MAX_FRAME_BYTES)? else {
        return Err("expected inband stream.open Notify".into());
    };
    assert_eq!(method, "stream.open");
    let inband_notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))?;
    inband_notify.validate()?;
    assert_eq!(inband_notify.stream_id, inband_opened.stream_id);
    assert_eq!(inband_notify.purpose, "print_camera");
    assert_eq!(inband_notify.transport, Some(StreamTransport::Inband));
    assert_eq!(inband_notify.fd_kind, None);
    assert_eq!(
        inband_notify.extra.get("device_id"),
        Some(&json!("x1c-inband"))
    );
    assert_eq!(inband_notify.extra.get("quality"), Some(&json!("hd")));

    // 2. Socket mode (`transport: "fd", fd_kind: "socket"`) forwards validated `extra.device_id`.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 13,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["fd"],
                "fd_kind": "socket",
                "device_id": "x1c-socket"
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let Envelope::ResOk { id: 13, result } = read_frame(&mut caller_io, MAX_FRAME_BYTES)? else {
        return Err("expected ResOk for socket stream.open".into());
    };
    let sock_opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(sock_opened.transport, StreamTransport::Fd);
    assert_eq!(sock_opened.fd_kind, Some(StreamFdKind::Socket));
    let mut caller_sock_tag = [0u8; 4];
    let (_n, _caller_sock_fd) = recv_stream_fd(
        caller_io.as_raw_fd(),
        &mut caller_sock_tag,
        StreamFdKind::Socket,
    )?;
    assert_eq!(u32::from_be_bytes(caller_sock_tag), sock_opened.stream_id);

    let Envelope::Notify { method, params, .. } = read_frame(&mut svc_io, MAX_FRAME_BYTES)? else {
        return Err("expected socket stream.open Notify".into());
    };
    assert_eq!(method, "stream.open");
    let sock_notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))?;
    sock_notify.validate()?;
    assert_eq!(sock_notify.stream_id, sock_opened.stream_id);
    assert_eq!(sock_notify.fd_kind, Some(StreamFdKind::Socket));
    assert_eq!(
        sock_notify.extra.get("device_id"),
        Some(&json!("x1c-socket"))
    );
    let mut svc_sock_tag = [0u8; 4];
    let (_n, _svc_sock_fd) =
        recv_stream_fd(svc_io.as_raw_fd(), &mut svc_sock_tag, StreamFdKind::Socket)?;
    assert_eq!(u32::from_be_bytes(svc_sock_tag), sock_opened.stream_id);

    // 3. SHM mode (`transport: "shm", fd_kind: "shm"`) forwards validated `extra.device_id`.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 15,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["shm"],
                "fd_kind": "shm",
                "max_bytes": 4096,
                "device_id": "x1c-shm"
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let Envelope::ResOk { id: 15, result } = read_frame(&mut caller_io, MAX_FRAME_BYTES)? else {
        return Err("expected ResOk for shm stream.open".into());
    };
    let shm_opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(shm_opened.transport, StreamTransport::Shm);
    assert_eq!(shm_opened.fd_kind, Some(StreamFdKind::Shm));
    let mut caller_shm_tag = [0u8; 4];
    let (_n, _caller_shm_fd) =
        recv_stream_fd(caller_io.as_raw_fd(), &mut caller_shm_tag, StreamFdKind::Shm)?;
    assert_eq!(u32::from_be_bytes(caller_shm_tag), shm_opened.stream_id);

    let Envelope::Notify { method, params, .. } = read_frame(&mut svc_io, MAX_FRAME_BYTES)? else {
        return Err("expected shm stream.open Notify".into());
    };
    assert_eq!(method, "stream.open");
    let shm_notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))?;
    shm_notify.validate()?;
    assert_eq!(shm_notify.stream_id, shm_opened.stream_id);
    assert_eq!(shm_notify.fd_kind, Some(StreamFdKind::Shm));
    assert_eq!(shm_notify.extra.get("device_id"), Some(&json!("x1c-shm")));
    let mut svc_shm_tag = [0u8; 4];
    let (_n, _svc_shm_fd) =
        recv_stream_fd(svc_io.as_raw_fd(), &mut svc_shm_tag, StreamFdKind::Shm)?;
    assert_eq!(u32::from_be_bytes(svc_shm_tag), shm_opened.stream_id);

    // 4. PendingBlobHandoff mode (`transport: "fd", fd_kind: "blob"`) forwards validated `extra.device_id`.
    let blob_path = tmp.path().join("blob-530.bin");
    fs::write(&blob_path, b"blob-530-payload")?;
    let ro_blob = fs::File::open(&blob_path)?;
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 17,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["fd"],
                "fd_kind": "blob",
                "device_id": "x1c-blob"
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    send_stream_fd(caller_io.as_raw_fd(), b"BLOB", ro_blob.as_fd())?;
    drop(ro_blob);

    let Envelope::ResOk { id: 17, result } = read_frame(&mut caller_io, MAX_FRAME_BYTES)? else {
        return Err("expected ResOk for blob stream.open".into());
    };
    let blob_opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(blob_opened.transport, StreamTransport::Fd);
    assert_eq!(blob_opened.fd_kind, Some(StreamFdKind::Blob));

    let Envelope::Notify { method, params, .. } = read_frame(&mut svc_io, MAX_FRAME_BYTES)? else {
        return Err("expected blob stream.open Notify".into());
    };
    assert_eq!(method, "stream.open");
    let blob_notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))?;
    blob_notify.validate()?;
    assert_eq!(blob_notify.stream_id, blob_opened.stream_id);
    assert_eq!(blob_notify.fd_kind, Some(StreamFdKind::Blob));
    assert_eq!(
        blob_notify.extra.get("device_id"),
        Some(&json!("x1c-blob"))
    );
    let mut svc_blob_tag = [0u8; 4];
    let (_n, svc_blob_fd) =
        recv_stream_fd(svc_io.as_raw_fd(), &mut svc_blob_tag, StreamFdKind::Blob)?;
    assert_eq!(u32::from_be_bytes(svc_blob_tag), blob_opened.stream_id);
    let mut blob_bytes = Vec::new();
    fs::File::from(svc_blob_fd).read_to_end(&mut blob_bytes)?;
    assert_eq!(blob_bytes, b"blob-530-payload");

    // 5. Fail-closed over live owod: legacy side-socket, reserved/smuggled, and oversize extra keys.
    let mut too_many = Map::new();
    too_many.insert("service_id".into(), json!("print"));
    too_many.insert("purpose".into(), json!("print_camera"));
    too_many.insert("transports".into(), json!(["inband"]));
    for i in 0..17 {
        too_many.insert(format!("k{i}"), json!(i));
    }
    let bad_cases = [
        (
            19u64,
            to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "direct_socket_path": "/tmp/evil.sock"
            }))?,
            ErrorCode::UnsupportedTransport,
        ),
        (
            21u64,
            to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "unix_path": "/tmp/evil.sock"
            }))?,
            ErrorCode::UnsupportedTransport,
        ),
        (
            23u64,
            to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "stream_id": 999
            }))?,
            ErrorCode::InvalidParams,
        ),
        (
            25u64,
            to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "caller_uid": 0
            }))?,
            ErrorCode::InvalidParams,
        ),
        (
            27u64,
            to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "hub_epoch": 42
            }))?,
            ErrorCode::InvalidParams,
        ),
        (
            29u64,
            to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "audit_token": "spoof"
            }))?,
            ErrorCode::InvalidParams,
        ),
        (31u64, too_many, ErrorCode::InvalidParams),
        (
            33u64,
            to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "big": "x".repeat(2_050)
            }))?,
            ErrorCode::InvalidParams,
        ),
    ];

    for (req_id, params, expected_code) in bad_cases {
        write_frame(
            &mut caller_io,
            &Envelope::Req {
                id: req_id,
                method: "stream.open".into(),
                params,
            },
            MAX_FRAME_BYTES,
        )?;
        match read_frame(&mut caller_io, MAX_FRAME_BYTES)? {
            Envelope::ResErr { id, error } => {
                assert_eq!(id, req_id);
                assert_eq!(
                    error.code, expected_code,
                    "req {req_id} expected {expected_code:?}, got {:?}",
                    error.code
                );
            }
            other => {
                return Err(
                    format!("expected ResErr({expected_code:?}) for req {req_id}, got {other:?}")
                        .into(),
                );
            }
        }
    }

    // 6. Verify rejected requests leaked zero notifications to target and zero broker slots:
    // the very next valid stream.open must be the next frame arriving on `svc_io`.
    write_frame(
        &mut caller_io,
        &Envelope::Req {
            id: 35,
            method: "stream.open".into(),
            params: to_map(json!({
                "service_id": "print",
                "purpose": "print_camera",
                "transports": ["inband"],
                "device_id": "x1c-sentinel"
            }))?,
        },
        MAX_FRAME_BYTES,
    )?;
    let Envelope::ResOk { id: 35, result } = read_frame(&mut caller_io, MAX_FRAME_BYTES)? else {
        return Err("expected ResOk for sentinel inband stream.open".into());
    };
    let sentinel_opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(
        sentinel_opened.stream_id,
        blob_opened.stream_id + 1,
        "rejected stream.open calls must not allocate broker stream_id slots"
    );
    let Envelope::Notify { method, params, .. } = read_frame(&mut svc_io, MAX_FRAME_BYTES)? else {
        return Err("expected sentinel stream.open Notify".into());
    };
    assert_eq!(method, "stream.open");
    let sentinel_notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))?;
    sentinel_notify.validate()?;
    assert_eq!(sentinel_notify.stream_id, sentinel_opened.stream_id);
    assert_eq!(
        sentinel_notify.extra.get("device_id"),
        Some(&json!("x1c-sentinel"))
    );

    server.stop();
    Ok(())
}
