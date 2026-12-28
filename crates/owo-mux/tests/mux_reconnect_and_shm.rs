//! Integration tests for `#308` (Mux offline start, `owod` restart reconnect, `SessionControl`,
//! `PtySessionList` error retry, `box_wake`) and `#318` (Buddy SHM attach, `buddy.enabled` gating,
//! forced failure `last_shm_error` surfacing, and `stream.close` 32-stream quota leak fix).

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_buddyd::{run_owod_service_loop as run_buddy_loop, BuddyService, BuddyServiceConfig};
use owo_ctl::{
    read_frame, recv_stream_fd, wait_ready, write_frame, AbilityManifest, ClientIdentity, Clock,
    CommandSpec, CtlClient, Envelope, ErrorCode, ErrorObject, HelloParams, InjectBatchParams,
    InjectEvent, PeerRole, PollInterest, RegisterParams, Reversibility, RiskTier, StreamFdKind,
    UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, PROTOCOL_NAME, PROTOCOL_VERSION,
};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::{
    run_owod_mux_loop, run_owod_mux_reconnecting_loop, HubConnectionState, MuxRuntime,
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn connect_admin(
    sock: &Path,
    id: &str,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let mut client = CtlClient::connect(sock, Duration::from_secs(3))?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id().max(1),
            instance_id: id.to_owned(),
        },
        capabilities: vec!["config.set".into(), "service.call".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    Ok(client)
}

fn call_service(
    client: &mut CtlClient<UnixStream>,
    service_id: &str,
    action: &str,
    arguments: Value,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let params = Map::from_iter([
        ("service_id".into(), Value::String(service_id.to_owned())),
        ("action".into(), Value::String(action.to_owned())),
        ("arguments".into(), arguments),
    ]);
    Ok(client.call("service.call", params)?)
}

fn wait_for_service(
    client: &mut CtlClient<UnixStream>,
    service_id: &str,
    timeout: Duration,
) -> TestResult {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(health) = client.call("service.health", Map::new()) {
            let online = health
                .get("services")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|s| {
                        s.get("service_id").and_then(Value::as_str) == Some(service_id)
                            && s.get("online").and_then(Value::as_bool) == Some(true)
                    })
                });
            if online {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(format!("timed out waiting for service '{service_id}'").into())
}

fn visible_screen_text(
    rt: &Arc<Mutex<MuxRuntime<SceneRasterTarget, UptimeClock, MockAudioBackend>>>,
) -> String {
    rt.lock().map_or_else(
        |_| String::new(),
        |mut g| {
            let _ = g.poll_active_terminal();
            g.shell()
                .terminal()
                .with_vt(|vt| {
                    let rows = usize::from(vt.rows());
                    let mut out = Vec::with_capacity(rows);
                    for r in 0..rows {
                        let mut line = String::new();
                        vt.visit_visible_row(r, &mut |view| line.push(view.ch));
                        out.push(line);
                    }
                    out
                })
                .join("\n")
        },
    )
}

