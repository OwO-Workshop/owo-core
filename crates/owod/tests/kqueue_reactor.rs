//! TDD verification suite for ticket #130:
//! - Single-threaded persistent `kqueue` reactor (`EVFILT_READ` + `EVFILT_USER` + `EVFILT_TIMER`)
//!   with 0.0% idle CPU / zero spurious wakeups when idle.
//! - Multi-client concurrent multiplexing (`> 16` peers) with fragmented partial reads and
//!   bounded thread count (no thread-per-peer scaling).
//! - Bounded 4-thread worker pool offloading blocking `service.component.rescan`, `log.query`,
//!   and SQLite `config.*` RPCs without starving fast reactor RPCs.
//! - Prompt deadline (`PendingForward`, TTL, `2s` hung probe) and `EVFILT_PROC` child-exit wakeups
//!   without periodic polling, plus clean `drain_and_stop()` wakeup and thread join.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    connect_verified, encode_frame, read_frame, write_frame, AbilityManifest, ClientIdentity,
    CtlClient, Envelope, ErrorCode, EventSpec, HelloParams, HubDrainingReason, PeerAuthPolicy,
    PeerRole, RegisterParams, StateWatchParams, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, FEATURE_STREAM_CREDIT, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub, SessionContext};
use owod::registry::OwnerIdentity;
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/owo-kq-{}-{tag}-{n}", std::process::id()));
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

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(m) => Ok(m),
        other => Err(format!("expected JSON object, got {other:?}").into()),
    }
}

fn make_hello(role: PeerRole, name: &str, service_id: Option<&str>) -> HelloParams {
    HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role,
        client: ClientIdentity {
            service_id: service_id.map(str::to_owned),
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: name.to_owned(),
        },
        capabilities: vec!["state".into(), "events".into(), "config.set".into()],
        features: vec![
            FEATURE_SCM_RIGHTS.into(),
            FEATURE_INBAND_STREAMS.into(),
            FEATURE_STREAM_CREDIT.into(),
            FEATURE_RPC_CANCEL.into(),
        ],
        required_features: Vec::new(),
    }
}

fn connect_client(
    sock: &Path,
    role: PeerRole,
    name: &str,
    service_id: Option<&str>,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let mut client =
        CtlClient::connect_with_policy(sock, Duration::from_secs(3), &PeerAuthPolicy::default())?;
    let _ = client.handshake(&make_hello(role, name, service_id))?;
    Ok(client)
}

fn register_service(client: &mut CtlClient<UnixStream>, service_id: &str) -> TestResult {
    let mut abilities = AbilityManifest::default();
    abilities.events.push(EventSpec {
        topic: format!("{service_id}.tick"),
        description: "Test event".to_owned(),
        payload_schema: None,
        extra: Map::new(),
    });
    let params = RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["state.publish".into(), "events.emit".into()],
        abilities,
        extra: Map::new(),
    };
    let _ = client.call("service.register", to_map(serde_json::to_value(params)?)?)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn current_process_thread_count() -> Result<usize, Box<dyn std::error::Error>> {
    let output = Command::new("/bin/ps")
        .args(["-M", "-p", &std::process::id().to_string()])
        .output()?;
    if !output.status.success() {
        return Err(format!("ps -M failed with status {}", output.status).into());
    }
    let stdout = String::from_utf8(output.stdout)?;
    Ok(stdout.lines().count().saturating_sub(1))
}

