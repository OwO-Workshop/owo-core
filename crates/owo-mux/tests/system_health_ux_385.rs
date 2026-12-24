//! Regression tests for OwO-Workshop/owo-core#385:
//! - Unified tab-less `⌘M` System Health & Versions + macOS Permissions UX (`680px` width,
//!   vertical body scroll, `[Update Now]`, `[Restart]`, `[Request]`/`[Open Settings]`)
//! - `top_bar_brand_dot` attention tint (`TOP_BAR_ITEM_COUNT == 3`) & Settings `owod.system_health`
//!   card + `[Open Monitor (⌘M)]`
//! - Fun-mode Catch-22 fix (`service.component.list` buddy detection + `service.start("buddy")`)
//! - Generic Settings `config.set` (plugin `settings_meta` + `display.audio`) & `config.undo`
//! - `ptyd` restart storm fix (`ptyd_seen`/`pty_list_checked` reset + `stream.close` backoff)
//! - `pending_box_wake` retention while `ptyd_seen == false`
//! - `speak.*` hard-mute scoping to `speak.status`/`speak.state` + `SpeakStatus::Transcribing`

use std::error::Error;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    read_frame, recv_stream_fd, wait_ready, write_frame, AbilityManifest, ClientIdentity,
    CommandSpec, CtlClient, Envelope, HelloParams, InjectBatchParams, InjectEvent, PeerAuthPolicy,
    PeerRole, PollInterest, RegisterParams, Reversibility, RiskTier, StreamFdKind,
    FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::monitor_wire::{FleetAttention, MonitorAction};
use owo_mux::render_target::MetalOffscreenTarget;
use owo_mux::right_panel::SpeakStatus;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_mux::top_bar::TOP_BAR_ITEM_COUNT;
use owo_mux::MonitorOverlay;
use owod::hub::{
    ComponentLauncher, HubConfig, HubServer, LaunchFailure, LaunchOutcome, MicrokernelHub,
};
use owod::registry::ComponentLaunchSpec;
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TestResult<Self> {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "owo-mux-385-{tag}-{}-{n}",
            std::process::id()
        ));
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RecordingLauncher {
    started: Arc<Mutex<Vec<String>>>,
}

impl ComponentLauncher for RecordingLauncher {
    fn start_component(
        &self,
        service_id: &str,
        _spec: &ComponentLaunchSpec,
        _socket_path: Option<&std::path::Path>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        if let Ok(mut guard) = self.started.lock() {
            guard.push(service_id.to_owned());
        }
        Ok(LaunchOutcome {
            method: "test_recorder".to_owned(),
            pid: Some(std::process::id()),
            detail: Some("recorded".to_owned()),
        })
    }

    fn stop_component(
        &self,
        _service_id: &str,
        _spec: Option<&ComponentLaunchSpec>,
        _pid: Option<i32>,
    ) -> Result<String, LaunchFailure> {
        Ok("stopped".to_owned())
    }
}