#[test]
fn ticket_308_mux_starts_offline_and_recovers_after_owod_restart_within_10s() -> TestResult {
    let tmp = make_temp_dir("owo-308-reconnect")?;
    let hub_dir = tmp.join("hub");
    let ptyd_dir = tmp.join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    let sock_path = tmp.join("owod.sock");

    let mut rt_val = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
        rt_val.shell_mut().palette_registry_mut(),
    )?;
    let rt = Arc::new(Mutex::new(rt_val));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_thread = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&rt);
        let stop_c = Arc::clone(&mux_stop);
        thread::spawn(move || run_owod_mux_reconnecting_loop(&sock, rt_c, stop_c))
    };

    // 1. Offline boot: owod.sock does not exist yet -> Mux stays in Reconnecting with Offline SessionControl.
    let offline_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < offline_deadline {
        if rt
            .lock()
            .is_ok_and(|g| g.hub_connection_state() == HubConnectionState::Reconnecting)
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    {
        let mut g = rt.lock().map_err(|_| "rt lock")?;
        assert_eq!(g.hub_connection_state(), HubConnectionState::Reconnecting);
        assert!(!g.is_session_control_connected());
        assert!(g.request_session_switch("sess-a").is_err());
    }

    // 2. Start temp owod + real owo-ptyd, create two PTY sessions, verify Mux connects and attaches.
    let mut server1 = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let mut ptyd1 = PtydDaemon::start(
        sock_path.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    let mut admin1 = connect_admin(&sock_path, "admin-308-1")?;
    wait_for_service(&mut admin1, "ptyd", Duration::from_secs(4))?;
    wait_for_service(&mut admin1, "mux", Duration::from_secs(5))?;

    let _ = call_service(
        &mut admin1,
        "ptyd",
        "session_create",
        json!({ "session_id": "sess-a", "title": "alpha", "program": "/bin/sh", "cols": 80, "rows": 24 }),
    )?;
    let _ = call_service(
        &mut admin1,
        "ptyd",
        "session_create",
        json!({ "session_id": "sess-b", "title": "beta", "program": "/bin/sh", "cols": 80, "rows": 24 }),
    )?;
    if let Ok(mut g) = rt.lock() {
        g.trigger_live_refresh();
    }

    let hydrate_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < hydrate_deadline {
        let ready = rt.lock().is_ok_and(|g| {
            g.hub_connection_state() == HubConnectionState::Connected
                && g.is_session_control_connected()
                && g.shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == "sess-a")
                && g.shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == "sess-b")
        });
        if ready {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = call_service(
        &mut admin1,
        "mux",
        "session_select",
        json!({ "session_id": "sess-a" }),
    )?;
    let attach_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < attach_deadline {
        if rt.lock().is_ok_and(|g| {
            g.shell().left_rail().active_session_id() == "sess-a"
                && g.shell().terminal().is_attached()
        }) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    {
        let mut g = rt.lock().map_err(|_| "rt lock")?;
        let _ = g.write_active_terminal(b"echo BEFORE_OWOD_RESTART_MARKER\n")?;
    }
    let before_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < before_deadline
        && !visible_screen_text(&rt).contains("BEFORE_OWOD_RESTART_MARKER")
    {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        visible_screen_text(&rt).contains("BEFORE_OWOD_RESTART_MARKER"),
        "expected initial shell output before owod restart"
    );

    // 3. Kill owod! Mux MUST detect disconnect, drop dead SessionControl, and enter Reconnecting.
    drop(admin1);
    server1.stop();
    let _ = fs::remove_file(&sock_path);

    let disconn_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < disconn_deadline {
        if rt.lock().is_ok_and(|g| {
            !g.is_session_control_connected()
                && g.hub_connection_state() == HubConnectionState::Reconnecting
        }) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    {
        let mut g = rt.lock().map_err(|_| "rt lock")?;
        assert!(!g.is_session_control_connected());
        assert_eq!(g.hub_connection_state(), HubConnectionState::Reconnecting);
        assert!(g.request_session_switch("sess-b").is_err());
    }

    // 4. Restart owod on the same socket path with NO Mux restart!
    let restart_t0 = Instant::now();
    let mut server2 = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let mut admin2 = connect_admin(&sock_path, "admin-308-2")?;
    wait_for_service(&mut admin2, "mux", Duration::from_secs(8))?;
    wait_for_service(&mut admin2, "ptyd", Duration::from_secs(8))?;

    // Verify Mux re-registered, rebuilt SessionControl, and session switch works through
    // the rebuilt `SessionControl` client worker -> `owod` -> `mux.session_select`.
    let sc_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < sc_deadline {
        if rt.lock().is_ok_and(|g| g.is_session_control_connected()) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    {
        let mut g = rt.lock().map_err(|_| "rt lock")?;
        g.request_session_switch("sess-b")
            .map_err(|e| format!("expected rebuilt SessionControl switch to succeed: {e}"))?;
    }
    let attach_b_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < attach_b_deadline {
        if rt.lock().is_ok_and(|g| {
            g.shell().left_rail().active_session_id() == "sess-b"
                && g.shell().terminal().is_attached()
        }) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        rt.lock()
            .map_err(|_| "rt lock")?
            .shell()
            .left_rail()
            .active_session_id(),
        "sess-b",
        "rebuilt SessionControl must switch active session to sess-b via owod"
    );
    {
        let mut g = rt.lock().map_err(|_| "rt lock")?;
        assert!(g.is_session_control_connected());
        assert_eq!(g.hub_connection_state(), HubConnectionState::Connected);
        let _ = g.write_active_terminal(b"echo AFTER_OWOD_RESTART_OK\n")?;
    }
    let after_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < after_deadline
        && !visible_screen_text(&rt).contains("AFTER_OWOD_RESTART_OK")
    {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        visible_screen_text(&rt).contains("AFTER_OWOD_RESTART_OK"),
        "expected PTY send/output on sess-b after owod restart"
    );

    // Switch back to sess-a and confirm scrollback from before owod restart is intact.
    let _ = call_service(
        &mut admin2,
        "mux",
        "session_select",
        json!({ "session_id": "sess-a" }),
    )?;
    let sb_res = call_service(
        &mut admin2,
        "ptyd",
        "session_scrollback",
        json!({ "session_id": "sess-a" }),
    )?;
    let sb_text = sb_res
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        sb_text.contains("BEFORE_OWOD_RESTART_MARKER")
            || visible_screen_text(&rt).contains("BEFORE_OWOD_RESTART_MARKER"),
        "expected sess-a scrollback preserved after owod restart; sb={sb_text:?}"
    );
    assert!(
        restart_t0.elapsed() < Duration::from_secs(10),
        "full reconnect + switch + send + scrollback must finish within 10s (took {:?})",
        restart_t0.elapsed()
    );

    mux_stop.store(true, Ordering::Release);
    let _ = mux_thread.join();
    ptyd1.stop();
    drop(admin2);
    server2.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_318_buddy_shm_attaches_in_fun_respects_buddy_enabled_and_surfaces_forced_failure(
) -> TestResult {
    let tmp = make_temp_dir("owo-318-shm")?;
    let hub_dir = tmp.join("hub");
    let buddy_dir = tmp.join("buddy");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&buddy_dir)?;
    let sock_path = tmp.join("owod.sock");

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let mut admin = connect_admin(&sock_path, "admin-318")?;
    let _ = admin.call(
        "config.set",
        Map::from_iter([(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]),
        )]),
    )?;

    let stop = Arc::new(AtomicBool::new(false));
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(UptimeClock::new());
    let (buddy_svc, _) = BuddyService::new_manual(BuddyServiceConfig::new(buddy_dir), clock)?;
    let buddy_arc = Arc::new(Mutex::new(buddy_svc));
    let buddy_thread = {
        let sock = sock_path.clone();
        let svc = Arc::clone(&buddy_arc);
        let st = Arc::clone(&stop);
        thread::spawn(move || {
            let _ = run_buddy_loop(&sock, svc, st);
        })
    };
    wait_for_service(&mut admin, "buddy", Duration::from_secs(4))?;

    let mut rt_val = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
        rt_val.shell_mut().palette_registry_mut(),
    )?;
    let rt = Arc::new(Mutex::new(rt_val));
    let mux_thread = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&rt);
        let st = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_reconnecting_loop(&sock, rt_c, st))
    };
    wait_for_service(&mut admin, "mux", Duration::from_secs(4))?;

    // 1. Fun mode + buddy.enabled = true => shm_attached: true & last_shm_error: null.
    let attach_deadline = Instant::now() + Duration::from_secs(4);
    let mut attached_status = Map::new();
    while Instant::now() < attach_deadline {
        let st = call_service(&mut admin, "mux", "status", json!({}))?;
        if st.get("shm_attached").and_then(Value::as_bool) == Some(true) {
            attached_status = st;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        attached_status.get("shm_attached").and_then(Value::as_bool),
        Some(true),
        "expected shm_attached: true in Fun mode, got {attached_status:?}"
    );
    assert_eq!(attached_status.get("last_shm_error"), Some(&Value::Null));

    // 2. Disable buddy.enabled => Mux detaches SHM and does NOT re-attach while disabled.
    let _ = admin.call(
        "config.set",
        Map::from_iter([(
            "entries".into(),
            json!([{ "key": "buddy.enabled", "value": false }]),
        )]),
    )?;
    let detach_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < detach_deadline {
        let st = call_service(&mut admin, "mux", "status", json!({}))?;
        if st.get("shm_attached").and_then(Value::as_bool) == Some(false) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    thread::sleep(Duration::from_millis(200));
    let disabled_st = call_service(&mut admin, "mux", "status", json!({}))?;
    assert_eq!(
        disabled_st.get("shm_attached").and_then(Value::as_bool),
        Some(false),
        "buddy.enabled=false must stay detached without retrying SHM"
    );

    stop.store(true, Ordering::Release);
    let _ = mux_thread.join();
    let _ = buddy_thread.join();
    drop(admin);
    server.stop();

    // 3. Forced SHM failure: Fun mode with no buddy service registered -> stream.open rejected,
    //    error is logged AND surfaced in `mux.status.last_shm_error`.
    let fail_dir = tmp.join("hub-fail");
    fs::create_dir_all(&fail_dir)?;
    let fail_sock = tmp.join("owod-fail.sock");
    let mut fail_server = HubServer::bind(
        &fail_sock,
        MicrokernelHub::open(HubConfig::in_dir(&fail_dir))?,
    )?;
    let mut fail_admin = connect_admin(&fail_sock, "admin-318-fail")?;
    let _ = fail_admin.call(
        "config.set",
        Map::from_iter([(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]),
        )]),
    )?;
    let mut fail_rt_val = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
        fail_rt_val.shell_mut().palette_registry_mut(),
    )?;
    let fail_rt = Arc::new(Mutex::new(fail_rt_val));
    let fail_stop = Arc::new(AtomicBool::new(false));
    let fail_mux = {
        let sock = fail_sock.clone();
        let rt_c = Arc::clone(&fail_rt);
        let st = Arc::clone(&fail_stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, st))
    };
    wait_for_service(&mut fail_admin, "mux", Duration::from_secs(4))?;

    let err_deadline = Instant::now() + Duration::from_secs(4);
    let mut last_err_seen: Option<String> = None;
    while Instant::now() < err_deadline {
        let st = call_service(&mut fail_admin, "mux", "status", json!({}))?;
        if let Some(msg) = st.get("last_shm_error").and_then(Value::as_str) {
            if !msg.is_empty() {
                last_err_seen = Some(msg.to_owned());
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let err_msg = last_err_seen.ok_or("expected non-empty last_shm_error on forced SHM failure")?;
    assert!(
        err_msg.contains("stream.open"),
        "expected contextual stream.open error in last_shm_error, got '{err_msg}'"
    );

    fail_stop.store(true, Ordering::Release);
    let _ = fail_mux.join();
    drop(fail_admin);
    fail_server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_318_stream_close_frees_owod_quota_beyond_32_streams_and_session_list_error_retries(
) -> TestResult {
    let tmp = make_temp_dir("owo-318-quota")?;
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let sock_path = tmp.join("owod.sock");

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;

    let stream_opens = Arc::new(AtomicUsize::new(0));
    let stream_closes = Arc::new(AtomicUsize::new(0));
    let session_list_calls = Arc::new(AtomicUsize::new(0));
    let session_create_calls = Arc::new(AtomicUsize::new(0));
    let box_wake_calls = Arc::new(AtomicUsize::new(0));
    let ptyd_stop = Arc::new(AtomicBool::new(false));
    let ptyd_ready = Arc::new(AtomicBool::new(false));

    let ptyd_thread = {
        let sock = sock_path.clone();
        let opens = Arc::clone(&stream_opens);
        let closes = Arc::clone(&stream_closes);
        let lists = Arc::clone(&session_list_calls);
        let creates = Arc::clone(&session_create_calls);
        let wakes = Arc::clone(&box_wake_calls);
        let stop = Arc::clone(&ptyd_stop);
        let ready = Arc::clone(&ptyd_ready);
        thread::spawn(move || -> Result<(), String> {
            let mut client =
                CtlClient::connect(&sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
            let _ = client
                .handshake(&HelloParams {
                    protocol: PROTOCOL_NAME.to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    min_protocol_version: PROTOCOL_VERSION,
                    spec_version: None,
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    role: PeerRole::Product,
                    client: ClientIdentity {
                        service_id: Some("ptyd".into()),
                        version: "2.0.0".into(),
                        pid: std::process::id(),
                        instance_id: "mock-ptyd-318".into(),
                    },
                    capabilities: vec!["state".into(), "streams".into()],
                    features: vec![FEATURE_SCM_RIGHTS.into()],
                    required_features: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
            let mut empty_obj = Map::new();
            empty_obj.insert("type".into(), Value::String("object".into()));
            let mk_cmd = |name: &str| CommandSpec {
                name: format!("ptyd.{name}"),
                description: name.into(),
                input_schema: empty_obj.clone(),
                output_schema: empty_obj.clone(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: None,
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            };
            let reg = RegisterParams {
                service_id: "ptyd".into(),
                version: "2.0.0".into(),
                pid: std::process::id(),
                host_id: None,
                capabilities: vec!["state".into(), "streams".into()],
                abilities: AbilityManifest {
                    commands: vec![
                        mk_cmd("session_list"),
                        mk_cmd("folder_list"),
                        mk_cmd("box_status"),
                        mk_cmd("box_wake"),
                        mk_cmd("session_create"),
                        mk_cmd("preset"),
                    ],
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                extra: Map::new(),
            };
            let reg_map = serde_json::to_value(&reg)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;
            let st_params = Map::from_iter([
                ("service_id".into(), json!("ptyd")),
                ("key".into(), json!("boxes")),
                ("payload".into(), json!({ "boxes": [] })),
            ]);
            let _ = client
                .call("state.publish", st_params)
                .map_err(|e| e.to_string())?;
            ready.store(true, Ordering::Release);

            let mut stream = client.into_inner();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let raw_fd = stream.as_raw_fd();
            let mut held: Vec<UnixStream> = Vec::new();
            while !stop.load(Ordering::Acquire) {
                match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(20)) {
                    Ok(r) if r.readable || r.hangup => {}
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let env = match read_frame(&mut stream, MAX_FRAME_BYTES) {
                    Ok(e) => e,
                    Err(_) => break,
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Notify { method, .. } if method == "stream.open" => {
                        let mut tag = [0u8; 4];
                        if let Ok((_, fd)) = recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Socket)
                        {
                            opens.fetch_add(1, Ordering::SeqCst);
                            held.push(UnixStream::from(fd));
                            if held.len() > 8 {
                                let _ = held.remove(0);
                            }
                        }
                    }
                    Envelope::Notify { method, .. } if method == "stream.close" => {
                        closes.fetch_add(1, Ordering::SeqCst);
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let action = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        match action {
                            "session_list" => {
                                let attempt = lists.fetch_add(1, Ordering::SeqCst);
                                if attempt == 0 {
                                    // First session_list fails: Mux MUST retry, NOT spawn orphan zsh!
                                    let _ = write_frame(
                                        &mut stream,
                                        &Envelope::ResErr {
                                            id,
                                            error: ErrorObject::new(
                                                ErrorCode::Unavailable,
                                                "transient ptyd busy",
                                            ),
                                        },
                                        MAX_FRAME_BYTES,
                                    );
                                } else {
                                    let res = json!({
                                        "sessions": [{
                                            "live": true,
                                            "link_state": "connected",
                                            "session": {
                                                "session_id": "live-existing",
                                                "title": "existing-shell"
                                            }
                                        }]
                                    })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default();
                                    let _ = write_frame(
                                        &mut stream,
                                        &Envelope::ResOk { id, result: res },
                                        MAX_FRAME_BYTES,
                                    );
                                }
                            }
                            "session_create" => {
                                creates.fetch_add(1, Ordering::SeqCst);
                                let _ = write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: Map::new(),
                                    },
                                    MAX_FRAME_BYTES,
                                );
                            }
                            "box_wake" => {
                                wakes.fetch_add(1, Ordering::SeqCst);
                                let res = json!({ "boxes": [] })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default();
                                let _ = write_frame(
                                    &mut stream,
                                    &Envelope::ResOk { id, result: res },
                                    MAX_FRAME_BYTES,
                                );
                            }
                            "preset" => {
                                let res = json!({ "presets": [] })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default();
                                let _ = write_frame(
                                    &mut stream,
                                    &Envelope::ResOk { id, result: res },
                                    MAX_FRAME_BYTES,
                                );
                            }
                            _ => {
                                let _ = write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: Map::new(),
                                    },
                                    MAX_FRAME_BYTES,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !ptyd_ready.load(Ordering::Acquire) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(ptyd_ready.load(Ordering::Acquire));

    let mut rt_val = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
        rt_val.shell_mut().palette_registry_mut(),
    )?;
    let rt = Arc::new(Mutex::new(rt_val));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_thread = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&rt);
        let st = Arc::clone(&mux_stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, st))
    };

    // 1. Wait for retry after first session_list failure -> hydrates "live-existing" with ZERO orphan session_create!
    let list_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < list_deadline && stream_opens.load(Ordering::SeqCst) < 1 {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        stream_opens.load(Ordering::SeqCst) >= 1,
        "expected Mux to retry session_list and attach live-existing"
    );
    assert_eq!(
        session_create_calls.load(Ordering::SeqCst),
        0,
        "PtySessionList error MUST NOT spawn an orphan zsh"
    );

    // 2. Trigger macOS wake -> ptyd.box_wake RPC.
    if let Ok(mut g) = rt.lock() {
        g.request_box_wake();
    }
    let wake_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wake_deadline && box_wake_calls.load(Ordering::SeqCst) < 1 {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        box_wake_calls.load(Ordering::SeqCst) >= 1,
        "expected request_box_wake() to dispatch ptyd.box_wake"
    );

    // 3. Detach and re-open the PTY stream 36 more times (total >= 37 > MAX_OPEN_STREAMS_PER_PEER = 32).
    //    Each detach/replacement MUST emit `stream.close` so owod's 32-stream quota is never exhausted!
    for target_open in 2..=37usize {
        // Wait until attached before detaching so each cycle opens and closes a real owod stream slot.
        let att_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < att_deadline {
            if rt.lock().is_ok_and(|g| g.shell().terminal().is_attached()) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if let Ok(mut g) = rt.lock() {
            g.shell_mut().terminal_mut().detach_stream();
        }
        let step_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < step_deadline && stream_opens.load(Ordering::SeqCst) < target_open {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            stream_opens.load(Ordering::SeqCst) >= target_open,
            "stream #{target_open} failed to open (opens={}, closes={}) — 32-stream quota leaked!",
            stream_opens.load(Ordering::SeqCst),
            stream_closes.load(Ordering::SeqCst)
        );
    }
    assert!(
        stream_closes.load(Ordering::SeqCst) >= 35,
        "expected >= 35 stream.close notifications freeing owod quota, got {}",
        stream_closes.load(Ordering::SeqCst)
    );

    mux_stop.store(true, Ordering::Release);
    ptyd_stop.store(true, Ordering::Release);
    let _ = mux_thread.join();
    let _ = ptyd_thread.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_370_cold_boot_detached_local_1_recovers_and_close_all_stays_zero() -> TestResult {
    let tmp = make_temp_dir("o370a")?;
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let sock_path = tmp.join("owod.sock");

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let ptyd_service = PtydService::open(PtydConfig::in_dir(&tmp.join("ptyd")))?;
    let mut ptyd_daemon = PtydDaemon::start(sock_path.clone(), ptyd_service)?;
    let ptyd_deadline = Instant::now() + Duration::from_secs(5);
    while !ptyd_daemon.is_connected() && Instant::now() < ptyd_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(ptyd_daemon.is_connected(), "ptyd must connect to hub");

    let mut admin = connect_admin(&sock_path, "owo-370-admin")?;
    let call_ptyd = |client: &mut CtlClient<UnixStream>,
                     action: &str,
                     args: Value|
     -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        let mut p = Map::new();
        p.insert("service_id".into(), json!("ptyd"));
        p.insert("action".into(), json!(action));
        p.insert("arguments".into(), args);
        Ok(client.call("service.call", p)?)
    };

    // Seed ptyd.db with a detached (live: false) "local-1" row simulating a daemon restart/reboot.
    let _ = call_ptyd(
        &mut admin,
        "session_create",
        json!({
            "session_id": "local-1",
            "title": "stale-before-reboot",
            "spawn_pty": false
        }),
    )?;
    let before = call_ptyd(&mut admin, "session_list", json!({}))?;
    assert!(
        owo_mux::live_data::map_ptyd_sessions(&before, "mac").is_empty(),
        "seeded detached local-1 must report 0 live sessions before Mux boots"
    );

    let mut rt_val = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
        rt_val.shell_mut().palette_registry_mut(),
    )?;
    let rt = Arc::new(Mutex::new(rt_val));
    let stop = Arc::new(AtomicBool::new(false));
    let mux_loop = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&rt);
        let stop_c = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, stop_c))
    };

    // 1. Cold boot MUST auto-create a fresh non-conflicting session and attach a live PTY.
    let attach_deadline = Instant::now() + Duration::from_secs(6);
    let mut active_sid = String::new();
    while Instant::now() < attach_deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().terminal().is_attached() && guard.live_pty_session_id().is_some() {
                active_sid = guard.shell().left_rail().active_session_id().to_owned();
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !active_sid.is_empty() && active_sid != "local-1",
        "cold boot must allocate a fresh live session avoiding detached local-1"
    );

    // 2. External close-all AFTER initial bootstrap MUST still stay cleanly at 0 live sessions,
    //    and a successful 0-session refresh must clear any stale transient ptyd error.
    if let Ok(mut guard) = rt.lock() {
        guard.set_last_ptyd_error(Some("UNAVAILABLE: transient error".to_owned()));
    }
    let _ = call_ptyd(
        &mut admin,
        "session_close",
        json!({ "session_id": active_sid }),
    )?;
    let empty_deadline = Instant::now() + Duration::from_secs(5);
    let mut emptied = false;
    while Instant::now() < empty_deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().left_rail().sessions().is_empty()
                && guard.shell().left_rail().active_session_id().is_empty()
                && !guard.shell().terminal().is_attached()
                && guard.live_pty_session_id().is_none()
            {
                emptied = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        emptied,
        "external close-all must empty left_rail and detach terminal"
    );
    thread::sleep(Duration::from_millis(400));
    let after = call_ptyd(&mut admin, "session_list", json!({}))?;
    assert!(
        owo_mux::live_data::map_ptyd_sessions(&after, "mac").is_empty(),
        "Mux must not respawn zsh after external close-all"
    );
    if let Ok(mut guard) = rt.lock() {
        let (scene, _) = guard.shell_mut().build_scene(1200, 800, 1.0, 0)?;
        let welcome = scene
            .texts
            .iter()
            .find(|t| t.id == "term_welcome_line")
            .map(|t| t.text.as_str());
        assert_eq!(
            welcome,
            Some("$ no active session (press Cmd+N for a new shell)"),
            "0-session state after external close-all must show clear empty-session hint"
        );
    }

    stop.store(true, Ordering::Release);
    let _ = mux_loop.join();
    ptyd_daemon.stop();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_370_cleared_active_session_bootstraps_and_conflict_retries_without_id() -> TestResult {
    let tmp = make_temp_dir("o370b")?;
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let sock_path = tmp.join("owod.sock");

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;

    let create_session_ids: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let opened_streams: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ptyd_stop = Arc::new(AtomicBool::new(false));
    let ptyd_ready = Arc::new(AtomicBool::new(false));

    let ptyd_thread = {
        let sock = sock_path.clone();
        let create_sids = Arc::clone(&create_session_ids);
        let opens = Arc::clone(&opened_streams);
        let stop = Arc::clone(&ptyd_stop);
        let ready = Arc::clone(&ptyd_ready);
        thread::spawn(move || -> Result<(), String> {
            let mut client =
                CtlClient::connect(&sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
            let _ = client
                .handshake(&HelloParams {
                    protocol: PROTOCOL_NAME.to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    min_protocol_version: PROTOCOL_VERSION,
                    spec_version: None,
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    role: PeerRole::Product,
                    client: ClientIdentity {
                        service_id: Some("ptyd".into()),
                        version: "2.0.0".into(),
                        pid: std::process::id(),
                        instance_id: "mock-ptyd-370".into(),
                    },
                    capabilities: vec!["state".into(), "streams".into()],
                    features: vec![FEATURE_SCM_RIGHTS.into()],
                    required_features: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
            let mut empty_obj = Map::new();
            empty_obj.insert("type".into(), Value::String("object".into()));
            let mk_cmd = |name: &str| CommandSpec {
                name: format!("ptyd.{name}"),
                description: name.into(),
                input_schema: empty_obj.clone(),
                output_schema: empty_obj.clone(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: None,
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            };
            let reg = RegisterParams {
                service_id: "ptyd".into(),
                version: "2.0.0".into(),
                pid: std::process::id(),
                host_id: None,
                capabilities: vec!["state".into(), "streams".into()],
                abilities: AbilityManifest {
                    commands: vec![
                        mk_cmd("session_list"),
                        mk_cmd("folder_list"),
                        mk_cmd("box_status"),
                        mk_cmd("session_create"),
                        mk_cmd("preset"),
                    ],
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                extra: Map::new(),
            };
            let reg_map = serde_json::to_value(&reg)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;
            let st_params = Map::from_iter([
                ("service_id".into(), json!("ptyd")),
                ("key".into(), json!("overview")),
                ("payload".into(), json!({ "sessions": 0 })),
            ]);
            let _ = client
                .call("state.publish", st_params)
                .map_err(|e| e.to_string())?;
            ready.store(true, Ordering::Release);

            let mut stream = client.into_inner();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let raw_fd = stream.as_raw_fd();
            let mut held: Vec<UnixStream> = Vec::new();
            let mut live_ids: Vec<String> = Vec::new();
            let mut allocated = 0usize;
            while !stop.load(Ordering::Acquire) {
                match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(20)) {
                    Ok(r) if r.readable || r.hangup => {}
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let env = match read_frame(&mut stream, MAX_FRAME_BYTES) {
                    Ok(e) => e,
                    Err(_) => break,
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Notify { method, params, .. } if method == "stream.open" => {
                        let mut tag = [0u8; 4];
                        if let Ok((_, fd)) = recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Socket)
                        {
                            if let Some(topic) = params.get("topic").and_then(Value::as_str) {
                                if let Ok(mut g) = opens.lock() {
                                    g.push(topic.to_owned());
                                }
                            }
                            held.push(UnixStream::from(fd));
                        }
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let action = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        match action {
                            "session_list" => {
                                let mut sessions = vec![json!({
                                    "live": false,
                                    "link_state": "disconnected",
                                    "session": { "session_id": "local-1", "title": "dead" }
                                })];
                                for sid in &live_ids {
                                    sessions.push(json!({
                                        "live": true,
                                        "link_state": "connected",
                                        "session": { "session_id": sid, "title": "zsh" }
                                    }));
                                }
                                let res = json!({ "sessions": sessions })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default();
                                let _ = write_frame(
                                    &mut stream,
                                    &Envelope::ResOk { id, result: res },
                                    MAX_FRAME_BYTES,
                                );
                            }
                            "session_create" => {
                                let req_sid = params
                                    .get("arguments")
                                    .and_then(|a| a.get("session_id"))
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned);
                                if let Ok(mut g) = create_sids.lock() {
                                    g.push(req_sid.clone());
                                }
                                // Reject any explicit session_id with CONFLICT to exercise
                                // retry-without-id recovery.
                                if let Some(conflicting) = req_sid {
                                    let _ = write_frame(
                                        &mut stream,
                                        &Envelope::ResErr {
                                            id,
                                            error: ErrorObject::new(
                                                ErrorCode::Conflict,
                                                format!("session '{conflicting}' already exists"),
                                            ),
                                        },
                                        MAX_FRAME_BYTES,
                                    );
                                } else {
                                    allocated += 1;
                                    let sid = format!("sess-alloc-{allocated}");
                                    live_ids.push(sid.clone());
                                    let res = json!({
                                        "live": true,
                                        "link_state": "connected",
                                        "session": { "session_id": sid, "title": "zsh" }
                                    })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default();
                                    let _ = write_frame(
                                        &mut stream,
                                        &Envelope::ResOk { id, result: res },
                                        MAX_FRAME_BYTES,
                                    );
                                }
                            }
                            "preset" => {
                                let res = json!({ "presets": [] })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default();
                                let _ = write_frame(
                                    &mut stream,
                                    &Envelope::ResOk { id, result: res },
                                    MAX_FRAME_BYTES,
                                );
                            }
                            _ => {
                                let _ = write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: Map::new(),
                                    },
                                    MAX_FRAME_BYTES,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !ptyd_ready.load(Ordering::Acquire) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(ptyd_ready.load(Ordering::Acquire));

    let mut rt_raw = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    // Pre-clear active_session_id to "" via all-detached session_list to verify cold boot
    // never deadlocks on empty active_ui_id.
    let detached = json!({
        "sessions": [{
            "live": false,
            "session": { "session_id": "local-1", "title": "dead" }
        }]
    });
    assert!(!rt_raw.apply_live_ptyd_sessions(detached.as_object().ok_or("detached obj")?));
    assert!(rt_raw.shell().left_rail().active_session_id().is_empty());

    let rt = Arc::new(Mutex::new(rt_raw));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_thread = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&rt);
        let st = Arc::clone(&mux_stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, st))
    };

    // 1. Cold boot from empty active_session_id auto-creates with session_id=None and attaches.
    let boot_deadline = Instant::now() + Duration::from_secs(6);
    let mut booted = false;
    while Instant::now() < boot_deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().terminal().is_attached()
                && guard.live_pty_session_id() == Some("sess-alloc-1")
            {
                booted = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        booted,
        "cold boot with cleared active_session_id must auto-bootstrap sess-alloc-1"
    );

    // 2. Explicit Cmd+N sends an explicit session_id -> mock rejects with CONFLICT -> Mux retries
    //    once with session_id=None and attaches sess-alloc-2 without looping.
    {
        let mut guard = rt.lock().map_err(|_| "rt poisoned")?;
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "n".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 350 },
            ],
            extra: Map::new(),
        })?;
    }
    let recover_deadline = Instant::now() + Duration::from_secs(6);
    let mut recovered = false;
    while Instant::now() < recover_deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().terminal().is_attached()
                && guard.live_pty_session_id() == Some("sess-alloc-2")
            {
                recovered = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        recovered,
        "explicit session_create CONFLICT must retry with session_id=None and attach sess-alloc-2"
    );

    thread::sleep(Duration::from_millis(200));
    let recorded_sids = create_session_ids
        .lock()
        .map_err(|_| "sids poisoned")?
        .clone();
    assert_eq!(
        recorded_sids.len(),
        3,
        "expected exactly 3 session_create calls (boot None, explicit conflicted Some, retry None)"
    );
    assert_eq!(
        recorded_sids[0], None,
        "auto-bootstrap must send session_id=None"
    );
    assert!(
        recorded_sids[1].is_some(),
        "explicit Cmd+N initially sends its UI session_id"
    );
    assert_eq!(
        recorded_sids[2], None,
        "CONFLICT recovery retry must omit session_id"
    );
    assert!(
        rt.lock()
            .map_err(|_| "rt poisoned")?
            .last_ptyd_error()
            .is_none(),
        "last_ptyd_error must clear after CONFLICT recovery attaches"
    );

    mux_stop.store(true, Ordering::Release);
    ptyd_stop.store(true, Ordering::Release);
    let _ = mux_thread.join();
    let _ = ptyd_thread.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_370_empty_terminal_placeholder_reflects_hub_ptyd_and_error_status() -> TestResult {
    let tmp = make_temp_dir("o370c")?;
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());

    let welcome_line = |rt: &mut MuxRuntime<SceneRasterTarget, UptimeClock, MockAudioBackend>| -> Result<String, Box<dyn std::error::Error>> {
        let (scene, _) = rt.shell_mut().build_scene(1200, 800, 1.0, 0)?;
        let line = scene
            .texts
            .iter()
            .find(|t| t.id == "term_welcome_line")
            .ok_or("missing term_welcome_line")?
            .text
            .clone();
        Ok(line)
    };

    // 1. Disconnected owod hub.
    let h_disconnected = rt.shell().terminal_overlay_fingerprint();
    assert_eq!(
        welcome_line(&mut rt)?,
        "$ owod disconnected - reconnecting (run `owo daemon status`)..."
    );

    // 2. Hub connected, ptyd service not yet advertised.
    rt.set_hub_connected();
    let h_no_ptyd = rt.shell().terminal_overlay_fingerprint();
    assert_ne!(h_no_ptyd, h_disconnected);
    assert_eq!(welcome_line(&mut rt)?, "$ waiting for owo-ptyd service...");

    // 3. ptyd service online, waiting for shell output.
    let health = json!({
        "services": [{
            "service_id": "ptyd",
            "online": true
        }]
    });
    let _ = rt.apply_service_health(health.as_object().ok_or("health obj")?, true);
    let h_waiting_shell = rt.shell().terminal_overlay_fingerprint();
    assert_ne!(h_waiting_shell, h_no_ptyd);
    assert_eq!(welcome_line(&mut rt)?, "$ waiting for owo-ptyd shell...");

    // 4. ptyd bootstrap/attach error is surfaced concisely (collapsing whitespace/newlines).
    rt.set_last_ptyd_error(Some(
        "CONFLICT:\n  session 'local-1'   already exists".to_owned(),
    ));
    let h_ptyd_err = rt.shell().terminal_overlay_fingerprint();
    assert_ne!(h_ptyd_err, h_waiting_shell);
    assert_eq!(
        welcome_line(&mut rt)?,
        "$ owo-ptyd error: CONFLICT: session 'local-1' already exists (retrying...)"
    );

    // 5. Error cleared + 0 active sessions shows explicit empty-session hint.
    rt.set_last_ptyd_error(None);
    let empty_list = json!({ "sessions": [] });
    assert!(!rt.apply_live_ptyd_sessions(empty_list.as_object().ok_or("empty list")?));
    let h_no_session = rt.shell().terminal_overlay_fingerprint();
    assert_ne!(h_no_session, h_ptyd_err);
    assert_eq!(
        welcome_line(&mut rt)?,
        "$ no active session (press Cmd+N for a new shell)"
    );

    // 6. Hub disconnect overrides empty-session hint and clears ptyd_available.
    rt.set_hub_reconnecting("Reconnecting to OwO…");
    assert_eq!(
        welcome_line(&mut rt)?,
        "$ owod disconnected - reconnecting (run `owo daemon status`)..."
    );

    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}