#[test]
fn idle_zero_polling_wakeups_and_prompt_shutdown() -> TestResult {
    let tmp = TempDir::new("idle")?;
    let sock = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock, hub)?;
    assert_eq!(server.worker_pool_size(), 4);

    // Allow reactor thread to enter its first idle kevent() sleep.
    thread::sleep(Duration::from_millis(30));
    let w0 = server.reactor_wakeup_count();
    thread::sleep(Duration::from_millis(500));
    let w1 = server.reactor_wakeup_count();
    assert_eq!(
        w1, w0,
        "idle HubServer with 0 peers must perform 0 kevent wakeups over 500ms (got {} -> {})",
        w0, w1
    );

    // Connect idle subscribed peers (state.watch + events.subscribe + log.subscribe) and prove
    // zero periodic polling wakeups while connected peers remain silent.
    let mut sub1 = connect_client(&sock, PeerRole::Client, "idle-sub-1", None)?;
    let _ = sub1.call(
        "state.watch",
        to_map(serde_json::to_value(StateWatchParams {
            service_id: None,
            key: None,
            host_id: None,
            hub_epoch: None,
            since_seq: None,
        })?)?,
    )?;
    let _ = sub1.call("events.subscribe", to_map(json!({ "topics": ["hw.*"] }))?)?;
    let _ = sub1.call("log.subscribe", Map::new())?;

    let _sub2 = connect_client(&sock, PeerRole::Client, "idle-sub-2", None)?;

    thread::sleep(Duration::from_millis(30));
    let w2 = server.reactor_wakeup_count();
    thread::sleep(Duration::from_millis(500));
    let w3 = server.reactor_wakeup_count();
    assert_eq!(
        w3, w2,
        "idle HubServer with connected subscribed peers must perform 0 kevent wakeups over 500ms (got {} -> {})",
        w2, w3
    );

    // Verify drain_and_stop wakes kevent immediately via EVFILT_USER and delivers hub.draining.
    let mut sub1_io = sub1.into_inner();
    sub1_io.set_read_timeout(Some(Duration::from_secs(2)))?;
    let stop_started = Instant::now();
    let _ = server.drain_and_stop("2.0.0".to_owned(), HubDrainingReason::Shutdown, 2_000, 250)?;
    assert!(
        stop_started.elapsed() < Duration::from_millis(500),
        "drain_and_stop should wake reactor promptly via EVFILT_USER (took {:?})",
        stop_started.elapsed()
    );
    let drain_frame = read_frame(&mut sub1_io, MAX_FRAME_BYTES)?;
    assert!(
        matches!(drain_frame, Envelope::Notify { ref method, .. } if method == "hub.draining"),
        "expected hub.draining Notify on graceful stop, got {drain_frame:?}"
    );
    Ok(())
}