fn connect_client(sock: &std::path::Path, id: &str) -> TestResult<CtlClient<std::os::unix::net::UnixStream>> {
    let mut c = CtlClient::connect_with_policy(sock, Duration::from_secs(3), &PeerAuthPolicy::default())?;
    let _ = c.handshake(&HelloParams {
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
            instance_id: id.to_owned(),
        },
        capabilities: vec!["commands".into(), "state".into(), "config.set".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;
    Ok(c)
}

#[test]
fn cmd_m_system_health_versions_permissions_scroll_brand_tint_and_settings_card() -> TestResult {
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(10_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;

    let comp_val = json!({
        "components": [
            { "service_id": "buddy", "display_name": "OwO Buddy", "version": "2.0.0", "state": "stopped" },
            { "service_id": "speak", "display_name": "OwO Speak", "version": "2.0.0", "state": "running" },
            { "service_id": "macros", "display_name": "OwO Macros", "version": "2.0.0", "state": "stopped" },
            { "service_id": "updater", "display_name": "OwO Updater", "version": "2.0.0", "state": "running" }
        ]
    });
    let comp_map = comp_val.as_object().ok_or("comp_val object")?;
    let _ = rt.apply_component_list(comp_map);
    assert!(
        !rt.shell().live_plugin_slots().iter().any(|s| s.service_id == "buddy"),
        "buddy stays excluded from third-party session picker slots"
    );

    // 2. Service health + updater:status (version skew on speak) + <svc>:permissions.
    let health_val = json!({
        "version": "2.0.0",
        "build_commit": "aaaa111",
        "services": [
            { "service_id": "ptyd", "online": true, "version": "2.0.0", "build_commit": "aaaa111" },
            { "service_id": "auth", "online": true, "version": "2.0.0", "build_commit": "aaaa111" },
            { "service_id": "hw", "online": true, "version": "2.0.0", "build_commit": "aaaa111" },
            { "service_id": "speak", "online": true, "version": "2.0.0", "build_commit": "old0000" },
            { "service_id": "macros", "online": false, "version": "2.0.0" },
            { "service_id": "updater", "online": true, "version": "2.0.0", "build_commit": "aaaa111" }
        ]
    });
    let _ = rt.apply_service_health(health_val.as_object().ok_or("health object")?, true);

    let updater_val = json!({
        "cutting-edge": true,
        "running": false,
        "installed_commits": {
            "core": "aaaa111",
            "speak": "new9999",
            "macros": "86fef76"
        }
    });
    rt.apply_state_delta(Some("updater"), "status", false, updater_val.as_object());

    let speak_perms = json!({
        "schema_version": 1,
        "permissions": [
            { "id": "microphone", "label": "Microphone", "required": true, "status": "denied", "settings_url": "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone", "requires_restart": false }
        ]
    });
    rt.apply_state_delta(Some("speak"), "permissions", false, speak_perms.as_object());

    let hw_perms = json!({
        "schema_version": 1,
        "permissions": [
            { "id": "input_monitoring", "label": "Input Monitoring", "required": true, "status": "not_determined", "settings_url": "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent", "requires_restart": false }
        ]
    });
    rt.apply_state_delta(Some("hw"), "permissions", false, hw_perms.as_object());

    // Top bar preserves strictly 3 items and tints brand dot Critical (denied required perm).
    assert_eq!(rt.shell().top_bar().items().len(), TOP_BAR_ITEM_COUNT);
    assert_eq!(rt.shell().top_bar().system_attention, FleetAttention::Critical);
    assert_eq!(rt.shell().monitor_wire().snapshot().mismatch_count(), 1);
    assert_eq!(
        rt.shell()
            .monitor_wire()
            .snapshot()
            .permissions_needing_action_count(),
        2
    );

    // Settings `owod.system_health` card shows live summary and opens ⌘M on click.
    rt.shell_mut().settings_mut().is_open = true;
    rt.shell_mut().settings_mut().select_category("owod");
    let health_entry = rt
        .shell()
        .settings()
        .entries()
        .iter()
        .find(|e| e.key == "owod.system_health")
        .ok_or("missing owod.system_health entry")?;
    let health_str = health_entry.display_value();
    assert!(health_str.contains("version skew"), "summary={health_str}");
    assert!(health_str.contains("perm action"), "summary={health_str}");

    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("settings_open_monitor".into()),
                meta: false,
        }],
        extra: Map::new(),
    })?;
    assert!(!rt.shell().settings().is_open);
    assert_eq!(rt.shell().monitor_wire().mode(), MonitorOverlay::Monitor);
    assert!(!rt.shell().monitor_wire().has_tab_bar());

    // Render on compact 1280x620 viewport so vertical scrolling activates cleanly.
    let (scene, rects) = rt.shell_mut().build_scene(1280, 620, 2.0, 10_200)?;
    let modal_rect = rects
        .iter()
        .find(|r| r.id == "monitor_modal")
        .ok_or("monitor_modal rect missing")?;
    assert!((modal_rect.width - 680.0).abs() < 0.01);
    assert!(
        rt.shell().monitor_wire().max_monitor_scroll_offset() > 0.0,
        "compact viewport with daemons + permissions must enable vertical body scroll"
    );
    // Scroll down to expose SYSTEM HEALTH & VERSIONS + MACOS PERMISSIONS.
    let max_off = rt.shell().monitor_wire().max_monitor_scroll_offset();
    let scrolled = rt.shell_mut().monitor_wire_mut().scroll_monitor_by(max_off);
    assert!(scrolled > 0.0);
    let (scrolled_scene, scrolled_rects) =
        rt.shell_mut().build_scene(1280, 620, 2.0, 10_300)?;
    assert!(scrolled_scene
        .texts
        .iter()
        .any(|t| t.text == "SYSTEM HEALTH & VERSIONS"));
    assert!(scrolled_scene
        .texts
        .iter()
        .any(|t| t.text == "MACOS PERMISSIONS"));
    assert!(scrolled_rects.iter().any(|r| r.id == "monitor_update_now"));
    assert!(scrolled_rects.iter().any(|r| r.id == "monitor_restart_speak"));
    assert!(scrolled_rects
        .iter()
        .any(|r| r.id == "monitor_perm_open_speak:microphone"));
    assert!(scrolled_rects
        .iter()
        .any(|r| r.id == "monitor_perm_req_hw:input_monitoring"));

    // Verify top_bar_brand_dot quad carries the Critical err color in Boring mode.
    let dot_quad = scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_brand_dot")
        .ok_or("top_bar_brand_dot missing")?;
    let theme = rt.shell().resolved_theme();
    assert_eq!(dot_quad.color, theme.tokens.err);

    // Click actionable Monitor buttons and confirm exact queued `MonitorAction`s.
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("monitor_update_now".into()),
                meta: false,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("monitor_restart_speak".into()),
                meta: false,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("monitor_perm_req_hw:input_monitoring".into()),
                meta: false,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("monitor_perm_open_speak:microphone".into()),
                meta: false,
            },
        ],
        extra: Map::new(),
    })?;
    let actions = rt.shell_mut().take_monitor_actions();
    assert_eq!(
        actions,
        vec![
            MonitorAction::UpdateNow,
            MonitorAction::RestartService {
                service_id: "speak".into(),
                online: true,
            },
            MonitorAction::RequestPermission {
                service_id: "hw".into(),
                permission: "input_monitoring".into(),
                mode: "auto".into(),
            },
            MonitorAction::RequestPermission {
                service_id: "speak".into(),
                permission: "microphone".into(),
                mode: "open_settings".into(),
            },
        ]
    );
    Ok(())
}

