//! Integration tests for `OwO Buddy.app` Studio UI, Control parity, minimal-biome focus, and packaging.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_buddyd::studio::{
    render_pixel_head_template_rgba, step_studio_sync, BuddyStatusBarPresentation,
    BuddyStudioLayout, BuddyStudioTab, BuddyStudioViewModel, OwodStudioClient,
    StudioConnectionState, StudioControlTransport, StudioSyncOutcome, BUDDY_APP_BUNDLE_NAME,
    DEFAULT_STUDIO_BIOME, STUDIO_POLL_TIMEOUT, WINDOW_LEVEL_FLOATING, WINDOW_LEVEL_NORMAL,
};
use owo_buddyd::{
    run_owod_service_loop, BrainKind, BuddyService, BuddyServiceConfig, CareAction,
    BUDDY_SERVICE_ID, STATE_KEY_AMBIENT,
};
use owo_ctl::{
    ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole, ServiceCallParams,
    UptimeClock, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_packs::png_crc32;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from("/tmp").join(format!("ob-{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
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

fn make_valid_png(width: u32, height: u32, seed_byte: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = [0_u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    push_png_chunk(&mut out, *b"IHDR", &ihdr);
    let idat = [0x78, 0x9c, 0x63, seed_byte, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01];
    push_png_chunk(&mut out, *b"IDAT", &idat);
    push_png_chunk(&mut out, *b"IEND", &[]);
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn write_test_buddy_pack(
    buddy_root: &Path,
    id: &str,
    label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = buddy_root.join("global").join("buddies").join(id);
    fs::create_dir_all(&dir)?;
    let spec_pincer = workspace_root().join("spec/buddies/pincer/buddy.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(spec_pincer)?)?;
    manifest["id"] = json!(id);
    manifest["label"] = json!(label);
    fs::write(
        dir.join("buddy.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    fs::write(dir.join("sheet.png"), make_valid_png(512, 256, 17))?;
    Ok(())
}

fn write_test_gear_pack(
    buddy_root: &Path,
    id: &str,
    label: &str,
    slot: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = buddy_root.join("global").join("gear").join(id);
    fs::create_dir_all(&dir)?;
    let fixture = workspace_root().join("spec/schemas/v2/fixtures/valid/gear-pack-crown.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(fixture)?)?;
    manifest["id"] = json!(id);
    manifest["label"] = json!(label);
    manifest["slot"] = json!(slot);
    fs::write(
        dir.join("gear.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    fs::write(dir.join("sheet.png"), make_valid_png(128, 32, 23))?;
    Ok(())
}

fn connect_inspector(
    socket_path: &Path,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(5),
        &PeerAuthPolicy::default(),
    )?;
    let pid = std::process::id().max(1);
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("buddy-studio-inspector-{pid}"),
        },
        capabilities: vec![
            "commands".into(),
            "state".into(),
            "events".into(),
            "config.set".into(),
        ],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;
    Ok(client)
}

fn call_buddy_rpc(
    client: &mut CtlClient<UnixStream>,
    action: &str,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let params = ServiceCallParams {
        service_id: BUDDY_SERVICE_ID.to_owned(),
        action: action.to_owned(),
        arguments,
        timeout_ms: Some(2_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let map = match serde_json::to_value(&params)? {
        Value::Object(m) => m,
        _ => return Err("serialize ServiceCallParams".into()),
    };
    Ok(client.call("service.call", map)?)
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

#[test]
fn studio_layout_and_pixel_head_template_invariants() -> Result<(), Box<dyn std::error::Error>> {
    let layout = BuddyStudioLayout::default();
    assert_eq!(layout.width, 660.0);
    assert_eq!(layout.height, 462.0);
    assert_eq!(layout.left_rail_width, 172.0);
    assert_eq!(layout.top_header_height, 42.0);
    assert_eq!(BuddyStudioTab::ALL.len(), 3);
    assert_eq!(layout.nav_items().len(), 3);
    assert_eq!(
        BuddyStatusBarPresentation::window_level(false),
        WINDOW_LEVEL_NORMAL
    );
    assert_eq!(
        BuddyStatusBarPresentation::window_level(true),
        WINDOW_LEVEL_FLOATING
    );
    assert_eq!(BUDDY_APP_BUNDLE_NAME, "OwO Buddy.app");

    // Verify 2x Retina monochrome pixel-head silhouette template (32x32 px -> 16x16 pt).
    let (w, h, rgba) = render_pixel_head_template_rgba(2);
    assert_eq!((w, h), (32, 32));
    assert_eq!(rgba.len(), 32 * 32 * 4);
    let alpha_at = |gx: usize, gy: usize| -> u8 {
        let px = gx * 2;
        let py = gy * 2;
        rgba[(py * w + px) * 4 + 3]
    };
    // Left and right ears are solid black template pixels.
    assert_eq!(alpha_at(3, 3), 255);
    assert_eq!(alpha_at(11, 3), 255);
    // Head body is solid.
    assert_eq!(alpha_at(7, 6), 255);
    // Eyes and mouth are transparent cutouts so the silhouette reads cleanly in Light & Dark bars.
    assert_eq!(alpha_at(5, 7), 0);
    assert_eq!(alpha_at(9, 7), 0);
    assert_eq!(alpha_at(7, 10), 0);
    // Outer border stays transparent.
    assert_eq!(alpha_at(0, 0), 0);
    assert_eq!(alpha_at(15, 15), 0);

    #[cfg(target_os = "macos")]
    {
        let rep_count = owo_buddyd::macos_ui::embedded_app_icon_rep_count()?;
        assert!(
            rep_count >= 1,
            "embedded AppIcon.icns must decode into >=1 NSImage representation, got {rep_count}"
        );
        assert!(owo_buddyd::macos_ui::status_bar_template_image_is_valid()?);
    }

    Ok(())
}

#[test]
fn studio_control_parity_roundtrip_against_live_owod() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("parity")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
    write_test_buddy_pack(&buddy_root, "nori", "Nori")?;
    write_test_gear_pack(&buddy_root, "wizard-hat", "Wizard Hat", "hat")?;
    write_test_gear_pack(&buddy_root, "pixel-shades", "Pixel Shades", "eyes")?;

    let socket_path = tmp.path().join("owod.sock");
    let hub_cfg = HubConfig::in_dir(&hub_root);
    let hub = MicrokernelHub::open(hub_cfg)?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    // Seed display.biome = "ancient-temple" and buddy.enabled = true before starting BuddyService.
    {
        let mut admin = connect_inspector(&socket_path)?;
        let mut set_map = Map::new();
        set_map.insert(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]),
        );
        let _ = admin.call("config.set", set_map)?;
    }

    let mut svc_cfg = BuddyServiceConfig::new(buddy_root.clone());
    svc_cfg.display_biome = "ancient-temple".to_owned();
    svc_cfg.buddy_enabled = true;
    svc_cfg.active_buddy_id = Some("pincer".to_owned());
    let (svc, _) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new()))?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let shutdown = Arc::new(AtomicBool::new(false));
    let loop_sock = socket_path.clone();
    let loop_svc = Arc::clone(&shared_svc);
    let loop_shutdown = Arc::clone(&shutdown);
    let handle =
        thread::spawn(move || run_owod_service_loop(&loop_sock, loop_svc, loop_shutdown));

    // Wait for `buddy` registration via StudioControlClient.
    let transport = OwodStudioClient::new(socket_path.clone());
    let mut ready = false;
    for _ in 0..80 {
        if transport.is_buddy_registered().unwrap_or(false) {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(ready, "buddy service did not register on isolated owod");

    let mut vm = BuddyStudioViewModel::new(buddy_root.to_string_lossy().into_owned());
    vm.refresh(&transport)?;
    assert!(vm.snapshot.connected);
    assert_eq!(vm.snapshot.active_buddy_id, "pincer");
    assert!(vm.snapshot.buddies.iter().any(|b| b.id == "nori"));
    assert!(vm.snapshot.gear.iter().any(|g| g.id == "wizard-hat"));

    // 1. Buddy selection routes through `owod` (`buddy.select`) and updates independent Control view.
    vm.select_buddy(&transport, "nori")?;
    assert_eq!(vm.snapshot.active_buddy_id, "nori");
    let mut inspector = connect_inspector(&socket_path)?;
    let status_after_select = call_buddy_rpc(&mut inspector, "status", Map::new())?;
    assert_eq!(status_after_select["active_buddy_id"], json!("nori"));

    // 2. Hat/Gear equip and unequip route through `owod` (`buddy.equip`).
    vm.equip_gear(&transport, "hat", Some("wizard-hat"))?;
    assert_eq!(
        vm.snapshot.equipped_gear.get("hat").map(String::as_str),
        Some("wizard-hat")
    );
    let list_after_equip = call_buddy_rpc(&mut inspector, "list", Map::new())?;
    assert_eq!(list_after_equip["equipped_gear"]["hat"], json!("wizard-hat"));

    vm.equip_gear(&transport, "hat", None)?;
    assert!(!vm.snapshot.equipped_gear.contains_key("hat"));

    // 3. Care action routes through `owod` (`buddy.care`) and updates live quip/pose projection.
    let before_happiness = vm.snapshot.stats.happiness;
    vm.care(&transport, CareAction::Pet)?;
    assert!(vm.snapshot.stats.happiness >= before_happiness);
    assert_eq!(vm.snapshot.quip.as_deref(), Some("*purr* thanks!"));

    let mut state_params = Map::new();
    state_params.insert("service_id".into(), json!(BUDDY_SERVICE_ID));
    state_params.insert("key".into(), json!(STATE_KEY_AMBIENT));
    let state_res = inspector.call("state.get", state_params)?;
    let ambient = state_res["entries"][0]["payload"].clone();
    assert_eq!(ambient["active_buddy_id"], json!("nori"));
    assert_eq!(ambient["pose"], json!("happy"));
    assert_eq!(ambient["quip"], json!("*purr* thanks!"));

    // 4. Brain switch routes through `owod` (`buddy.set_brain` + `config.set` `buddy.brain`).
    vm.set_brain(&transport, BrainKind::Off)?;
    assert_eq!(vm.snapshot.brain, BrainKind::Off);
    let status_off = call_buddy_rpc(&mut inspector, "status", Map::new())?;
    assert_eq!(status_off["brain"], json!("off"));
    let cfg_off = inspector.call("config.get", Map::new())?;
    assert_eq!(cfg_off["config"]["buddy.brain"], json!("off"));

    vm.set_brain(&transport, BrainKind::Code)?;
    assert_eq!(vm.snapshot.brain, BrainKind::Code);

    // 5. Settings backed by `~/.owo/` route through `owod` (`config.set`) and sync to buddy.
    vm.set_display_audio(&transport, true)?;
    vm.set_display_biome(&transport, "pixel-biome")?;
    vm.set_buddy_enabled(&transport, false)?;

    // Allow `config.changed` broadcast to apply on `owo-buddyd` loop.
    let mut synced = false;
    for _ in 0..40 {
        vm.refresh(&transport)?;
        if vm.snapshot.display_audio
            && vm.snapshot.display_biome == "pixel-biome"
            && !vm.snapshot.buddy_enabled
        {
            synced = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        synced,
        "Studio settings must propagate through owod config.set -> owo-buddyd"
    );

    // 6. Pack reload routes cleanly through `buddy.pack_reload`.
    vm.pack_reload(&transport)?;

    // 7. Pin toggle switches Studio window level deterministically.
    assert!(!vm.is_pinned);
    assert_eq!(vm.toggle_pin(), WINDOW_LEVEL_FLOATING);
    assert!(vm.is_pinned);
    assert_eq!(vm.toggle_pin(), WINDOW_LEVEL_NORMAL);

    shutdown.store(true, Ordering::Release);
    let _ = handle.join();
    server.stop();
    Ok(())
}

#[test]
fn headless_self_check_and_deleted_display_mode_flag() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("cli-flags")?;
    let daemon_bin = env!("CARGO_BIN_EXE_owo-buddyd");
    let app_bin = env!("CARGO_BIN_EXE_owo-buddy-app");

    // 1. Deleted `--display-mode` CLI flag is rejected fail-closed by both binaries.
    let out_daemon = Command::new(daemon_bin)
        .args(["--display-mode", "boring"])
        .output()?;
    assert!(
        !out_daemon.status.success(),
        "owo-buddyd must reject deleted --display-mode flag"
    );

    let out_app = Command::new(app_bin)
        .args(["--display-mode", "boring"])
        .output()?;
    assert!(
        !out_app.status.success(),
        "owo-buddy-app must reject deleted --display-mode flag"
    );

    // 2. Headless `owo-buddyd --self-check` returns valid JSON with Wave B2 defaults.
    let self_check_root = tmp.path().join("self-check");
    let out = Command::new(daemon_bin)
        .args([
            "--self-check",
            "--buddy-root",
            &self_check_root.to_string_lossy(),
        ])
        .output()?;
    assert!(
        out.status.success(),
        "owo-buddyd --self-check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(parsed["service_id"], json!("buddy"));
    assert_eq!(parsed["buddy_enabled"], json!(false));
    assert_eq!(parsed["display_biome"], json!("slate-dark"));
    assert!(parsed.get("display_mode").is_none());
    assert!(parsed.get("boring_exit_requested").is_none());

    Ok(())
}

#[test]
fn package_buddy_app_script_check_and_binary_bundle() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace_root();
    let script = root.join("scripts").join("package-buddy-app.sh");
    assert!(script.is_file(), "missing {}", script.display());

    // 1. `--check` mode self-test passes cleanly.
    let check_out = Command::new("bash").arg(&script).arg("--check").output()?;
    assert!(
        check_out.status.success(),
        "package-buddy-app.sh --check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&check_out.stdout);
    assert!(
        stdout.contains("ok: validated OwO Buddy.app"),
        "unexpected --check output: {stdout}"
    );

    // 2. `--out <dir> --binary <owo-buddy-app>` produces a valid bundle with the real binary.
    let tmp = TempDir::new("bundle")?;
    let app_bin = env!("CARGO_BIN_EXE_owo-buddy-app");
    let pkg_out = Command::new("bash")
        .arg(&script)
        .args([
            "--out",
            &tmp.path().to_string_lossy(),
            "--binary",
            app_bin,
            "--no-sign",
        ])
        .output()?;
    assert!(
        pkg_out.status.success(),
        "package-buddy-app.sh --out failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&pkg_out.stdout),
        String::from_utf8_lossy(&pkg_out.stderr)
    );

    let bundle_dir = tmp.path().join("OwO Buddy.app");
    assert!(bundle_dir.join("Contents/Info.plist").is_file());
    assert!(bundle_dir.join("Contents/MacOS/owo-buddy-app").is_file());
    assert!(bundle_dir.join("Contents/Resources/AppIcon.icns").is_file());
    assert!(bundle_dir
        .join("Contents/Resources/owo-component.json")
        .is_file());

    let icon_bytes = fs::read(bundle_dir.join("Contents/Resources/AppIcon.icns"))?;
    assert!(
        icon_bytes.starts_with(b"icns"),
        "bundled AppIcon.icns must start with icns header"
    );

    Ok(())
}

#[test]
fn studio_quit_button_layout_and_disconnected_state_invariants(
) -> Result<(), Box<dyn std::error::Error>> {
    let layout = BuddyStudioLayout::default();
    let rail = layout.left_rail();
    let navs = layout.nav_items();
    let pet = layout.dock_pet_button();
    let reload = layout.dock_reload_button();
    let quit = layout.dock_quit_button();

    // Quit button fits strictly inside the left rail and does not overlap nav or sibling dock buttons.
    assert!(quit.x >= rail.x && quit.x + quit.width <= rail.x + rail.width);
    assert!(quit.y >= rail.y && quit.y + quit.height <= rail.y + rail.height);
    assert!(navs[2].y + navs[2].height < pet.y);
    assert!(pet.y + pet.height < reload.y);
    assert!(reload.y + reload.height < quit.y);

    let mut vm = BuddyStudioViewModel::new("~/.owo/buddy".to_owned());
    assert_eq!(vm.connection_state, StudioConnectionState::Connecting);
    assert_eq!(
        vm.status_bar_presentation().rescue_menu_titles()[3],
        "Quit OwO Buddy"
    );
    assert!(vm.status_bar_presentation().tooltip().contains("Connecting"));

    // Polling an unreachable socket transitions cleanly to Disconnected and surfaces the error
    // instead of falling back to misleading `clean-studio` display.
    let missing_sock = PathBuf::from("/tmp").join(format!(
        "ob-missing-{}-{}.sock",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let dead_transport = OwodStudioClient::with_timeout(missing_sock, STUDIO_POLL_TIMEOUT);
    let outcome = step_studio_sync(&dead_transport, || false);
    assert!(
        matches!(outcome, StudioSyncOutcome::Disconnected(_)),
        "expected Disconnected outcome on missing socket, got {outcome:?}"
    );
    vm.apply_sync_outcome(outcome);
    assert_eq!(vm.connection_state, StudioConnectionState::Disconnected);
    assert!(!vm.snapshot.connected);
    assert!(vm.last_error.is_some());
    assert_eq!(
        vm.status_bar_presentation().tooltip(),
        "OwO Buddy — Disconnected from owod"
    );
    assert_eq!(vm.status_badge_text(), "Disconnected from owod");
    assert!(!vm.header_feedback_text().contains("Synced via owod"));
    assert!(!vm.display_biome_label().contains("clean-studio"));
    assert!(vm.display_biome_label().contains("Disconnected"));
    assert!(vm.habitat_status_label().contains("Disconnected"));

    // Switching tabs while disconnected preserves the error banner instead of clearing it.
    vm.select_tab(BuddyStudioTab::Settings);
    assert!(vm.last_error.is_some());

    // Quit works cleanly while disconnected without touching transport.
    assert!(!vm.quit_requested);
    vm.request_quit();
    assert!(vm.quit_requested);
    Ok(())
}

#[test]
fn studio_sync_reconnects_after_owod_restart_and_updates_when_closed(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("reconnect")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;

    let socket_path = tmp.path().join("owod.sock");
    let transport = OwodStudioClient::with_timeout(socket_path.clone(), Duration::from_secs(2));
    let mut vm = BuddyStudioViewModel::new(buddy_root.to_string_lossy().into_owned());
    assert!(!vm.is_visible, "popover starts closed");

    // 1. Start owod #1 with display.biome = "ancient-temple" and BuddyService #1.
    let hub1 = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server1 = HubServer::bind(&socket_path, hub1)?;
    {
        let mut admin = connect_inspector(&socket_path)?;
        let mut set_map = Map::new();
        set_map.insert(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]),
        );
        let _ = admin.call("config.set", set_map)?;
    }

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_service = |sock: &Path, root: &Path, counter: &Arc<AtomicUsize>| {
        counter.fetch_add(1, Ordering::AcqRel);
        let mut svc_cfg = BuddyServiceConfig::new(root.to_path_buf());
        svc_cfg.display_biome = "ancient-temple".to_owned();
        svc_cfg.buddy_enabled = true;
        svc_cfg.active_buddy_id = Some("pincer".to_owned());
        let (svc, _) = match BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new())) {
            Ok(pair) => pair,
            Err(_) => return None,
        };
        let shared = Arc::new(Mutex::new(svc));
        let stop = Arc::new(AtomicBool::new(false));
        let s = sock.to_path_buf();
        let st = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let _ = run_owod_service_loop(&s, shared, st);
        });
        let probe = OwodStudioClient::with_timeout(sock.to_path_buf(), Duration::from_secs(2));
        for _ in 0..80 {
            if probe.is_buddy_registered().unwrap_or(false) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        Some((stop, handle))
    };

    let mut worker1: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)> = None;
    let outcome1 = step_studio_sync(&transport, || {
        worker1 = spawn_service(&socket_path, &buddy_root, &spawn_count);
        worker1.is_some()
    });
    assert!(
        matches!(outcome1, StudioSyncOutcome::Connected(_)),
        "expected Connected on initial owod, got {outcome1:?}"
    );
    assert_eq!(spawn_count.load(Ordering::Acquire), 1);
    vm.apply_sync_outcome(outcome1);
    assert_eq!(vm.connection_state, StudioConnectionState::Connected);
    // Menu-bar tooltip reflects live Buddy state even while popover remains closed (`!vm.is_visible`).
    assert!(vm.status_bar_presentation().tooltip().contains("Pincer"));
    assert!(vm.display_biome_label().contains("ancient-temple"));

    // 2. Stop owod #1 + BuddyService #1 -> sync reports Disconnected and surfaces error.
    if let Some((stop, handle)) = worker1.take() {
        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }
    server1.stop();
    drop(server1);
    let _ = fs::remove_file(&socket_path);

    let outcome_down = step_studio_sync(&transport, || {
        spawn_count.fetch_add(1, Ordering::AcqRel);
        false
    });
    assert!(
        matches!(outcome_down, StudioSyncOutcome::Disconnected(_)),
        "expected Disconnected after owod stop, got {outcome_down:?}"
    );
    vm.apply_sync_outcome(outcome_down);
    assert_eq!(vm.connection_state, StudioConnectionState::Disconnected);
    assert_eq!(
        vm.status_bar_presentation().tooltip(),
        "OwO Buddy — Disconnected from owod"
    );
    assert!(!vm.display_biome_label().contains("clean-studio"));

    // 3. Restart owod #2 on the same socket -> if embedded service spawn fails/aborts,
    // `step_studio_sync` returns Disconnected without calling `fetch_snapshot`.
    let hub2 = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server2 = HubServer::bind(&socket_path, hub2)?;
    let aborted = step_studio_sync(&transport, || false);
    assert!(
        matches!(aborted, StudioSyncOutcome::Disconnected(ref msg) if msg.contains("not yet registered")),
        "expected Disconnected when ensure_embedded_service returns false, got {aborted:?}"
    );

    // Next poll spawns embedded BuddyService and recovers cleanly to Connected.
    let mut worker2: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)> = None;
    let outcome2 = step_studio_sync(&transport, || {
        worker2 = spawn_service(&socket_path, &buddy_root, &spawn_count);
        worker2.is_some()
    });
    assert!(
        matches!(outcome2, StudioSyncOutcome::Connected(_)),
        "expected clean reconnect after owod restart, got {outcome2:?}"
    );
    assert_eq!(spawn_count.load(Ordering::Acquire), 2);
    vm.apply_sync_outcome(outcome2);
    assert_eq!(vm.connection_state, StudioConnectionState::Connected);
    assert!(vm.last_error.is_none());
    assert!(vm.status_bar_presentation().tooltip().contains("Pincer"));

    if let Some((stop, handle)) = worker2.take() {
        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }
    server2.stop();
    Ok(())
}

#[test]
fn studio_stays_online_on_minimal_biome_and_default_config(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(DEFAULT_STUDIO_BIOME, "slate-dark");

    let tmp = TempDir::new("minimal-online")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
    let socket_path = tmp.path().join("owod.sock");

    // Start fresh owod with default minimal clean biome (`slate-dark`, `buddy.enabled = false`).
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    let transport = OwodStudioClient::with_timeout(socket_path.clone(), Duration::from_secs(2));
    let mut worker: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)> = None;
    let outcome = step_studio_sync(&transport, || {
        let svc_cfg = BuddyServiceConfig::new(buddy_root.clone());
        let Ok((svc, _)) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new())) else {
            return false;
        };
        let shared = Arc::new(Mutex::new(svc));
        let stop = Arc::new(AtomicBool::new(false));
        let s = socket_path.clone();
        let st = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let _ = run_owod_service_loop(&s, shared, st);
        });
        let probe = OwodStudioClient::with_timeout(socket_path.clone(), Duration::from_secs(2));
        for _ in 0..80 {
            if probe.is_buddy_registered().unwrap_or(false) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        worker = Some((stop, handle));
        true
    });
    assert!(
        matches!(outcome, StudioSyncOutcome::Connected(_)),
        "Studio must stay online in minimal clean biome (slate-dark), got {outcome:?}"
    );

    let mut vm = BuddyStudioViewModel::new("~/.owo/buddy".to_owned());
    vm.apply_sync_outcome(outcome);
    assert!(!vm.quit_requested);
    assert_eq!(vm.connection_state, StudioConnectionState::Connected);
    assert_eq!(vm.snapshot.display_biome, "slate-dark");
    assert!(!vm.snapshot.buddy_enabled);
    assert!(vm.habitat_status_label().contains("Hidden (slate-dark)"));
    assert!(vm.habitat_status_label().contains("Helper: code"));
    vm.snapshot.buddy_enabled = true;
    assert!(
        vm.habitat_status_label().contains("Inactive (slate-dark)"),
        "buddy_enabled=true on minimal biome must report Inactive, got {}",
        vm.habitat_status_label()
    );

    if let Some((stop, handle)) = worker.take() {
        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }
    server.stop();
    Ok(())
}

#[test]
fn studio_poll_timeout_is_bounded_on_hung_socket() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("hung-sock")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let sock_path = tmp.path().join("hung.sock");
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

    // Accept one connection and hold it open without replying so the client hits its read timeout.
    let accept_thread = thread::spawn(move || {
        if let Ok((_conn, _)) = listener.accept() {
            thread::sleep(Duration::from_millis(1_500));
        }
    });

    let client = OwodStudioClient::with_timeout(sock_path, Duration::from_millis(200));
    let started = Instant::now();
    let res = client.is_buddy_registered();
    let elapsed = started.elapsed();

    assert!(res.is_err(), "expected timeout error on hung socket");
    assert!(
        elapsed < Duration::from_millis(1_200),
        "poll timeout should stay bounded well below 3s, took {elapsed:?}"
    );

    let _ = accept_thread.join();
    Ok(())
}