#[test]
fn multiplexes_many_concurrent_peers_with_bounded_threads_and_fragmented_reads() -> TestResult {
    let tmp = TempDir::new("mux")?;
    let sock = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?;
    let mut server = HubServer::bind(&sock, hub)?;
    assert_eq!(server.worker_pool_size(), 4);

    // Let the fixed reactor + 4 workers + log-writer finish spawning before sampling baseline.
    thread::sleep(Duration::from_millis(30));
    #[cfg(target_os = "macos")]
    let baseline_threads = current_process_thread_count()?;

    // Connect 20 concurrent peers (> 16): 2 product services + 18 client peers.
    let mut svc1 = connect_client(&sock, PeerRole::Product, "svc-1", Some("alpha"))?;
    register_service(&mut svc1, "alpha")?;
    let mut svc2 = connect_client(&sock, PeerRole::Product, "svc-2", Some("beta"))?;
    register_service(&mut svc2, "beta")?;

    let mut clients = Vec::with_capacity(18);
    for i in 0..18 {
        let mut c = connect_client(&sock, PeerRole::Client, &format!("cli-{i}"), None)?;
        if i % 3 == 0 {
            let _ = c.call(
                "state.watch",
                to_map(serde_json::to_value(StateWatchParams {
                    service_id: Some("alpha".into()),
                    key: None,
                    host_id: None,
                    hub_epoch: None,
                    since_seq: None,
                })?)?,
            )?;
        } else if i % 3 == 1 {
            let _ = c.call("log.subscribe", Map::new())?;
        }
        clients.push(c);
    }

    #[cfg(target_os = "macos")]
    {
        let loaded_threads = current_process_thread_count()?;
        // No thread-per-peer: 20 connected peers must NOT spawn 20 OS threads.
        assert!(
            loaded_threads <= baseline_threads.saturating_add(4),
            "thread count must stay bounded (baseline={baseline_threads}, with 20 peers={loaded_threads})"
        );
    }

    // Fragmented partial reads: send a hello + ping byte-by-byte / split across header & body.
    let (mut frag_stream, _peer) = connect_verified(&sock, Duration::from_secs(3))?;
    frag_stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let hello_env = Envelope::Req {
        id: 1,
        method: "hello".to_owned(),
        params: to_map(serde_json::to_value(make_hello(
            PeerRole::Client,
            "frag-peer",
            None,
        ))?)?,
    };
    let hello_bytes = encode_frame(&hello_env, MAX_FRAME_BYTES)?;
    // Split 4-byte length header as 2 + 2 bytes, then body in small chunks.
    frag_stream.write_all(&hello_bytes[..2])?;
    frag_stream.flush()?;
    thread::sleep(Duration::from_millis(5));
    frag_stream.write_all(&hello_bytes[2..4])?;
    frag_stream.flush()?;
    thread::sleep(Duration::from_millis(5));
    for chunk in hello_bytes[4..].chunks(17) {
        frag_stream.write_all(chunk)?;
        frag_stream.flush()?;
    }
    let hello_reply = read_frame(&mut frag_stream, MAX_FRAME_BYTES)?;
    assert!(
        matches!(hello_reply, Envelope::ResOk { id: 1, .. }),
        "expected ResOk for fragmented hello, got {hello_reply:?}"
    );

    // Send a fragmented Ping + pipelined service.health request in tiny chunks.
    let ping_bytes = encode_frame(&Envelope::Ping { ts_ms: 777 }, MAX_FRAME_BYTES)?;
    let health_bytes = encode_frame(
        &Envelope::Req {
            id: 3,
            method: "service.health".to_owned(),
            params: Map::new(),
        },
        MAX_FRAME_BYTES,
    )?;
    let mut combined = Vec::with_capacity(ping_bytes.len() + health_bytes.len());
    combined.extend_from_slice(&ping_bytes);
    combined.extend_from_slice(&health_bytes);
    for chunk in combined.chunks(3) {
        frag_stream.write_all(chunk)?;
        frag_stream.flush()?;
    }
    assert_eq!(
        read_frame(&mut frag_stream, MAX_FRAME_BYTES)?,
        Envelope::Pong { ts_ms: 777 }
    );
    assert!(matches!(
        read_frame(&mut frag_stream, MAX_FRAME_BYTES)?,
        Envelope::ResOk { id: 3, .. }
    ));

    // Publish state from `alpha` and verify all `state.watch` subscribers receive `state.delta`.
    let _ = svc1.call(
        "state.publish",
        to_map(json!({
            "service_id": "alpha",
            "key": "status",
            "payload": { "ok": true }
        }))?,
    )?;
    for (idx, c) in clients.into_iter().enumerate() {
        let mut s = c.into_inner();
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        if idx % 3 == 0 {
            let frame = read_frame(&mut s, MAX_FRAME_BYTES)?;
            assert!(
                matches!(frame, Envelope::Notify { ref method, .. } if method == "state.delta"),
                "client {idx} expected state.delta, got {frame:?}"
            );
        } else {
            write_frame(
                &mut s,
                &Envelope::Ping { ts_ms: idx as u64 },
                MAX_FRAME_BYTES,
            )?;
            let frame = read_frame(&mut s, MAX_FRAME_BYTES)?;
            assert_eq!(frame, Envelope::Pong { ts_ms: idx as u64 });
        }
    }

    server.stop();
    Ok(())
}

