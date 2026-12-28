//! Integration and unit tests for Ticket #553:
//! - Multi-monitor Cocoa bottom-left -> Java AWT top-left logical coordinate conversion
//!   (primary, secondary-right, secondary-above negative `y`, secondary-below, mixed DPI)
//! - `SessionKind::ExternalApp` tiles (`"OSR"` monogram, `is_non_pty()`, `"attn"` badge,
//!   survival across `ptyd` refreshes and `SessionLedger::retain_live`)
//! - Biome-matched `external_view` backdrop + `30px` telemetry strip
//! - `⌘N×2` focus-or-launch + stopped `on_demand` `launch_action`
//! - Live `owod` hub round-trip: `osrs.session` hydration -> coalesced `mux.stage` publish
//!   -> tab switch -> modal overlay -> tab close -> `service.call("osrs", "close")`.

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, ClientIdentity, DaemonSession, Envelope, HelloParams, InjectBatchParams,
    InjectEvent, PeerAuthPolicy, PeerRole, RegisterParams, StatePublishParams, StateWatchParams,
    SyncCursor, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR,
};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::external_view::{
    cocoa_rect_to_top_left_logical, compute_mux_frontmost, view_rect_to_cocoa_screen_rect,
    CocoaRect, ExternalAppViewState, MuxStageSnapshot, StageRect, WindowStageTelemetry,
    COORD_SPACE_TOP_LEFT_LOGICAL, EXTERNAL_VIEWPORT_HIT_ID, MUX_STAGE_STATE_KEY,
    OSRS_SESSION_STATE_KEY,
};
use owo_mux::left_rail::{
    FolderGroup, LeftRailState, SessionItem, SessionKind, SessionLinkState, SessionStatus,
};
use owo_mux::px_icon::{BuddyAccessory, BuddyHat};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::Rect;
use owo_mux::runtime_bridge::{build_mux_ability_manifest, run_owod_mux_loop, MuxRuntime};
use owo_mux::session_ledger::SessionLedger;
use owo_mux::shell::{BoringShell, LivePluginSlot, PtyShellAction};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn unique_test_dir(prefix: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from("/tmp").join(format!("{prefix}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn inject_batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".to_owned()),
        events,
        extra: Map::new(),
    }
}

fn click_target(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.0,
        y: 0.0,
        button: Some("left".to_owned()),
        count: 1,
        target_id: Some(id.to_owned()),
        meta: false,
    }
}

#[test]
fn multi_monitor_cocoa_to_awt_top_left_logical_covers_all_five_topologies() {
    // 1. Primary monitor (1440 x 900, primary_screen_height = 900).
    let primary_view = view_rect_to_cocoa_screen_rect(
        Rect::new(280.0, 48.0, 860.0, 620.0),
        760.0,
        (100.0, 60.0),
    );
    let primary_awt = cocoa_rect_to_top_left_logical(primary_view, 900.0);
    assert_eq!(
        primary_awt,
        StageRect {
            x: 380,
            y: 128,
            width: 860,
            height: 620,
        }
    );

    // 2. Secondary monitor to the right (primary 1440x900, right 2560x1440 at Cocoa origin x=1440).
    let secondary_right = cocoa_rect_to_top_left_logical(
        CocoaRect {
            x: 1720.0,
            y: 140.0,
            width: 1000.0,
            height: 660.0,
        },
        900.0,
    );
    assert_eq!(
        secondary_right,
        StageRect {
            x: 1720,
            y: 100,
            width: 1000,
            height: 660,
        }
    );

    // 3. Secondary monitor ABOVE primary (primary 1440x900, upper monitor Cocoa y in [900..1980]) -> negative y!
    let secondary_above = cocoa_rect_to_top_left_logical(
        CocoaRect {
            x: 240.0,
            y: 1120.0,
            width: 800.0,
            height: 600.0,
        },
        900.0,
    );
    assert_eq!(
        secondary_above,
        StageRect {
            x: 240,
            y: -820,
            width: 800,
            height: 600,
        }
    );
    assert!(
        secondary_above.y < 0,
        "secondary monitor above primary must yield negative top-left logical y"
    );

    // 4. Secondary monitor BELOW primary (primary 1440x900, lower monitor Cocoa y in [-1080..0]).
    let secondary_below = cocoa_rect_to_top_left_logical(
        CocoaRect {
            x: 160.0,
            y: -760.0,
            width: 900.0,
            height: 540.0,
        },
        900.0,
    );
    assert_eq!(
        secondary_below,
        StageRect {
            x: 160,
            y: 1120,
            width: 900,
            height: 540,
        }
    );

    // 5. Mixed DPI (primary Retina 2.0x logical 1512x982, secondary 1.0x logical 2560x1440 on right).
    // Always uses NSScreen.screens[0].frame.size.height (982), never [window screen] height (1440).
    let mixed_dpi = cocoa_rect_to_top_left_logical(
        CocoaRect {
            x: 1600.0,
            y: 182.0,
            width: 920.0,
            height: 700.0,
        },
        982.0,
    );
    assert_eq!(
        mixed_dpi,
        StageRect {
            x: 1600,
            y: 100,
            width: 920,
            height: 700,
        }
    );
    let snap = MuxStageSnapshot::build(
        WindowStageTelemetry {
            stage_rect: mixed_dpi,
            mux_visible: true,
            window_is_key: false,
            frontmost_pid: Some(5555),
            native_fullscreen: false,
            backing_scale: 1.0,
            primary_screen_height: 982,
            ..WindowStageTelemetry::default()
        },
        "osrs:main".to_owned(),
        Some("osrs".to_owned()),
        Some(5555),
        1010,
        false,
    );
    assert!(snap.mux_frontmost);
    assert_eq!(snap.backing_scale, 1.0);
    assert_eq!(snap.primary_screen_height, 982);
    assert_eq!(snap.coord_space, COORD_SPACE_TOP_LEFT_LOGICAL);
    assert!(!compute_mux_frontmost(1010, Some(5555), Some(9999), true));
}