#[test]
fn speak_hard_mute_ignores_non_status_events_and_projects_transcribing() -> TestResult {
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(1_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;
    let audio_cfg = json!({ "display.audio": true });
    let _ = rt.apply_config_map(audio_cfg.as_object().ok_or("audio cfg")?)?;
    assert!(
        !rt.audio_engine().is_effectively_muted(),
        "display.audio=true should start unmuted in any biome"
    );

    // 1. `speak.status` Listening mutes audio and sets SpeakStatus::Listening.
    let listening = json!({ "state": "listening" });
    rt.apply_state_delta(Some("speak"), "status", false, listening.as_object());
    assert!(rt.audio_engine().is_effectively_muted());
    assert_eq!(rt.shell().right_panel().speak_status, SpeakStatus::Listening);

    // 2. Non-status `speak.*` state (`speak:permissions`) and event (`speak.camera_status`)
    //    must NOT unmute audio or overwrite SpeakStatus::Listening.
    let perms = json!({ "permissions": [] });
    rt.apply_state_delta(Some("speak"), "permissions", false, perms.as_object());
    assert!(
        rt.audio_engine().is_effectively_muted(),
        "speak:permissions must not unmute audio"
    );
    assert_eq!(rt.shell().right_panel().speak_status, SpeakStatus::Listening);

    let cam = json!({ "overlay_enabled": false });
    let _ = rt.apply_event("speak.camera_status", cam.as_object().ok_or("cam obj")?);
    assert!(
        rt.audio_engine().is_effectively_muted(),
        "speak.camera_status event must not unmute audio"
    );
    assert_eq!(rt.shell().right_panel().speak_status, SpeakStatus::Listening);

    // 3. `speak.status` Transcribing projects SpeakStatus::Transcribing and unmutes audio.
    let transcribing = json!({ "state": "transcribing" });
    rt.apply_state_delta(Some("speak"), "status", false, transcribing.as_object());
    assert!(!rt.audio_engine().is_effectively_muted());
    assert_eq!(
        rt.shell().right_panel().speak_status,
        SpeakStatus::Transcribing
    );

    // 4. `speak.status` Idle resets back to SpeakStatus::Idle.
    let idle = json!({ "state": "idle" });
    let _ = rt.apply_event("speak.status", idle.as_object().ok_or("idle obj")?);
    assert!(!rt.audio_engine().is_effectively_muted());
    assert_eq!(rt.shell().right_panel().speak_status, SpeakStatus::Idle);

    // 5. `pending_box_wake` is retained while `ptyd_seen == false` and consumed only when ready.
    rt.request_box_wake();
    assert!(!rt.take_box_wake_requested_if(false));
    assert!(rt.take_box_wake_requested_if(true));
    assert!(!rt.take_box_wake_requested_if(true));
    Ok(())
}

#[test]
fn live_owod_generic_settings_persist_undo_and_fun_mode_starts_buddy() -> TestResult {
    let tmp = TempDir::new("live-settings-fun")?;
    let hub_root = tmp.path().join("hub");
    let comp_dir = hub_root.join("global").join("components");
    fs::create_dir_all(&comp_dir)?;
    let sock = tmp.path().join("owod.sock");

    // Drop a minimal valid `buddy` component manifest so `service.component.list` returns `buddy`
    // and `service.start("buddy")` invokes our RecordingLauncher.
    let buddy_manifest = json!({
        "schema_version": 2,
        "service_id": "buddy",
        "name": "OwO Buddy",
        "version": "2.0.0",
        "description": "Optional Fun companion daemon",
        "launch": {
            "kind": "binary",
            "bin_rel": "bin/owo-buddyd",
            "args": []
        },
        "storage": { "sqlite_dbs": [] },
        "doctor": { "checks": [] }
    });
    fs::write(
        comp_dir.join("owo-buddy.owo-component.json"),
        serde_json::to_vec_pretty(&buddy_manifest)?,
    )?;

    let started_services = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut cfg = HubConfig::in_dir(&hub_root);
    cfg.component_dirs.push(comp_dir);
    let mut hub = MicrokernelHub::open(cfg)?;
    hub.set_launcher(Arc::new(RecordingLauncher {
        started: Arc::clone(&started_services),
    }));
    let mut server = HubServer::bind(&sock, hub)?;

    // Start Mux in default minimal `slate-dark` biome and load ancient-temple pack.
    let mut rt_val = MuxRuntime::new_live(
        ManualClock::new(100),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/packs/biomes/ancient-temple"),
        rt_val.shell_mut().palette_registry_mut(),
    )?;
    let rt = Arc::new(Mutex::new(rt_val));
    let shutdown = Arc::new(AtomicBool::new(false));
    let loop_sock = sock.clone();
    let loop_rt = Arc::clone(&rt);
    let loop_stop = Arc::clone(&shutdown);
    let handle = thread::spawn(move || {
        let _ = run_owod_mux_loop(&loop_sock, loop_rt, loop_stop);
    });

    // Wait for Mux to connect to owod.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if rt
            .lock()
            .map(|g| g.is_session_control_connected())
            .unwrap_or(false)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Mux should connect to owod"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Edit generic plugin setting (`speak.encrypt = true`), `display.audio = true`, AND switch
    // `slate-dark -> ancient-temple` via Settings (cold-starting `owo-buddyd`).
    {
        let mut guard = rt.lock().map_err(|_| "rt lock poisoned")?;
        let _ = guard
            .shell_mut()
            .settings_mut()
            .set_value("speak.encrypt", Value::Bool(true), 200);
        let _ = guard
            .shell_mut()
            .settings_mut()
            .set_value("display.audio", Value::Bool(true), 201);
        let _ = guard.shell_mut().settings_mut().set_value(
            "display.biome",
            Value::String("ancient-temple".into()),
            202,
        );
        guard.shell_mut().sync_shell_from_settings();
        guard.set_display_audio_enabled(true);
    }

    // Verify all 3 persisted to owod AND `service.start("buddy")` was invoked!
    let mut client = connect_client(&sock, "verify-385")?;
    let persist_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let cfg_res = client.call("config.get", Map::new())?;
        let cfg_obj = cfg_res.get("config").and_then(Value::as_object);
        let speak_ok = cfg_obj
            .and_then(|c| c.get("speak.encrypt"))
            .and_then(Value::as_bool)
            == Some(true);
        let audio_ok = cfg_obj
            .and_then(|c| c.get("display.audio"))
            .and_then(Value::as_bool)
            == Some(true);
        let biome_ok = cfg_obj
            .and_then(|c| c.get("display.biome"))
            .and_then(Value::as_str)
            == Some("ancient-temple");
        let buddy_started = started_services
            .lock()
            .map(|v| v.iter().any(|s| s == "buddy"))
            .unwrap_or(false);
        if speak_ok && audio_ok && biome_ok && buddy_started {
            break;
        }
        assert!(
            Instant::now() < persist_deadline,
            "expected generic settings + display.audio + ancient-temple biome + service.start(buddy); got speak={speak_ok} audio={audio_ok} biome={biome_ok} buddy_started={buddy_started} cfg={cfg_obj:?}"
        );
        thread::sleep(Duration::from_millis(30));
    }

    // Now edit `macros.cold_start = false`, wait for persist, then click `settings_undo` and
    // verify `owod` `config.undo` reverts it!
    {
        let mut guard = rt.lock().map_err(|_| "rt lock poisoned")?;
        let _ = guard
            .shell_mut()
            .settings_mut()
            .set_value("macros.cold_start", Value::Bool(false), 300);
        guard.shell_mut().sync_shell_from_settings();
    }
    let macros_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let cfg_res = client.call("config.get", Map::new())?;
        if cfg_res
            .get("config")
            .and_then(|c| c.get("macros.cold_start"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            break;
        }
        assert!(
            Instant::now() < macros_deadline,
            "macros.cold_start=false must persist via generic config.set"
        );
        thread::sleep(Duration::from_millis(30));
    }

    // Trigger Settings Undo via click on `settings_undo`.
    {
        let mut guard = rt.lock().map_err(|_| "rt lock poisoned")?;
        guard.shell_mut().settings_mut().is_open = true;
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("settings_undo".into()),
                meta: false,
            }],
            extra: Map::new(),
        })?;
    }
    let undo_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let cfg_res = client.call("config.get", Map::new())?;
        let val = cfg_res
            .get("config")
            .and_then(|c| c.get("macros.cold_start"))
            .and_then(Value::as_bool);
        if val != Some(false) {
            break;
        }
        assert!(
            Instant::now() < undo_deadline,
            "settings_undo must call config.undo on owod and revert macros.cold_start"
        );
        thread::sleep(Duration::from_millis(30));
    }

    shutdown.store(true, Ordering::Release);
    let _ = handle.join();
    server.stop();
    Ok(())
}