#[test]
fn worker_pool_offloads_blocking_rpcs_without_stalling_reactor() -> TestResult {
    let tmp = TempDir::new("workers")?;
    let cfg = HubConfig::in_dir(tmp.path());
    let comp_dir = cfg.component_dirs[0].clone();
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let manifest_path = comp_dir.join("alpha.json");
    fs::write(
        &manifest_path,
        r#"{"service_id":"alpha","display_name":"Alpha","version":"2.0.0"}"#,
    )?;
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;

    let sock = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock, hub)?;
    assert_eq!(server.worker_pool_size(), 4);

    // Emit some logs and watch config.changed events.
    let mut sub = connect_client(&sock, PeerRole::Client, "cfg-sub", None)?;
    let _ = sub.call(
        "events.subscribe",
        to_map(json!({ "topics": ["config.changed"] }))?,
    )?;
    let mut sub_io = sub.into_inner();
    sub_io.set_read_timeout(Some(Duration::from_secs(3)))?;

    let mut prod = connect_client(&sock, PeerRole::Product, "fast-prod", Some("fast"))?;
    register_service(&mut prod, "fast")?;
    for i in 0..10 {
        let _ = prod.call(
            "log.emit",
            to_map(json!({
                "service": "fast",
                "kind": "event",
                "message": format!("reactor-worker-probe-{i}"),
                "payload": { "i": i }
            }))?,
        )?;
    }

    let before_workers = server.worker_completed_count();

    // Launch 4 concurrent blocking worker RPCs (rescan, log.query, config.set, config.get)
    // while concurrently hammering fast reactor RPCs (ping + state.publish).
    let sock_a = sock.clone();
    let t_rescan = thread::spawn(move || -> Result<(), String> {
        let mut c = connect_client(&sock_a, PeerRole::Client, "w-rescan", None)
            .map_err(|e| e.to_string())?;
        let res = c
            .call("service.component.rescan", Map::new())
            .map_err(|e| e.to_string())?;
        let comps = res
            .get("components")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing components array".to_owned())?;
        if !comps
            .iter()
            .any(|v| v.get("service_id").and_then(Value::as_str) == Some("alpha"))
        {
            return Err(format!("expected alpha component, got {comps:?}"));
        }
        Ok(())
    });

    let sock_b = sock.clone();
    let t_log = thread::spawn(move || -> Result<(), String> {
        let mut c =
            connect_client(&sock_b, PeerRole::Client, "w-log", None).map_err(|e| e.to_string())?;
        let res = c
            .call(
                "log.query",
                to_map(json!({ "fts_query": "probe" })).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        let recs = res
            .get("records")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing records array".to_owned())?;
        if recs.is_empty() {
            return Err("expected matching log.query records".to_owned());
        }
        Ok(())
    });

    let sock_c = sock.clone();
    let t_cfg = thread::spawn(move || -> Result<(), String> {
        let mut c =
            connect_client(&sock_c, PeerRole::Client, "w-cfg", None).map_err(|e| e.to_string())?;
        let _ = c
            .call(
                "config.set",
                to_map(json!({
                    "entries": [
                        { "key": "global.theme", "value": "monochrome-dark" }
                    ]
                }))
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        let got = c
            .call(
                "config.get",
                to_map(json!({ "key": "global.theme" })).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        if got.get("value").and_then(Value::as_str) != Some("monochrome-dark") {
            return Err(format!("unexpected config.get result: {got:?}"));
        }
        Ok(())
    });

    // Concurrently execute fast reactor RPCs (state.publish + ping) on the reactor thread.
    let fast_start = Instant::now();
    for i in 0..20 {
        let _ = prod.call(
            "state.publish",
            to_map(json!({
                "service_id": "fast",
                "key": "counter",
                "payload": { "n": i }
            }))?,
        )?;
    }
    assert!(
        fast_start.elapsed() < Duration::from_secs(2),
        "fast reactor state.publish burst stalled: {:?}",
        fast_start.elapsed()
    );

    t_rescan
        .join()
        .map_err(|_| "rescan thread panicked")?
        .map_err(|e| format!("rescan failed: {e}"))?;
    t_log
        .join()
        .map_err(|_| "log.query thread panicked")?
        .map_err(|e| format!("log.query failed: {e}"))?;
    t_cfg
        .join()
        .map_err(|_| "config thread panicked")?
        .map_err(|e| format!("config failed: {e}"))?;

    let after_workers = server.worker_completed_count();
    assert!(
        after_workers >= before_workers + 4,
        "expected >= 4 blocking RPCs executed on 4-thread worker pool (before={before_workers}, after={after_workers})"
    );

    // Config mutation on worker pool must still fan out `config.changed` event via reactor!
    let ev_frame = read_frame(&mut sub_io, MAX_FRAME_BYTES)?;
    assert!(
        matches!(ev_frame, Envelope::Notify { ref method, ref params, .. }
            if method == "event.emit"
                && params.get("topic").and_then(Value::as_str) == Some("config.changed")),
        "expected config.changed event fanout after worker config.set, got {ev_frame:?}"
    );

    server.stop();
    Ok(())
}

#[test]
fn deadlines_and_evfilt_proc_wake_reactor_without_polling() -> TestResult {
    let tmp = TempDir::new("deadlines")?;
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    cfg.hung_eviction_ms = 180;
    let sock = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock, hub)?;

    // 1. State TTL expiry fires automatically via reactor EVFILT_TIMER without polling.
    let mut watcher = connect_client(&sock, PeerRole::Client, "ttl-watch", None)?;
    let _ = watcher.call(
        "state.watch",
        to_map(serde_json::to_value(StateWatchParams {
            service_id: Some("silent".into()),
            key: None,
            host_id: None,
            hub_epoch: None,
            since_seq: None,
        })?)?,
    )?;
    let mut watcher_io = watcher.into_inner();
    watcher_io.set_read_timeout(Some(Duration::from_secs(2)))?;

    let mut silent = connect_client(&sock, PeerRole::Product, "silent-svc", Some("silent"))?;
    register_service(&mut silent, "silent")?;
    let _ = silent.call(
        "state.publish",
        to_map(json!({
            "service_id": "silent",
            "key": "ephemeral",
            "payload": { "v": 1 },
            "ttl_ms": 120
        }))?,
    )?;
    // Initial publish delta
    let initial = read_frame(&mut watcher_io, MAX_FRAME_BYTES)?;
    assert!(matches!(initial, Envelope::Notify { ref method, .. } if method == "state.delta"));
    // Automatic TTL expiry removal delta
    let expired = read_frame(&mut watcher_io, MAX_FRAME_BYTES)?;
    assert!(
        matches!(expired, Envelope::Notify { ref method, ref params, .. }
            if method == "state.delta" && params.get("removed") == Some(&Value::Bool(true))),
        "expected automatic TTL state removal delta from EVFILT_TIMER, got {expired:?}"
    );

    // 2. Forwarded service.call timeout arms 2s (configured 180ms) health probe Ping and evicts hung service!
    let mut silent_io = silent.into_inner();
    silent_io.set_read_timeout(Some(Duration::from_secs(2)))?;

    let mut caller = connect_client(&sock, PeerRole::Client, "timeout-caller", None)?;
    let call_err = caller
        .call(
            "service.call",
            to_map(json!({
                "service_id": "silent",
                "action": "echo",
                "arguments": {},
                "timeout_ms": 120
            }))?,
        )
        .err()
        .ok_or("expected service.call to time out")?;
    assert_eq!(call_err.error_code(), ErrorCode::Timeout);

    // Silent service should have received the forwarded Req and then the on-demand health probe Ping!
    let f1 = read_frame(&mut silent_io, MAX_FRAME_BYTES)?;
    assert!(matches!(f1, Envelope::Req { ref method, .. } if method == "service.call"));
    let f2 = read_frame(&mut silent_io, MAX_FRAME_BYTES)?;
    assert!(
        matches!(f2, Envelope::Ping { .. }),
        "expected on-demand health probe Ping after call timeout, got {f2:?}"
    );

    // Do NOT reply Pong -> hung_eviction_ms (180ms) must fire via EVFILT_TIMER and mark `silent` offline.
    thread::sleep(Duration::from_millis(320));
    let health = caller.call("service.health", Map::new())?;
    let services = health
        .get("services")
        .and_then(Value::as_array)
        .ok_or("missing services array")?;
    let silent_rec = services
        .iter()
        .find(|s| s.get("service_id").and_then(Value::as_str) == Some("silent"))
        .ok_or("missing silent service record")?;
    assert_eq!(
        silent_rec.get("online"),
        Some(&Value::Bool(false)),
        "hung service must be evicted automatically by EVFILT_TIMER: {silent_rec:?}"
    );

    // 3. Real child process exit wakes reactor immediately via EVFILT_PROC (no periodic polling).
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let child_pid = i32::try_from(child.id())?;
        let child_owner = OwnerIdentity::new(child_pid, 1);
        let mut child_ctx = SessionContext {
            session_id: "ses_child_proc_test".to_owned(),
            client_id: "cli_child_proc_test".to_owned(),
            subscriber_id: 99_999,
            role: PeerRole::Product,
            service_id: Some("childsvc".to_owned()),
            owner: child_owner,
            direct_local_socket: true,
            negotiated_features: Vec::new(),
            peer_code_signing: None,
            protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: None,
        };
        {
            let hub_handle = server.hub_handle().ok_or("hub handle missing")?;
            let mut guard = hub_handle
                .lock()
                .map_err(|_| "hub lock poisoned in proc test")?;
            let reg = RegisterParams {
                service_id: "childsvc".to_owned(),
                version: "2.0.0".to_owned(),
                pid: child.id(),
                host_id: None,
                capabilities: Vec::new(),
                abilities: AbilityManifest::default(),
                extra: Map::new(),
            };
            let _ = guard.dispatch_request(
                &mut child_ctx,
                "service.register",
                to_map(serde_json::to_value(reg)?)?,
            )?;
        }

        // Reactor is now completely idle (no timers armed). Kill child -> EVFILT_PROC wakes kqueue!
        drop(child.stdin.take());
        let _ = child.wait()?;

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut evicted = false;
        while Instant::now() < deadline {
            let health = caller.call("service.health", Map::new())?;
            let online = health
                .get("services")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|s| s.get("service_id").and_then(Value::as_str) == Some("childsvc"))
                })
                .and_then(|s| s.get("online"))
                .and_then(Value::as_bool);
            if online == Some(false) {
                evicted = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            evicted,
            "exited child process must wake kqueue via EVFILT_PROC and evict service without polling"
        );
    }

    server.stop();
    Ok(())
}