#[test]
fn studio_biome_palette_filter_one_click_toggle_fleet_health_and_minimal_focus(
) -> Result<(), Box<dyn std::error::Error>> {
    use owo_buddyd::{
        BuddyStudioPalette, FleetHealthSummary, PublishedBiomePalette,
        should_close_on_status_click, summarize_fleet_health,
    };

    // 1. Default snapshot starts with an empty biome list (no fabricated non-pack entries).
    assert!(
        owo_buddyd::BuddyStudioSnapshot::default()
            .available_biomes
            .is_empty(),
        "default snapshot must not fabricate clean-studio/pixel-biome entries"
    );

    // 2. Live biome palette varies dynamically across pixel AND minimal clean biomes (incl. high-contrast).
    let temple = BuddyStudioPalette::for_biome("ancient-temple");
    let space = BuddyStudioPalette::for_biome("space");
    let sakura = BuddyStudioPalette::for_biome("sakura-shrine");
    let slate = BuddyStudioPalette::for_biome("slate-dark");
    let graphite = BuddyStudioPalette::for_biome("graphite");
    let paper = BuddyStudioPalette::for_biome("paper-light");
    let nord = BuddyStudioPalette::for_biome("nord-clean");
    let hc = BuddyStudioPalette::for_biome("high-contrast");
    assert_ne!(temple.accent, space.accent);
    assert_ne!(space.accent, sakura.accent);
    assert_ne!(temple.root_bg, space.root_bg);
    assert_eq!(slate.biome_label, "SLATE DARK");
    assert_eq!(graphite.biome_label, "GRAPHITE");
    assert_eq!(paper.biome_label, "PAPER LIGHT");
    assert_eq!(nord.biome_label, "NORD CLEAN");
    assert_eq!(hc.biome_label, "HIGH CONTRAST");
    assert_eq!(hc.root_bg, (0, 0, 0));
    assert_eq!(hc.text, (255, 255, 255));
    assert_eq!(hc.accent, (0xFF, 0xD6, 0x0A));
    assert!(paper.is_light(), "paper-light must trigger light AppKit appearance");
    assert!(!slate.is_light());
    assert!(!graphite.is_light());
    assert!(!nord.is_light());
    assert!(!hc.is_light());
    assert!(!temple.is_light());
    assert_ne!(slate.root_bg, paper.root_bg);
    assert_ne!(slate.accent, nord.accent);

    // 2b. P3.3 counterexample: custom minimal biome pack (`mode: "boring"`, `show_habitat: false`,
    // `buddy.enabled: true`) renders "Habitat: Inactive (custom-minimal)" from published
    // `habitat_active == false` and themes chrome with `custom-minimal` tokens.
    let custom_minimal_pal = PublishedBiomePalette {
        id: "custom-minimal".to_owned(),
        label: "CUSTOM MINIMAL".to_owned(),
        bg_rgb: [0x11, 0x18, 0x27],
        panel_rgb: [0x1F, 0x29, 0x37],
        track_rgb: [0x37, 0x41, 0x51],
        border_rgb: [0x4B, 0x55, 0x63],
        accent_rgb: [0x10, 0xB9, 0x81],
        accent2_rgb: [0x38, 0xBD, 0xF8],
        warn_rgb: [0xF5, 0x9E, 0x0B],
        err_rgb: [0xEF, 0x44, 0x44],
        text_rgb: [0xF9, 0xFA, 0xFB],
        dim_rgb: [0x9C, 0xA3, 0xAF],
    };
    let custom_snap = owo_buddyd::BuddyStudioSnapshot {
        connected: true,
        display_biome: "custom-minimal".to_owned(),
        buddy_enabled: true,
        habitat_active: false,
        active_biome_palette: Some(custom_minimal_pal),
        ..owo_buddyd::BuddyStudioSnapshot::default()
    };
    let mut vm = owo_buddyd::BuddyStudioViewModel::new("studio-fixture".to_owned());
    vm.snapshot = custom_snap;
    vm.connection_state = owo_buddyd::StudioConnectionState::Connected;
    assert!(
        vm.habitat_status_label()
            .starts_with("Habitat: Inactive (custom-minimal)"),
        "expected Inactive habitat status for custom minimal pack, got: {}",
        vm.habitat_status_label()
    );
    assert!(
        vm.display_biome_badge_text()
            .contains("CUSTOM MINIMAL (custom-minimal)"),
        "expected custom biome label in Studio badge, got: {}",
        vm.display_biome_badge_text()
    );
    let resolved_studio_pal = BuddyStudioPalette::for_snapshot(&vm.snapshot);
    assert_eq!(resolved_studio_pal.root_bg, (0x11, 0x18, 0x27));
    assert_eq!(resolved_studio_pal.accent, (0x10, 0xB9, 0x81));

    // 3. 1-click menu-bar toggle predicate: unfocused panel opens/activates on click 1 instead of closing.
    assert!(!should_close_on_status_click(false, false, false, false));
    assert!(!should_close_on_status_click(false, true, false, false));
    assert!(should_close_on_status_click(false, true, true, false));
    assert!(should_close_on_status_click(false, true, false, true));
    assert!(!should_close_on_status_click(true, true, true, true));

    // 4. FleetHealthSummary detects version skew and permissions needing action.
    let health_map = serde_json::json!({
        "build_commit": "aaaa111",
        "services": [
            { "service_id": "mux", "online": true, "build_commit": "aaaa111" },
            { "service_id": "ptyd", "online": true, "build_commit": "aaaa111" },
            { "service_id": "speak", "online": true, "build_commit": "old0000" },
            { "service_id": "harness", "online": true, "build_commit": "🦀βγδεζηθ" },
            { "service_id": "macros", "online": false }
        ]
    });
    let state_entries = vec![
        serde_json::json!({
            "service_id": "updater",
            "key": "status",
            "payload": {
                "installed_commits": {
                    "Core": " aaaa111 ",
                    "SPEAK": "new9999",
                    "harness": "🦀βγδεζηθ"
                }
            }
        }),
        serde_json::json!({
            "service_id": "speak",
            "key": "permissions",
            "payload": {
                "permissions": [
                    { "id": "microphone", "required": true, "status": "denied", "requires_restart": false },
                    { "id": "camera", "required": false, "status": "not_determined", "requires_restart": false }
                ]
            }
        }),
        serde_json::json!({
            "service_id": "hw",
            "key": "permissions",
            "payload": {
                "permissions": [
                    { "id": "input_monitoring", "required": true, "status": "granted", "requires_restart": true }
                ]
            }
        }),
    ];
    let summary = summarize_fleet_health(health_map.as_object(), &state_entries);
    assert_eq!(
        summary,
        FleetHealthSummary {
            owod_ok: true,
            online_daemons: 4,
            total_daemons: 5,
            version_mismatch_count: 1,
            permissions_needing_action: 2,
        }
    );
    assert!(summary.needs_attention());
    let badge = summary.badge_text();
    assert!(badge.contains("owod OK (4/5)"), "badge={badge}");
    assert!(badge.contains("1 version skew"), "badge={badge}");
    assert!(badge.contains("2 perm action"), "badge={badge}");

    // 5. Buddy tab biome badge + Minimal Clean Focus (`display.biome=slate-dark` + `buddy.enabled=false`)
    //    via owod config.set WITHOUT quitting Studio or the Helper daemon.
    let tmp = TempDir::new("minimal-focus")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
    let socket_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    let mut svc_cfg = BuddyServiceConfig::new(buddy_root);
    svc_cfg.display_biome = "space".to_owned();
    svc_cfg.buddy_enabled = true;
    let (svc, _) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new()))?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let stop_svc = Arc::new(AtomicBool::new(false));
    let svc_handle = {
        let sock = socket_path.clone();
        let s = Arc::clone(&shared_svc);
        let st = Arc::clone(&stop_svc);
        thread::spawn(move || run_owod_service_loop(&sock, s, st))
    };

    let transport = OwodStudioClient::with_timeout(socket_path.clone(), Duration::from_secs(2));
    for _ in 0..80 {
        if transport.is_buddy_registered().unwrap_or(false) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    transport.set_config("display.biome", Value::String("space".to_owned()))?;
    transport.set_config("buddy.enabled", Value::Bool(true))?;
    let mut vm = BuddyStudioViewModel::new("~/.owo/buddy".to_owned());
    vm.connection_state = StudioConnectionState::Connected;
    vm.snapshot.display_biome = "space".to_owned();
    vm.snapshot.buddy_enabled = true;
    vm.snapshot.available_biomes = vec!["ancient-temple".to_owned(), "space".to_owned()];
    assert!(vm.display_biome_badge_text().contains("SPACE"));
    assert!(vm.display_biome_badge_text().contains("space"));

    vm.set_minimal_focus_mode(&transport)?;
    assert!(
        !vm.quit_requested,
        "minimal clean focus must keep Studio UI & Helper online"
    );
    assert_eq!(vm.snapshot.display_biome, "slate-dark");
    assert!(!vm.snapshot.buddy_enabled);
    let mut inspector = connect_inspector(&socket_path)?;
    let cfg_after = inspector.call("config.get", Map::new())?;
    assert_eq!(cfg_after["config"]["display.biome"], json!("slate-dark"));
    assert_eq!(cfg_after["config"]["buddy.enabled"], json!(false));

    // 6. Ticket #393: Buddy Studio uses 3 biome-styled hearts with zero Happiness/Energy/Focus XP.
    let status_line = vm.buddy_status_line();
    assert!(!status_line.contains("Happiness"));
    assert!(!status_line.contains("Energy"));
    assert!(!status_line.contains("Focus XP"));
    let (w, h, filled_rgba) =
        owo_buddyd::studio::render_studio_heart_rgba("space", true, 2);
    let (ew, eh, empty_rgba) =
        owo_buddyd::studio::render_studio_heart_rgba("space", false, 2);
    assert_eq!((w, h), (18, 16));
    assert_eq!((ew, eh), (18, 16));
    assert_ne!(filled_rgba, empty_rgba);

    stop_svc.store(true, Ordering::Release);
    let _ = svc_handle.join();
    server.stop();
    Ok(())
}

