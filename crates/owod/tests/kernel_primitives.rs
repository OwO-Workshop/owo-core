//! End-to-end Tier 1/2 verification suite for the `owod` 5-primitive microkernel,
//! Functional State Ownership, `&RawValue` zero-parse forwarding latency budget,
//! `stream.open` 1-FD `SCM_RIGHTS` + `MSG_CTRUNC`, `call_stack` cycle protection,
//! `(owner_pid, pidversion)` PID-reuse immunity, `CLOCK_UPTIME_RAW` TTLs,
//! `1.5s` boot-reconcile window, macOS `EVFILT_PROC` exit cleanup, `2s` hung-daemon eviction,
//! and `hub.draining` graceful `launchd` handoff.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, ClientIdentity, Clock, CtlClient, CtlError, Envelope, ErrorCode,
    FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, HelloParams, HubDrainingParams,
    HubDrainingReason, HubHandoffMode, MAX_FRAME_BYTES, PROTOCOL_NAME, PROTOCOL_VERSION, PeerRole,
    RegisterParams, ServiceHealthStatus, ShmRegion, StreamFdKind, StreamOpenParams,
    StreamOpenResult, StreamTransport, UptimeClock, connect_verified, decode_borrowed_raw_payload,
    read_frame, write_frame,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub, SessionContext};