#[test]
fn live_ptyd_attach_failed_backs_off_without_40hz_storm_and_refreshes_sessions() -> TestResult {
    let tmp = TempDir::new("ptyd-storm-385")?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let sock = tmp.path().join("owod.sock");

    let mut server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(&hub_root))?)?;

    let stale_opens = Arc::new(AtomicUsize::new(0));
    let fresh_opens = Arc::new(AtomicUsize::new(0));
    let session_list_calls = Arc::new(AtomicUsize::new(0));
    let ptyd_stop = Arc::new(AtomicBool::new(false));
    let ptyd_ready = Arc::new(AtomicBool::new(false));

    let ptyd_handle = {
        let sock = sock.clone();
        let stale = Arc::clone(&stale_opens);
        let fresh = Arc::clone(&fresh_opens);
        let lists = Arc::clone(&session_list_calls);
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
                        instance_id: "mock-ptyd-385".into(),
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
            let _ = client
                .call(
                    "state.publish",
                    Map::from_iter([
                        ("service_id".into(), json!("ptyd")),
                        ("key".into(), json!("boxes")),
                        ("payload".into(), json!({ "boxes": [] })),
                    ]),
                )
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
                        let _ = write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Notify { method, params, .. } if method == "stream.open" => {
                        let mut tag = [0u8; 4];
                        let fd = recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Socket)
                            .ok()
                            .map(|(_, f)| UnixStream::from(f));
                        let sid = params
                            .get("stream_id")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let purpose = params
                            .get("purpose")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if purpose.ends_with(".stale-1") {
                            stale.fetch_add(1, Ordering::SeqCst);
                            drop(fd);
                            // Simulate ptyd rejecting a stale session after restart:
                            let close_params = Map::from_iter([
                                ("stream_id".into(), json!(sid)),
                                ("reason".into(), json!("attach_failed")),
                            ]);
                            let _ = write_frame(
                                &mut stream,
                                &Envelope::Notify {
                                    method: "stream.close".into(),
                                    params: close_params,
                                    seq: None,
                                    ts_ms: None,
                                },
                                MAX_FRAME_BYTES,
                            );
                        } else {
                            fresh.fetch_add(1, Ordering::SeqCst);
                            if let Some(s) = fd {
                                held.push(s);
                            }
                        }
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let action = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let res = match action {
                            "session_list" => {
                                lists.fetch_add(1, Ordering::SeqCst);
                                let sid = if stale.load(Ordering::SeqCst) == 0 {
                                    "stale-1"
                                } else {
                                    "fresh-2"
                                };
                                json!({
                                    "sessions": [{
                                        "live": true,
                                        "link_state": "connected",
                                        "session": {
                                            "session_id": sid,
                                            "title": sid
                                        }
                                    }]
                                })
                            }
                            "folder_list" => json!({ "folders": [] }),
                            "box_status" => json!({ "boxes": [] }),
                            "preset" => json!({ "presets": [] }),
                            _ => json!({}),
                        };
                        let res_map = res.as_object().cloned().unwrap_or_default();
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result: res_map },
                            MAX_FRAME_BYTES,
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !ptyd_ready.load(Ordering::Acquire) {
        assert!(Instant::now() < ready_deadline, "mock ptyd failed to start");
        thread::sleep(Duration::from_millis(10));
    }

    let rt = Arc::new(Mutex::new(MuxRuntime::new_live(
        ManualClock::new(100),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?));
    let shutdown = Arc::new(AtomicBool::new(false));
    let loop_sock = sock.clone();
    let loop_rt = Arc::clone(&rt);
    let loop_stop = Arc::clone(&shutdown);
    let mux_handle = thread::spawn(move || {
        let _ = run_owod_mux_loop(&loop_sock, loop_rt, loop_stop);
    });

    // Wait for Mux to recover onto `fresh-2` after `stale-1` triggers `stream.close(attach_failed)`.
    let deadline = Instant::now() + Duration::from_secs(6);
    while fresh_opens.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "Mux should refresh session_list after attach_failed and attach fresh-2; stale_opens={}, session_list_calls={}",
            stale_opens.load(Ordering::SeqCst),
            session_list_calls.load(Ordering::SeqCst),
        );
        thread::sleep(Duration::from_millis(25));
    }

    let stale_count = stale_opens.load(Ordering::SeqCst);
    let list_count = session_list_calls.load(Ordering::SeqCst);
    assert!(
        (1..=3).contains(&stale_count),
        "stale stream.open retries must be bounded by backoff (no 40Hz storm), got {stale_count}"
    );
    assert!(
        list_count >= 2,
        "attach_failed must trigger a session_list refresh, got {list_count}"
    );

    shutdown.store(true, Ordering::Release);
    ptyd_stop.store(true, Ordering::Release);
    let _ = mux_handle.join();
    let _ = ptyd_handle.join();
    server.stop();
    Ok(())
}