#[test]
fn summarize_fleet_health_reads_items_and_legacy_permissions_and_frame_commit_key() {
    use owo_buddyd::{FleetHealthSummary, summarize_fleet_health};

    let health_map = serde_json::json!({
        "build_commit": "aaaa111",
        "services": [
            { "service_id": "ptyd", "online": true, "build_commit": "aaaa111" },
            { "service_id": "frame", "online": true, "build_commit": "ffff222" }
        ]
    });
    let state_entries = vec![
        serde_json::json!({
            "service_id": "updater",
            "key": "status",
            "payload": {
                "installed_commits": {
                    "core": "aaaa111",
                    "frame": "ffff222"
                }
            }
        }),
        // Canonical schema_version: 1 payload using "items" (as emitted by hw/macros/speak/frame).
        serde_json::json!({
            "service_id": "frame",
            "key": "permissions",
            "payload": {
                "schema_version": 1,
                "service_id": "frame",
                "gui_capable": true,
                "items": [
                    { "id": "accessibility", "required": true, "status": "denied", "requires_restart": false },
                    { "id": "screen_recording", "required": false, "status": "not_determined", "requires_restart": false },
                    { "id": "automation", "required": true, "status": "granted", "requires_restart": true },
                    { "id": "ok_perm", "required": true, "status": "granted", "requires_restart": false }
                ]
            }
        }),
        // Legacy fallback payload using "permissions".
        serde_json::json!({
            "service_id": "hw",
            "key": "permissions",
            "payload": {
                "permissions": [
                    { "id": "input_monitoring", "required": true, "status": "denied", "requires_restart": false }
                ]
            }
        }),
    ];

    let summary = summarize_fleet_health(health_map.as_object(), &state_entries);
    assert_eq!(
        summary,
        FleetHealthSummary {
            owod_ok: true,
            online_daemons: 3,
            total_daemons: 3,
            version_mismatch_count: 0,
            permissions_needing_action: 3,
        }
    );

    // Frame commit skew is evaluated against installed_commits["frame"], not "core".
    let skewed_entries = vec![serde_json::json!({
        "service_id": "updater",
        "key": "status",
        "payload": {
            "installed_commits": {
                "core": "aaaa111",
                "frame": "eeee999"
            }
        }
    })];
    let skewed = summarize_fleet_health(health_map.as_object(), &skewed_entries);
    assert_eq!(skewed.version_mismatch_count, 1);
}