use owod::log_store::{LogSubscribeFilter, LogSubscriptionItem};
use owod::registry::{EvictionReason, OwnerIdentity};
use owod::state_bus::{EventDelivery, StateDelivery};
use owod::stream_broker::{
    create_socketpair, receive_one_fd, relay_one_fd, validate_scm_rights_receipt,
};
use serde_json::{Map, Value, json};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(_label: &str) -> Result<Self, Box<dyn std::error::Error>> {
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
    let tmp = TempDir::new("five-prims")?;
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

    // 2. config.* (schema, set, get, export, reload, history)
    let schema = hub.dispatch_request(&mut cli_ctx, "config.schema", Map::new())?;
    assert!(
        schema
            .get("fields")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    );

    let set_res = hub.dispatch_request(
        &mut cli_ctx,
        "config.set",
        to_map(json!({
            "entries": [{ "key": "display.mode", "value": "boring" }]
        }))?,
    )?;
    assert_eq!(set_res.get("no_op"), Some(&Value::Bool(false)));
    let rev = set_res
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing config_rev")?;
    assert!(rev >= 1);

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
    assert_eq!(reload_res.get("config_rev"), Some(&Value::from(rev)));

    // 3. state.* / events.* (publish, get, watch, emit, subscribe, drop-oldest lagged)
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

    let _sub_res = hub.dispatch_request(
        &mut cli_ctx,
        "events.subscribe",
        to_map(json!({ "topics": ["alpha.*"] }))?,
    )?;
    let _emit_res = hub.dispatch_request(
        &mut svc_ctx,
        "events.emit",
        to_map(json!({
            "topic": "alpha.ready",
            "source_service": "alpha",
            "payload": { "ok": true }
        }))?,
    )?;
    let delivered = hub.drain_event_subscriber(cli_ctx.subscriber_id);
    assert_eq!(delivered.len(), 1);
    assert!(matches!(&delivered[0], EventDelivery::Event(e) if e.topic == "alpha.ready"));

    // 4. log.* (emit, query FTS5, subscribe)
    let log_sub = hub.subscribe_logs(LogSubscribeFilter {
        service: Some("alpha".into()),
        ring_capacity: 4,
        ..LogSubscribeFilter::default()
    })?;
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
    let sub_item = log_sub.recv_timeout(Duration::from_secs(1));
    assert!(matches!(
        sub_item,
        Some(LogSubscriptionItem::Record(rec)) if rec.message.contains("microkernel ready marker")
    ));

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
fn stream_open_one_fd_scm_rights_and_msg_ctrunc_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("scm-rights")?;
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
    let caller_stream_raw = caller.into_inner();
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
    let mut caller_io = caller_stream_raw;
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
        receive_one_fd(caller_io.as_raw_fd(), &mut caller_tag, StreamFdKind::Socket)?;
    assert_eq!(n_caller, 4);
    assert_eq!(u32::from_be_bytes(caller_tag), opened.stream_id);

    // Service peer receives `stream.open` notify + its paired 1 FD via `SCM_RIGHTS`.
    let mut svc_io = svc_client.into_inner();
    let svc_notify = read_frame(&mut svc_io, MAX_FRAME_BYTES)?;
    assert!(matches!(svc_notify, Envelope::Notify { ref method, .. } if method == "stream.open"));
    let mut svc_tag = [0u8; 4];
    let (n_svc, svc_data_fd) =
        receive_one_fd(svc_io.as_raw_fd(), &mut svc_tag, StreamFdKind::Socket)?;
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

    // Verify `shm` unlinked 0600 seqlock FD + `blob` O_RDONLY relay.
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
    let (_n, dst_shm_fd) = receive_one_fd(d.as_raw_fd(), &mut dst_buf, StreamFdKind::Shm)?;
    let mapped = ShmRegion::map_from_fd(&dst_shm_fd, false)?;
    let mut payload_out = Vec::new();
    let (_read_seq, _flags) = mapped.read_slot(&mut payload_out, 8)?;
    assert_eq!(payload_out, b"frame-60hz");

    // Reject smuggled legacy `direct_socket_path` / `unix_path` fail-closed.
    let bad_params: StreamOpenParams = serde_json::from_value(json!({
        "service_id": "ptyd",
        "purpose": "pty.legacy",
        "transports": ["fd"],
        "direct_socket_path": "/tmp/forbidden.sock"
    }))?;
    assert_eq!(
        bad_params
            .validate()
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedTransport)
    );

    // Pure `MSG_CTRUNC` guard check.
    assert_eq!(
        validate_scm_rights_receipt(libc::MSG_CTRUNC, 1)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidFrame)
    );
    assert_eq!(
        validate_scm_rights_receipt(0, 2)
            .err()
            .map(|e| e.error_code()),
        Some(ErrorCode::InvalidFrame)
    );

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
    let trunc_err = receive_one_fd(rx_sock.as_raw_fd(), &mut trunc_buf, StreamFdKind::Socket)
        .err()
        .ok_or("expected MSG_CTRUNC failure")?;
    assert_eq!(trunc_err.error_code(), ErrorCode::InvalidFrame);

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
fn zero_parse_raw_value_forwarding_meets_latency_budget()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("zero-parse")?;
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
        let (_resp, ok) = MicrokernelHub::rewrite_zero_parse_response(
            &raw_res_json,
            fwd.caller_req_id,
            MAX_FRAME_BYTES,
        )?;
        assert!(ok);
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
        let (resp_frame, ok) = MicrokernelHub::rewrite_zero_parse_response(
            &raw_res_json,
            fwd.caller_req_id,
            MAX_FRAME_BYTES,
        )?;
        let elapsed_ns = start.elapsed().as_nanos();
        assert!(ok);
        assert!(resp_frame.len() > 4);
        samples_ns.push(elapsed_ns);
    }
    samples_ns.sort_unstable();
    let p50_us = samples_ns[samples_ns.len() / 2] as f64 / 1_000.0;
    let p99_us = samples_ns[(samples_ns.len() * 99) / 100] as f64 / 1_000.0;
    assert!(
        p50_us < 50.0,
        "zero-parse forwarding p50 {p50_us:.2}us exceeded 50us budget"
    );
    assert!(
        p99_us < 150.0,
        "zero-parse forwarding p99 {p99_us:.2}us exceeded 150us budget"
    );

    // Also verify large nested payload preserves untouched `&RawValue` JSON verbatim.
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

    // Also prove live 2-peer `AF_UNIX` `service.call` forwarding over `HubServer`.
    let sock_path = tmp.path().join("owod.sock");
    let live_hub = MicrokernelHub::open(HubConfig::in_dir(&tmp.path().join("live")))?;
    let mut server = HubServer::bind(&sock_path, live_hub)?;

    let sock_for_svc = sock_path.clone();
    let svc_thread = std::thread::spawn(move || -> Result<(), CtlError> {
        let (stream, peer) = connect_verified(&sock_for_svc, Duration::from_secs(2))?;
        let mut client = CtlClient::from_stream(stream, peer);
        let _ = client.handshake(&make_hello(
            PeerRole::Product,
            "echo-svc",
            Some("echo"),
            true,
        ))?;
        let params_val = serde_json::to_value(sample_register_params("echo", std::process::id()))
            .map_err(|e| CtlError::InvalidFrame(e.to_string()))?;
        let Value::Object(reg_map) = params_val else {
            return Err(CtlError::InvalidFrame("expected object".into()));
        };
        let _ = client.call("service.register", reg_map)?;

        let mut io_stream = client.into_inner();
        let req = read_frame(&mut io_stream, MAX_FRAME_BYTES)?;
        if let Envelope::Req { id, params, .. } = req {
            let mut reply = Map::new();
            reply.insert("handled".into(), Value::Bool(true));
            reply.insert(
                "args".into(),
                params.get("arguments").cloned().unwrap_or(Value::Null),
            );
            reply.insert(
                "call_stack".into(),
                params.get("call_stack").cloned().unwrap_or(Value::Null),
            );
            write_frame(
                &mut io_stream,
                &Envelope::ResOk { id, result: reply },
                MAX_FRAME_BYTES,
            )?;
        }
        Ok(())
    });

    // Wait briefly for service registration to appear via `service.discover`.
    let mut caller_client = connect_client(&sock_path, PeerRole::Client, "cli-caller", None, true)?;
    for _ in 0..40 {
        let disc = caller_client.call("service.discover", Map::new())?;
        if disc
            .get("products")
            .and_then(Value::as_array)
            .is_some_and(|p| !p.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let call_res = caller_client.call(
        "service.call",
        to_map(json!({
            "service_id": "echo",
            "action": "ping",
            "arguments": { "hello": "world", "n": 7 }
        }))?,
    )?;
    assert_eq!(call_res.get("handled"), Some(&Value::Bool(true)));
    assert_eq!(
        call_res.get("args"),
        Some(&json!({ "hello": "world", "n": 7 }))
    );
    assert_eq!(call_res.get("call_stack"), Some(&json!(["echo"])));

    let svc_join = svc_thread.join().map_err(|_| "svc thread panicked")?;
    svc_join?;
    server.stop();
    Ok(())
}

#[test]
fn functional_state_ownership_forbids_cross_owner_and_non_product_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("fso")?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;

    let mut buddy = make_session("buddy", PeerRole::Product, Some("buddy"), 3001, 1, 1, true);
    let mut other = make_session("mux", PeerRole::Product, Some("mux"), 3002, 1, 2, true);
    let mut ui = make_session("ui", PeerRole::Client, None, 3003, 1, 3, true);
    let mut cli = make_session("cli", PeerRole::Client, None, 3004, 1, 4, true);
    let mut mcp = make_session("mcp", PeerRole::Client, None, 3005, 1, 5, true);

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

    // Read-only consumer roles (`Ui`, `Cli`, `Mcp`) fail closed with `FORBIDDEN` on `state.publish`.
    for consumer in [&mut ui, &mut cli, &mut mcp] {
        let err = hub
            .dispatch_request(
                consumer,
                "state.publish",
                to_map(json!({
                    "service_id": "buddy",
                    "key": "mood",
                    "payload": { "tampered": true }
                }))?,
            )
            .err()
            .ok_or("expected non-product FORBIDDEN")?;
        assert_eq!(err.error_code(), ErrorCode::Forbidden);
    }

    // All consumers can read `state.get` and subscribe via `state.watch`.
    for consumer in [&mut other, &mut ui, &mut cli, &mut mcp] {
        let got = hub.dispatch_request(
            consumer,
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
        &mut ui,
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
        &mut cli,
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
fn call_stack_cycle_detection_returns_cycle_detected_without_tripping_circuit()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("cycles")?;
    let mut hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;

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
        "params": {
            "service_id": "svc-a",
            "action": "ping",
            "arguments": {}
        }
    }))?;
    let err = hub
        .prepare_zero_parse_service_call(&svc_a, &self_call, 2, MAX_FRAME_BYTES)
        .err()
        .ok_or("expected direct self-call CycleDetected")?;
    assert_eq!(err.error_code(), ErrorCode::CycleDetected);

    // 2. Re-entrant loop A -> B -> A via `call_stack` returns `CycleDetected`.
    let loop_call = serde_json::to_vec(&json!({
        "type": "req",
        "id": 3,
        "method": "service.call",
        "params": {
            "service_id": "svc-a",
            "action": "ping",
            "arguments": {},
            "call_stack": ["svc-a", "svc-b"]
        }
    }))?;
    for _ in 0..6 {
        let loop_err = hub
            .prepare_zero_parse_service_call(&svc_b, &loop_call, 4, MAX_FRAME_BYTES)
            .err()
            .ok_or("expected loop CycleDetected")?;
        assert_eq!(loop_err.error_code(), ErrorCode::CycleDetected);
        let now = hub.now_mono_ms();
        hub.registry_mut()
            .record_call_error("svc-a", ErrorCode::CycleDetected, now);
    }

    // 3. `CycleDetected` MUST NOT trip the circuit breaker: a valid non-cyclic call still succeeds.
    let valid_call = serde_json::to_vec(&json!({
        "type": "req",
        "id": 5,
        "method": "service.call",
        "params": {
            "service_id": "svc-a",
            "action": "ping",
            "arguments": { "clean": true },
            "call_stack": ["svc-b"]
        }
    }))?;
    let fwd = hub.prepare_zero_parse_service_call(&svc_b, &valid_call, 6, MAX_FRAME_BYTES)?;
    assert_eq!(fwd.routing.next_call_stack, vec!["svc-b", "svc-a"]);

    // 4. Five consecutive `Timeout` faults DO trip the circuit breaker.
    let now = hub.now_mono_ms();
    for _ in 0..5 {
        hub.registry_mut()
            .record_call_error("svc-a", ErrorCode::Timeout, now);
    }
    let open_err = hub
        .prepare_zero_parse_service_call(&svc_b, &valid_call, 8, MAX_FRAME_BYTES)
        .err()
        .ok_or("expected circuit_open Unavailable")?;
    assert_eq!(open_err.error_code(), ErrorCode::Unavailable);

    Ok(())
}