#[test]
fn buddy_final_response_survives_a_failed_concurrent_hub_write() -> TestResult {
    enum Reply {
        Accepted,
        Rejected,
        Partial,
        Missing,
    }
    use Reply::{Accepted, Missing, Partial, Rejected};
    for reply in [Accepted, Rejected, Partial, Missing] {
        let dir = TempDir::new("final")?;
        let sock = dir.path().join("owod.sock");
        let mut server =
            HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(dir.path()))?)?;
        let mut service = connect_client(&sock, PeerRole::Product, "final-service", Some("buddy"))?;
        service.call("state.watch", Map::new())?;
        register_service(&mut service, "buddy")?;
        let mut service = service.into_inner();
        let mut caller =
            connect_client(&sock, PeerRole::Client, "final-caller", None)?.into_inner();
        write_frame(
            &mut caller,
            &Envelope::Req {
                id: 101,
                method: "service.call".into(),
                params: to_map(json!({"service_id":"buddy","action":"config_sync",
                "arguments":{"display.biome":"slate-dark","buddy.enabled":false},"timeout_ms":2000}))?,
            },
            MAX_FRAME_BYTES,
        )?;
        let Envelope::Req { id, .. } = read_frame(&mut service, MAX_FRAME_BYTES)? else {
            return Err("missing forwarded request".into());
        };

        // Buddy watches all state, including its own minigame publishes.
        // Hold the hub lock until close to force state.delta delivery to
        // fail before the reactor processes the final config_sync response.
        let hub = server.hub_handle().ok_or("hub handle missing")?;
        let guard = hub.lock().map_err(|_| "hub lock")?;
        write_frame(
            &mut service,
            &Envelope::Notify {
                method: "state.publish".into(),
                seq: None,
                ts_ms: None,
                params: to_map(
                    json!({"service_id":"buddy","key":"ambient","payload":{"jumping":true}}),
                )?,
            },
            MAX_FRAME_BYTES,
        )?;
        let ack = encode_frame(
            &Envelope::ResOk {
                id,
                result: to_map(json!({"boring_exit_requested":true}))?,
            },
            MAX_FRAME_BYTES,
        )?;
        match reply {
            Accepted => {
                service.write_all(&ack)?;
                service.write_all(&ack)?; // only the first reply can satisfy the call
            }
            Rejected => write_frame(
                &mut service,
                &Envelope::ResErr {
                    id,
                    error: owo_ctl::ErrorObject::new(ErrorCode::InvalidParams, "bad config"),
                },
                MAX_FRAME_BYTES,
            )?,
            Partial => service.write_all(&ack[..ack.len() - 1])?,
            Missing => {}
        }
        drop(service);
        drop(guard);

        let response = read_frame(&mut caller, MAX_FRAME_BYTES)?;
        if matches!(reply, Accepted) {
            assert!(
                matches!(&response, Envelope::ResOk { id: 101, result }
                if result.get("boring_exit_requested") == Some(&Value::Bool(true))),
                "{response:?}"
            );
        } else {
            let expected = if matches!(reply, Rejected) {
                ErrorCode::InvalidParams
            } else {
                ErrorCode::Unavailable
            };
            assert!(
                matches!(&response, Envelope::ResErr { id: 101, error }
                if error.code == expected),
                "{response:?}"
            );
        }
        write_frame(&mut caller, &Envelope::Ping { ts_ms: 42 }, MAX_FRAME_BYTES)?;
        assert!(matches!(
            read_frame(&mut caller, MAX_FRAME_BYTES)?,
            Envelope::Pong { ts_ms: 42 }
        ));
        server.stop();
    }
    Ok(())
}