#[test]
fn summarize_fleet_health_unifies_auth_permissions_local_without_double_counting() {
    use owo_buddyd::summarize_fleet_health;

    let health_map = serde_json::json!({
        "build_commit": "aaaa111",
        "services": [
            { "service_id": "auth", "online": true, "build_commit": "aaaa111" },
            { "service_id": "hw", "online": true, "build_commit": "aaaa111" }
        ]
    });
    let state_entries = vec![
        serde_json::json!({
            "service_id": "hw",
            "key": "permissions",
            "payload": {
                "schema_version": 1,
                "items": [
                    { "id": "input_monitoring", "required": true, "status": "denied", "requires_restart": false }
                ]
            }
        }),
        serde_json::json!({
            "service_id": "speak",
            "key": "permissions",
            "payload": {
                "schema_version": 1,
                "items": [
                    { "id": "microphone", "required": true, "status": "granted", "requires_restart": false },
                    { "id": "optional_probe", "required": false, "status": "not_determined", "requires_restart": false }
                ]
            }
        }),
        serde_json::json!({
            "service_id": "auth",
            "key": "permissions.local",
            "payload": {
                "schema_version": 1,
                "host_id": "local",
                "items": [
                    // Duplicate of hw:permissions input_monitoring (via alias dev.owo.hardware) -> counts once.
                    { "bundle_id": "dev.owo.hardware", "id": "input_monitoring", "status": "denied", "dr_stable": true },
                    // Granted but unstable audited DR -> counts as 1 action.
                    { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": false, "dr_fingerprint": "cdhash:abc" },
                    // Latched folder scope -> counts as 1 action.
                    { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "paused", "latched": true, "dr_stable": true },
                    // Healthy granted permission via real bundle alias -> 0 actions.
                    { "bundle_id": "dev.owo-workshop.owo-speak", "id": "microphone", "status": "granted", "dr_stable": true },
                    // Optional permission marked required: false by speak:permissions -> 0 actions.
                    { "bundle_id": "dev.owo-workshop.owo-speak", "id": "optional_probe", "status": "not_determined", "dr_stable": true }
                ],
                "latched_folders": ["downloads"],
                "bare_daemon_warnings": ["dev.owo.ptyd"]
            }
        }),
    ];

    let summary = summarize_fleet_health(health_map.as_object(), &state_entries);
    // 1 (hw input_monitoring) + 1 (mux code_signing DR) + 1 (documents_folder)
    // + 1 (top-level downloads_folder) + 1 (bare daemon dev.owo.ptyd DR) = 5.
    assert_eq!(summary.permissions_needing_action, 5);
}

#[test]
fn summarize_fleet_health_prefers_authd_fleet_health_projection() {
    use owo_buddyd::summarize_fleet_health;

    let health_map = serde_json::json!({
        "build_commit": "aaaa111",
        "services": [
            { "service_id": "auth", "online": true, "build_commit": "aaaa111" }
        ]
    });
    let state_entries = vec![serde_json::json!({
        "service_id": "auth",
        "key": "fleet.health",
        "payload": {
            "owod_ok": true,
            "online_daemons": 4,
            "total_daemons": 5,
            "version_mismatch_count": 1,
            "permissions_needing_action": 2
        }
    })];
    let summary = summarize_fleet_health(health_map.as_object(), &state_entries);
    assert_eq!(summary.online_daemons, 4);
    assert_eq!(summary.total_daemons, 5);
    assert_eq!(summary.version_mismatch_count, 1);
    assert_eq!(summary.permissions_needing_action, 2);
}

#[test]
fn studio_palette_and_oled_use_canonical_panel_token_and_mixed_version_habitat_fallback() -> Result<(), Box<dyn std::error::Error>> {
    // Verify `panel_rgb` on both OledBiomePalette and PublishedBiomePalette matches `p.panel`
    // (NOT `p.surface`) across all 5 canonical minimal biomes including Variant #16 elevated panels.
    for desc in owo_packs::builtin_minimal_biomes() {
        let oled = owo_buddyd::hw_push::OledBiomePalette::from_descriptor(desc);
        let published = owo_buddyd::PublishedBiomePalette::from_descriptor(desc);
        let expected_panel = desc.palette.panel.to_rgb8();
        assert_eq!(oled.panel_rgb, expected_panel, "OLED panel_rgb mismatch for {}", desc.id);
        assert_eq!(
            published.panel_rgb,
            [expected_panel.0, expected_panel.1, expected_panel.2],
            "PublishedBiomePalette panel_rgb mismatch for {}",
            desc.id
        );
    }

    // Mixed-version backward compat: an older `owo-buddyd` omitting `habitat_active` from
    // `buddy.status` and `buddy.ambient` must still report Habitat Active for pixel biomes
    // rather than coercing `#[serde(default)]` `false` as authoritative.
    let tmp = TempDir::new("mixed-ver-habitat")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let socket_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    {
        let mut admin = connect_inspector(&socket_path)?;
        let mut set_map = Map::new();
        set_map.insert(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]),
        );
        let _ = admin.call("config.set", set_map)?;
    }

    // Publish an older-schema `buddy.ambient` payload that omits `habitat_active` entirely.
    let old_ambient = json!({
        "pack_rev": 1,
        "index_blake3": "0".repeat(64),
        "display_biome": "ancient-temple",
        "buddy_enabled": true,
        "active_buddy_id": "pincer",
        "active_buddy_label": "Pincer",
        "pose": "cozy",
        "animation": "idle",
        "sleeping": false,
        "stats": { "happiness": 80, "energy": 80, "focus_xp": 0, "hearts": 3 },
        "hearts": 3
    });
    let mut mock_buddy = CtlClient::connect_with_policy(
        &socket_path,
        Duration::from_secs(2),
        &PeerAuthPolicy::default(),
    )?;
    let pid = std::process::id().max(1);
    let _ = mock_buddy.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some("buddy".to_owned()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("legacy-buddy-{pid}"),
        },
        capabilities: vec!["commands".into(), "state".into()],
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;
    let reg = owo_ctl::RegisterParams {
        service_id: BUDDY_SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        abilities: owo_buddyd::build_ability_manifest(),
        capabilities: vec!["commands".into(), "state".into()],
        pid,
        host_id: None,
        extra: Map::new(),
    };
    if let Value::Object(reg_map) = serde_json::to_value(&reg)? {
        let _ = mock_buddy.call("service.register", reg_map)?;
    }
    let mut sp = Map::new();
    sp.insert("service_id".into(), json!(BUDDY_SERVICE_ID));
    sp.insert("key".into(), json!("buddy.ambient"));
    sp.insert("payload".into(), old_ambient);
    let _ = mock_buddy.call("state.publish", sp)?;
    let mut mock_stream = mock_buddy.into_inner();
    mock_stream.set_read_timeout(Some(Duration::from_millis(50)))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let responder = thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            if let Ok(owo_ctl::Envelope::Req { id, method, params }) =
                owo_ctl::read_frame(&mut mock_stream, MAX_FRAME_BYTES)
            {
                if method == "service.call" {
                    let cmd = params
                        .get("action")
                        .or_else(|| params.get("command"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let payload = match cmd {
                        "status" | "buddy.status" => json!({
                            "display_biome": "ancient-temple",
                            "buddy_enabled": true,
                            "active_buddy_id": "pincer"
                        }),
                        "list" | "buddy.list" => json!({ "buddies": [] }),
                        "gear_list" | "buddy.gear_list" => json!({ "gear": [] }),
                        _ => json!({}),
                    };
                    if let Value::Object(result) = payload {
                        let _ = owo_ctl::write_frame(
                            &mut mock_stream,
                            &owo_ctl::Envelope::ResOk { id, result },
                            MAX_FRAME_BYTES,
                        );
                    }
                }
            }
        }
    });

    let client = OwodStudioClient::with_timeout(socket_path.clone(), Duration::from_secs(2));
    let snap = client.fetch_snapshot()?;
    stop.store(true, Ordering::Release);
    let _ = responder.join();
    server.stop();

    assert_eq!(snap.display_biome, "ancient-temple");
    assert!(
        snap.habitat_active,
        "older daemon omitting habitat_active must fall back to true for pixel biome 'ancient-temple'"
    );
    Ok(())
}