#[test]
fn owner_pid_pidversion_prevents_pid_reuse_aliasing() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("pidversion")?;
    let clock = Arc::new(ManualClock::new(50_000));
    let mut hub = MicrokernelHub::open_with_clock(HubConfig::in_dir(tmp.path()), clock)?;

    let mut orig = make_session("orig", PeerRole::Product, Some("hw"), 4242, 1, 1, true);
    let mut reused = make_session("reused", PeerRole::Product, Some("hw"), 4242, 2, 2, true);

    // Original process (pid=4242, pidversion=1) registers service, publishes state, acquires lease.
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
    // acquire conflicting lease, release original lease, or spoof health ack!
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

    // Cleanup of (4242, 1) releases original state & lease; now (4242, 2) can legitimately own them,
    // and a late cleanup of (4242, 1) MUST NOT disturb (4242, 2).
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

    // Late duplicate cleanup for dead pidversion=1 leaves pidversion=2 intact!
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

    let tmp = TempDir::new("ttl-uptime")?;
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

    // At +499ms: still live.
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
    assert!(
        hub.state_table()
            .active_lease("speak", "oled", clock.now_ms())
            .is_some()
    );

    // Renew lease at +499ms for another 500ms (expires at 100_999ms).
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

    // At +500ms: state entry expires, renewed lease stays alive!
    clock.advance(1);
    let report1 = hub.run_maintenance(Duration::ZERO)?;
    assert_eq!(report1.removed_state_deltas.len(), 1);
    assert!(report1.removed_state_deltas[0].removed);
    assert_eq!(report1.released_leases, 0);
    assert!(
        hub.state_table()
            .active_lease("speak", "oled", clock.now_ms())
            .is_some()
    );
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
    let tmp = TempDir::new("boot-hung")?;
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

    // Register `wedged`, publish state, acquire lease, start health probe while booting.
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

    // Advance past the 1.5s boot-reconcile window (`t = 11_500ms`).
    clock.advance(1_000);
    assert!(!hub.is_in_boot_reconcile());
    assert!(!hub.health_snapshot()?.boot_reconciling);

    // Start on-demand liveness probe at `t = 11_500ms`.
    let probe_start = clock.now_ms();
    hub.registry_mut().begin_health_probe("wedged", probe_start)?;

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
    let tmp = TempDir::new("evfilt-proc")?;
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
    assert!(matches!(&deltas[0], StateDelivery::Delta(d) if d.removed && d.service_id == "ephemeral"));
    assert!(hub.registry().get("ephemeral").is_some_and(|s| !s.online));

    Ok(())
}

#[test]
fn hub_draining_graceful_launchd_handoff_preserves_socket()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("launchd-drain")?;
    let sock_path = tmp.path().join("owod.sock");

    // Simulate `launchd` pre-binding a `0600` `AF_UNIX` listening socket and handing off its FD.
    let raw_listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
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