#[test]
fn external_app_tile_survives_ptyd_refresh_and_ledger_retain_live_and_routes_close_and_cmd_n2(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut rail = LeftRailState::default_seeded();
    rail.upsert_surface_tile(owo_mux::surface_registry::external_tile_from_rail_args(
        "osrs:main",
        "osrs",
        "Old School RuneScape",
        "World 330 - GE",
        "attn",
    ));
    let tile = rail
        .sessions()
        .iter()
        .find(|s| s.id == "osrs:main")
        .ok_or("osrs:main tile missing")?;
    assert_eq!(tile.kind, SessionKind::ExternalApp("osrs".to_owned()));
    assert!(tile.kind.is_non_pty());
    assert_eq!(tile.monogram(), "OSR");
    assert_eq!(tile.status, SessionStatus::NeedsAttention);
    assert_eq!(tile.status.status_tag(), "attn");

    // Survives ptyd replace_sessions refresh.
    let pty_item = SessionItem {
        id: "pty-1".to_owned(),
        name: "shell".to_owned(),
        folder: "OwO".to_owned(),
        host: "mbp".to_owned(),
        workspace: "repo".to_owned(),
        agent_type: "shell".to_owned(),
        kind: SessionKind::Shell,
        status: SessionStatus::Running,
        link_state: SessionLinkState::Connected,
        disconnected: false,
        ctx_pct: None,
        buddy_id: String::new(),
        hat: BuddyHat::None,
        accessory: BuddyAccessory::None,
        dynamic_title: None,
        title_pinned: false,
    };
    rail.replace_sessions(
        vec![FolderGroup {
            id: "OwO".to_owned(),
            name: "OwO".to_owned(),
            collapsed: false,
        }],
        vec![pty_item.clone()],
        Some("osrs:main"),
    );
    assert_eq!(rail.active_session_id(), "osrs:main");
    assert!(rail.sessions().iter().any(|s| s.id == "osrs:main"));

    // Survives SessionLedger::retain_live alongside live PTY IDs.
    let mut ledger = SessionLedger::new();
    let _ = ledger.mark_tracked("pty-1");
    let _ = ledger.mark_tracked("osrs:main");
    let _ = ledger.mark_tracked("stale-pty");
    let pruned = ledger.retain_live(["pty-1", "osrs:main"]);
    assert_eq!(pruned, 1);
    assert!(ledger.is_tracked("pty-1"));
    assert!(ledger.is_tracked("osrs:main"));
    assert!(!ledger.is_tracked("stale-pty"));

    // Shell integration: stopped on_demand osrs via Cmd+N×2 dispatches launch; running focuses existing tile.
    let clock = ManualClock::new(100);
    let mut shell = BoringShell::with_v16_live_workspace(Some(PathBuf::from("/tmp")), None);
    shell.left_rail_mut().replace_sessions(
        vec![FolderGroup {
            id: "OwO".to_owned(),
            name: "OwO".to_owned(),
            collapsed: false,
        }],
        vec![pty_item],
        Some("pty-1"),
    );
    shell.set_live_plugin_slots(vec![LivePluginSlot {
        service_id: "osrs".to_owned(),
        display_name: "Old School RuneScape".to_owned(),
        description: "OSRS".to_owned(),
        launch_action: Some("launch".to_owned()),
        running: false,
        icon_key: None,
        surface_kind: Some("external_app".to_owned()),
        start_without_launch_action: false,
    }]);

    // Stopped -> Cmd+N×2 dispatches service.call("osrs", "launch").
    let _ = shell.inject_batch(
        &inject_batch(vec![InjectEvent::KeyTap {
            key: "n".to_owned(),
            modifiers: vec!["cmd".to_owned()],
            count: 2,
        }]),
        &clock,
    )?;
    let _ = shell.inject_batch(
        &inject_batch(vec![click_target("session_picker_core_live-plugin-osrs")]),
        &clock,
    )?;
    let launch_actions = shell.take_pty_actions();
    assert_eq!(
        launch_actions,
        vec![PtyShellAction::LaunchPlugin {
            service_id: "osrs".to_owned(),
            action: Some("launch".to_owned()),
        }]
    );

    // Running -> upsert osrs:main tile + SurfaceRegistry external view; Cmd+N×2 focuses existing tile and queues PID activation.
    let running_payload = json!({
        "session_id": "osrs:main",
        "title": "Old School RuneScape",
        "service_id": "osrs",
        "pid": 42424,
        "running": true,
        "bridge_connected": true,
        "state": "running",
        "subtitle": "World 330 - GE",
        "needs_attention": true,
        "attention_reason": "Idle",
        "game_state": "LOGGED_IN",
        "world": 330,
        "docked": true,
        "updated_at_unix_ms": 1_700_000_000_000u64,
    });
    let view = ExternalAppViewState::from_state_payload(
        "osrs",
        running_payload.as_object().ok_or("expected object")?,
    )
    .ok_or("expected valid external view")?;
    let rail_sub = view.rail_subtitle();
    let rail_state = view.rail_state_tag().to_owned();
    shell.surfaces_mut().insert_external_view(view);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::external_tile_from_rail_args(
            "osrs:main",
            "osrs",
            "Old School RuneScape",
            &rail_sub,
            &rail_state,
        ),
    );
    shell.set_live_plugin_slots(vec![LivePluginSlot {
        service_id: "osrs".to_owned(),
        display_name: "Old School RuneScape".to_owned(),
        description: "OSRS".to_owned(),
        launch_action: Some("launch".to_owned()),
        running: true,
        icon_key: None,
        surface_kind: Some("external_app".to_owned()),
        start_without_launch_action: false,
    }]);

    let _ = shell.inject_batch(
        &inject_batch(vec![InjectEvent::KeyTap {
            key: "n".to_owned(),
            modifiers: vec!["cmd".to_owned()],
            count: 2,
        }]),
        &clock,
    )?;
    let focus_outcome = shell.inject_batch(
        &inject_batch(vec![click_target("session_picker_core_live-plugin-osrs")]),
        &clock,
    )?;
    assert!(
        focus_outcome
            .dispatched
            .iter()
            .any(|d| d.action == "session_picker:focus:osrs:main"),
        "expected focus on existing osrs:main tile, got {:?}",
        focus_outcome.dispatched
    );
    assert!(shell.active_is_docked_stage());
    assert!(!shell.active_accepts_pty_input());
    assert_eq!(shell.active_external_pid(), Some(42424));
    assert_eq!(shell.take_pending_external_activate_pid(), Some(42424));
    assert!(shell.take_pty_actions().is_empty());

    // Clicking the stage backdrop activates external app PID with 0 TCC.
    let click_stage = shell.inject_batch(&inject_batch(vec![click_target(EXTERNAL_VIEWPORT_HIT_ID)]), &clock)?;
    assert!(
        click_stage
            .dispatched
            .iter()
            .any(|d| d.action == "click:external_viewport"),
        "expected external_viewport click, got {:?}",
        click_stage.dispatched
    );
    assert_eq!(shell.take_pending_external_activate_pid(), Some(42424));

    // Terminal input is ignored on non-PTY ExternalApp tabs.
    assert_eq!(shell.send_terminal_input(b"ls\n")?, 0);

    // Empty rail auto-selects newly inserted ExternalApp tile, and existing PTY tiles cannot be overwritten.
    let mut empty_rail = LeftRailState::default_seeded();
    empty_rail.replace_sessions(Vec::new(), Vec::new(), None);
    empty_rail.upsert_surface_tile(owo_mux::surface_registry::external_tile_from_rail_args(
        "osrs:main",
        "osrs",
        "OSRS",
        "World 330",
        "running",
    ));
    assert_eq!(empty_rail.active_session_id(), "osrs:main");
    let mut protected_rail = LeftRailState::default_seeded();
    let existing_pty_id = protected_rail.sessions()[0].id.clone();
    protected_rail.upsert_surface_tile(owo_mux::surface_registry::external_tile_from_rail_args(
        &existing_pty_id,
        "osrs",
        "Hijack",
        "bad",
        "running",
    ));
    assert!(
        !protected_rail.sessions()[0].kind.is_non_pty(),
        "upsert_surface_tile must never overwrite a live PTY tile"
    );

    // Hold-to-delete on ExternalApp tile routes to CloseExternalApp (service.call("osrs", "close")).
    let _ = shell.inject_batch(
        &inject_batch(vec![InjectEvent::PointerHold {
            x: 0.0,
            y: 0.0,
            duration_ms: 1_700,
            button: Some("left".to_owned()),
            target_id: Some("session_tile_osrs:main".to_owned()),
        }]),
        &clock,
    )?;
    let actions = shell.take_pty_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CloseExternalApp { service_id } if service_id == "osrs"
        )),
        "expected CloseExternalApp action, got {actions:?}"
    );
    assert!(
        !actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CloseSession { session_id } if session_id == "osrs:main"
        )),
        "must never route ExternalApp tab close to ptyd.session_close"
    );

    // Error state tile does NOT block Cmd+N×2 launch retry (M4).
    let err_payload = json!({
        "session_id": "osrs:main",
        "title": "Old School RuneScape",
        "service_id": "osrs",
        "pid": 0,
        "running": false,
        "bridge_connected": false,
        "state": "error",
        "subtitle": "JRE missing",
        "needs_attention": true,
        "attention_reason": "JRE missing",
    });
    let err_view = ExternalAppViewState::from_state_payload(
        "osrs",
        err_payload.as_object().ok_or("obj")?,
    )
    .ok_or("valid error view")?;
    let err_sub = err_view.rail_subtitle();
    let err_tag = err_view.rail_state_tag().to_owned();
    shell.surfaces_mut().insert_external_view(err_view);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::external_tile_from_rail_args(
            "osrs:main",
            "osrs",
            "Old School RuneScape",
            &err_sub,
            &err_tag,
        ),
    );
    let _ = shell.inject_batch(
        &inject_batch(vec![InjectEvent::KeyTap {
            key: "n".to_owned(),
            modifiers: vec!["cmd".to_owned()],
            count: 2,
        }]),
        &clock,
    )?;
    let _ = shell.inject_batch(
        &inject_batch(vec![click_target("session_picker_core_live-plugin-osrs")]),
        &clock,
    )?;
    assert_eq!(
        shell.take_pty_actions(),
        vec![PtyShellAction::LaunchPlugin {
            service_id: "osrs".to_owned(),
            action: Some("launch".to_owned()),
        }],
        "Cmd+N×2 on errored ExternalApp tile must retry launch instead of focusing dead error tile"
    );

    // Solo ExternalApp tab can still be closed interactively (m1).
    let mut solo_shell = BoringShell::with_v16_live_workspace(Some(PathBuf::from("/tmp")), None);
    solo_shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::external_tile_from_rail_args(
            "osrs:main",
            "osrs",
            "Old School RuneScape",
            "World 330",
            "running",
        ),
    );
    let _ = solo_shell.inject_batch(
        &inject_batch(vec![InjectEvent::PointerHold {
            x: 0.0,
            y: 0.0,
            duration_ms: 1_700,
            button: Some("left".to_owned()),
            target_id: Some("session_tile_osrs:main".to_owned()),
        }]),
        &clock,
    )?;
    assert_eq!(
        solo_shell.take_pty_actions(),
        vec![PtyShellAction::CloseExternalApp {
            service_id: "osrs".to_owned(),
        }]
    );

    // Control-parity manifest freeze: zero new mux.* verbs.
    let manifest = build_mux_ability_manifest();
    assert!(
        !manifest.commands.iter().any(|c| {
            c.name.contains("stage") || c.name.contains("osrs") || c.name.contains("external")
        }),
        "build_mux_ability_manifest must not add new mux.* verbs"
    );

    Ok(())
}