#[test]
fn cmd_m_live_owod_dispatches_update_restart_permission_and_handles_utf8_and_restart_req(
) -> TestResult {
    // 1. UTF-8 non-ASCII commit metadata never panics & RESTART REQ permissions expose [Restart].
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(2_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;
    let health = json!({
        "service": "owod",
        "version": "2.0.0",
        "build_commit": "🦀βγδεζηθ",
        "services": [
            { "service_id": "hw", "online": true, "version": "2.0.0", "build_commit": "🦀βγδεζηθ" }
        ]
    });
    rt.apply_service_health(health.as_object().ok_or("health obj")?, true);
    let updater_state = json!({
        "running": false,
        "cutting-edge": true,
        "installed_commits": { "core": "🦀βγδεζηθ" }
    });
    rt.apply_state_delta(Some("updater"), "status", false, updater_state.as_object());
    let hw_restart_perm = json!({
        "schema_version": 1,
        "permissions": [
            { "id": "input_monitoring", "label": "Input Monitoring", "required": true, "status": "granted", "requires_restart": true }
        ]
    });
    rt.apply_state_delta(Some("hw"), "permissions", false, hw_restart_perm.as_object());
    assert_eq!(rt.shell().monitor_wire().snapshot().mismatch_count(), 0);
    let _ = rt.shell_mut().monitor_wire_mut().on_cmd_m(false);
    let (scene, rects) = rt.shell_mut().build_scene(1440, 900, 2.0, 2_100)?;
    assert!(scene.texts.iter().any(|t| t.text.contains("RESTART REQ")));
    assert!(
        rects.iter().any(|r| r.id == "monitor_restart_hw"),
        "RESTART REQ permission must expose an actionable monitor_restart_hw button"
    );

    // 2. End-to-end live `owod` replay: MonitorAction::{UpdateNow, RequestPermission} dispatch
    //    over `run_owod_mux_loop` directly to registered `updater` and `hw` services.
    let tmp = TempDir::new("live-monitor-actions-385")?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let sock = tmp.path().join("owod.sock");
    let mut server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(&hub_root))?)?;

    let updater_checks = Arc::new(AtomicUsize::new(0));
    let hw_perm_reqs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let svc_stop = Arc::new(AtomicBool::new(false));
    let updater_ready = Arc::new(AtomicBool::new(false));
    let hw_ready = Arc::new(AtomicBool::new(false));

    let spawn_mock_svc = |svc_id: &'static str,
                          action_name: &'static str,
                          sock: PathBuf,
                          stop: Arc<AtomicBool>,
                          ready: Arc<AtomicBool>,
                          checks: Arc<AtomicUsize>,
                          perms: Arc<Mutex<Vec<(String, String)>>>| {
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
                        service_id: Some(svc_id.into()),
                        version: "2.0.0".into(),
                        pid: std::process::id(),
                        instance_id: format!("mock-{svc_id}-385"),
                    },
                    capabilities: vec!["commands".into()],
                    features: Vec::new(),
                    required_features: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
            let mut empty_obj = Map::new();
            empty_obj.insert("type".into(), Value::String("object".into()));
            let reg = RegisterParams {
                service_id: svc_id.into(),
                version: "2.0.0".into(),
                pid: std::process::id(),
                host_id: None,
                capabilities: vec!["commands".into()],
                abilities: AbilityManifest {
                    commands: vec![CommandSpec {
                        name: format!("{svc_id}.{action_name}"),
                        description: action_name.into(),
                        input_schema: empty_obj.clone(),
                        output_schema: empty_obj,
                        risk_tier: RiskTier::Write,
                        requires_approval: false,
                        async_job: false,
                        idempotent: true,
                        deprecated: false,
                        since_version: None,
                        reversibility: Some(Reversibility::Reversible),
                        extra: Map::new(),
                    }],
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
            ready.store(true, Ordering::Release);
            let mut stream = client.into_inner();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let raw_fd = stream.as_raw_fd();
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
                        let _ = write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let act = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if svc_id == "updater" && act == "check" {
                            checks.fetch_add(1, Ordering::SeqCst);
                        } else if svc_id == "hw" && act == "request_permission" {
                            let args = params.get("arguments").and_then(Value::as_object);
                            let perm = args
                                .and_then(|a| a.get("permission"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let mode = args
                                .and_then(|a| a.get("mode"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            if let Ok(mut list) = perms.lock() {
                                list.push((perm, mode));
                            }
                        }
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::ResOk {
                                id,
                                result: Map::new(),
                            },
                            MAX_FRAME_BYTES,
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let updater_h = spawn_mock_svc(
        "updater",
        "check",
        sock.clone(),
        Arc::clone(&svc_stop),
        Arc::clone(&updater_ready),
        Arc::clone(&updater_checks),
        Arc::clone(&hw_perm_reqs),
    );
    let hw_h = spawn_mock_svc(
        "hw",
        "request_permission",
        sock.clone(),
        Arc::clone(&svc_stop),
        Arc::clone(&hw_ready),
        Arc::clone(&updater_checks),
        Arc::clone(&hw_perm_reqs),
    );
    let ready_dl = Instant::now() + Duration::from_secs(3);
    while !updater_ready.load(Ordering::Acquire) || !hw_ready.load(Ordering::Acquire) {
        assert!(Instant::now() < ready_dl, "mock updater/hw failed to register");
        thread::sleep(Duration::from_millis(10));
    }

    let live_rt = Arc::new(Mutex::new(MuxRuntime::new_live(
        ManualClock::new(3_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_h = {
        let s = sock.clone();
        let r = Arc::clone(&live_rt);
        let st = Arc::clone(&mux_stop);
        thread::spawn(move || {
            let _ = run_owod_mux_loop(&s, r, st);
        })
    };

    // Wait for Mux to connect, then open ⌘M with skew + permission and click both live buttons.
    let conn_dl = Instant::now() + Duration::from_secs(4);
    while !live_rt
        .lock()
        .map(|g| g.hub_connection_state() == owo_mux::runtime_bridge::HubConnectionState::Connected)
        .unwrap_or(false)
    {
        assert!(Instant::now() < conn_dl, "Mux failed to connect to live HubServer");
        thread::sleep(Duration::from_millis(15));
    }
    {
        let mut g = live_rt.lock().map_err(|_| "live_rt poisoned")?;
        let u = json!({ "running": false, "cutting-edge": true, "installed_commits": {} });
        g.apply_state_delta(Some("updater"), "status", false, u.as_object());
        let hp = json!({
            "schema_version": 1,
            "permissions": [
                { "id": "input_monitoring", "label": "Input Monitoring", "required": true, "status": "not_determined", "requires_restart": false }
            ]
        });
        g.apply_state_delta(Some("hw"), "permissions", false, hp.as_object());
        let _ = g.shell_mut().monitor_wire_mut().on_cmd_m(false);
        let _ = g.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("monitor_update_now".into()),
                meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("monitor_perm_req_hw:input_monitoring".into()),
                meta: false,
                },
            ],
            extra: Map::new(),
        })?;
    }

    let action_dl = Instant::now() + Duration::from_secs(4);
    loop {
        let checks = updater_checks.load(Ordering::SeqCst);
        let perms = hw_perm_reqs.lock().map(|v| v.clone()).unwrap_or_default();
        if checks >= 1 && perms.iter().any(|(p, m)| p == "input_monitoring" && m == "auto") {
            break;
        }
        assert!(
            Instant::now() < action_dl,
            "expected live updater.check + hw.request_permission via owod; checks={checks} perms={perms:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }

    mux_stop.store(true, Ordering::Release);
    svc_stop.store(true, Ordering::Release);
    let _ = mux_h.join();
    let _ = updater_h.join();
    let _ = hw_h.join();
    server.stop();
    Ok(())
}