#[test]
fn live_owod_osrs_session_hydration_mux_stage_publish_and_close_call(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = unique_test_dir("o553")?;
    let hub_dir = root.join("h");
    std::fs::create_dir_all(&hub_dir)?;
    std::fs::set_permissions(&hub_dir, std::fs::Permissions::from_mode(0o700))?;
    let _guard = TempDirGuard(root.clone());
    let socket = root.join("o.sock");

    let server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;

    let osrs_stop = Arc::new(AtomicBool::new(false));
    let osrs_ready = Arc::new(AtomicBool::new(false));
    let received_close = Arc::new(AtomicBool::new(false));
    let observed_stages: Arc<Mutex<Vec<Map<String, Value>>>> = Arc::new(Mutex::new(Vec::new()));

    let osrs_thread = {
        let sock = socket.clone();
        let stop = Arc::clone(&osrs_stop);
        let ready = Arc::clone(&osrs_ready);
        let close_seen = Arc::clone(&received_close);
        let stages = Arc::clone(&observed_stages);
        thread::spawn(move || -> Result<(), String> {
            let hello = HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Product,
                client: ClientIdentity {
                    service_id: Some("osrs".to_owned()),
                    version: "2.0.0".to_owned(),
                    pid: std::process::id(),
                    instance_id: "fake-osrs-553".to_owned(),
                },
                capabilities: vec!["commands".into(), "state".into(), "events".into()],
                features: Vec::new(),
                required_features: Vec::new(),
            };
            let mut session = DaemonSession::connect(
                &sock,
                Duration::from_secs(3),
                &PeerAuthPolicy::default(),
                &hello,
                SyncCursor::new(),
            )
            .map_err(|e| format!("osrs connect: {e}"))?;

            let reg = RegisterParams {
                service_id: "osrs".to_owned(),
                version: "2.0.0".to_owned(),
                pid: std::process::id(),
                host_id: None,
                capabilities: vec!["commands".into(), "state".into()],
                abilities: AbilityManifest::default(),
                extra: Map::new(),
            };
            let reg_map = match serde_json::to_value(&reg) {
                Ok(Value::Object(m)) => m,
                _ => return Err("serialize reg".into()),
            };
            let _ = session
                .call_buffering("service.register", reg_map)
                .map_err(|e| format!("osrs register: {e}"))?;

            // Watch mux.stage just like BridgeStdioTransport.java does.
            let watch_map = match serde_json::to_value(&StateWatchParams {
                service_id: Some("mux".to_owned()),
                key: Some(MUX_STAGE_STATE_KEY.to_owned()),
                host_id: None,
                hub_epoch: None,
                since_seq: None,
            }) {
                Ok(Value::Object(m)) => m,
                _ => return Err("serialize watch".into()),
            };
            let _ = session
                .call_buffering("state.watch", watch_map)
                .map_err(|e| format!("osrs state.watch: {e}"))?;

            // Publish initial osrs.session with needs_attention=true.
            let osrs_payload = match json!({
                "session_id": "osrs:main",
                "title": "Old School RuneScape",
                "service_id": "osrs",
                "pid": 42424,
                "running": true,
                "bridge_connected": true,
                "state": "running",
                "subtitle": "World 330 - GE",
                "needs_attention": true,
                "attention_reason": "Idle alert",
                "game_state": "LOGGED_IN",
                "world": 330,
                "docked": true,
                "updated_at_unix_ms": 1_700_000_000_000u64,
            }) {
                Value::Object(m) => m,
                _ => return Err("osrs payload obj".into()),
            };
            let pub_map = match serde_json::to_value(&StatePublishParams {
                service_id: "osrs".to_owned(),
                key: OSRS_SESSION_STATE_KEY.to_owned(),
                summary_state: None,
                payload: osrs_payload,
                host_id: None,
            }) {
                Ok(Value::Object(m)) => m,
                _ => return Err("serialize state.publish".into()),
            };
            let _ = session
                .call_buffering("state.publish", pub_map)
                .map_err(|e| format!("osrs state.publish: {e}"))?;
            ready.store(true, Ordering::Release);

            let mut buffered: VecDeque<Envelope> =
                std::mem::take(&mut session.buffered_frames).into();
            let mut stream = session.client.into_inner();
            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
            while !stop.load(Ordering::Acquire) {
                let next_env = if let Some(env) = buffered.pop_front() {
                    Some(env)
                } else {
                    owo_ctl::read_frame(&mut stream, MAX_FRAME_BYTES).ok()
                };
                let Some(env) = next_env else {
                    continue;
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ = owo_ctl::write_frame(
                            &mut stream,
                            &Envelope::Pong { ts_ms },
                            MAX_FRAME_BYTES,
                        );
                    }
                    Envelope::Notify { method, params, .. } if method == "state.delta" => {
                        if params.get("service_id").and_then(Value::as_str) == Some("mux")
                            && params.get("key").and_then(Value::as_str)
                                == Some(MUX_STAGE_STATE_KEY)
                        {
                            if let Some(p) = params.get("payload").and_then(Value::as_object) {
                                if let Ok(mut guard) = stages.lock() {
                                    guard.push(p.clone());
                                }
                            }
                        }
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let act = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if act == "close" {
                            close_seen.store(true, Ordering::Release);
                        }
                        let mut result = Map::new();
                        result.insert("closed".to_owned(), Value::Bool(true));
                        let _ = owo_ctl::write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result },
                            MAX_FRAME_BYTES,
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while !osrs_ready.load(Ordering::Acquire) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        osrs_ready.load(Ordering::Acquire),
        "fake osrs service failed to start"
    );

    let runtime = Arc::new(Mutex::new(MuxRuntime::new_live(
        ManualClock::new(1_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::default(),
        Some(root.clone()),
    )?));
    {
        let mut rt = runtime.lock().map_err(|_| "runtime lock")?;
        rt.update_window_stage_telemetry(WindowStageTelemetry {
            stage_rect: StageRect::default(),
            content_screen_origin: Some((100.0, 60.0)),
            view_size: Some((1440, 900)),
            view_height: 900.0,
            mux_visible: true,
            window_is_key: false,
            frontmost_pid: Some(42424),
            native_fullscreen: false,
            backing_scale: 2.0,
            primary_screen_height: 982,
        });
    }

    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_thread = {
        let sock = socket.clone();
        let rt = Arc::clone(&runtime);
        let stop = Arc::clone(&mux_stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt, stop))
    };

    // 1. Wait for owo-mux to hydrate osrs.session from startup state.watch.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let hydrated = runtime.lock().ok().is_some_and(|rt| {
            rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == "osrs:main" && s.status == SessionStatus::NeedsAttention)
        });
        if hydrated {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    {
        let rt = runtime.lock().map_err(|_| "runtime lock")?;
        let tile = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "osrs:main")
            .ok_or("osrs:main not hydrated from state.watch")?;
        assert_eq!(tile.monogram(), "OSR");
        assert_eq!(tile.status, SessionStatus::NeedsAttention);
    }

    // 2. Select osrs:main tab -> verify coalesced mux.stage published with exact wire fields.
    {
        let mut rt = runtime.lock().map_err(|_| "runtime lock")?;
        let _ = rt.inject(&inject_batch(vec![click_target("session_tile_osrs:main")]))?;
    }
    let stage_deadline = Instant::now() + Duration::from_secs(5);
    let mut matched_stage: Option<Map<String, Value>> = None;
    while Instant::now() < stage_deadline {
        if let Ok(guard) = observed_stages.lock() {
            if let Some(found) = guard.iter().rev().find(|s| {
                s.get("active_session_id").and_then(Value::as_str) == Some("osrs:main")
                    && s.get("active_service_id").and_then(Value::as_str) == Some("osrs")
            }) {
                matched_stage = Some(found.clone());
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let stage = matched_stage.ok_or("expected mux.stage publish after selecting osrs:main")?;
    let initial_width = stage
        .get("width")
        .and_then(Value::as_i64)
        .ok_or("stage width")?;
    assert!(initial_width > 0);
    assert!(stage.get("height").and_then(Value::as_i64).unwrap_or(0) > 0);
    assert_eq!(stage.get("active_session_id"), Some(&json!("osrs:main")));
    assert_eq!(stage.get("active_service_id"), Some(&json!("osrs")));
    assert_eq!(stage.get("selected_service"), Some(&json!("osrs")));
    assert_eq!(stage.get("mux_visible"), Some(&json!(true)));
    assert_eq!(stage.get("mux_frontmost"), Some(&json!(true)));
    assert_eq!(stage.get("native_fullscreen"), Some(&json!(false)));
    assert_eq!(stage.get("modal_overlay_open"), Some(&json!(false)));
    assert_eq!(stage.get("backing_scale"), Some(&json!(2.0)));
    assert_eq!(stage.get("primary_screen_height"), Some(&json!(982)));
    assert_eq!(stage.get("primary_display_height"), Some(&json!(982)));
    assert_eq!(stage.get("coord_space"), Some(&json!("top_left_logical")));
    assert_eq!(
        stage.get("coordinate_system"),
        Some(&json!("top_left_logical"))
    );

    // 2b. Toggle right panel via mux.inject (Cmd+B) -> stage width updates dynamically by 316pt (M3)!
    {
        let mut rt = runtime.lock().map_err(|_| "runtime lock")?;
        let _ = rt.inject(&inject_batch(vec![InjectEvent::KeyTap {
            key: "b".to_owned(),
            modifiers: vec!["cmd".to_owned()],
            count: 1,
        }]))?;
    }
    let panel_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_width_change = false;
    while Instant::now() < panel_deadline {
        if let Ok(guard) = observed_stages.lock() {
            if guard.iter().rev().any(|s| {
                s.get("width")
                    .and_then(Value::as_i64)
                    .is_some_and(|w| (w - initial_width).abs() >= 280)
            }) {
                saw_width_change = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_width_change,
        "toggling right panel must dynamically republish updated mux.stage width"
    );

    // 3. Open modal overlay -> verify mux.stage publishes modal_overlay_open: true.
    {
        let mut rt = runtime.lock().map_err(|_| "runtime lock")?;
        let _ = rt.inject(&inject_batch(vec![InjectEvent::KeyTap {
            key: "k".to_owned(),
            modifiers: vec!["cmd".to_owned()],
            count: 1,
        }]))?;
    }
    let modal_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_modal_open = false;
    while Instant::now() < modal_deadline {
        if let Ok(guard) = observed_stages.lock() {
            if guard
                .iter()
                .rev()
                .any(|s| s.get("modal_overlay_open") == Some(&json!(true)))
            {
                saw_modal_open = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_modal_open,
        "opening Command Palette modal must publish modal_overlay_open=true in mux.stage"
    );
    // Close modal overlay before hold-to-delete.
    {
        let mut rt = runtime.lock().map_err(|_| "runtime lock")?;
        let _ = rt.inject(&inject_batch(vec![InjectEvent::KeyTap {
            key: "Escape".to_owned(),
            modifiers: Vec::new(),
            count: 1,
        }]))?;
    }

    // 4. Close osrs:main tab via hold-to-delete -> verify fake osrs service receives service.call("osrs", "close").
    {
        let mut rt = runtime.lock().map_err(|_| "runtime lock")?;
        let _ = rt.inject(&inject_batch(vec![InjectEvent::PointerHold {
            x: 0.0,
            y: 0.0,
            duration_ms: 1_700,
            button: Some("left".to_owned()),
            target_id: Some("session_tile_osrs:main".to_owned()),
        }]))?;
    }
    let close_deadline = Instant::now() + Duration::from_secs(5);
    while !received_close.load(Ordering::Acquire) && Instant::now() < close_deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        received_close.load(Ordering::Acquire),
        "closing ExternalApp tab must dispatch service.call(\"osrs\", \"close\")"
    );

    mux_stop.store(true, Ordering::Release);
    osrs_stop.store(true, Ordering::Release);
    let _ = mux_thread.join();
    let _ = osrs_thread.join();
    drop(server);
    Ok(())
}
