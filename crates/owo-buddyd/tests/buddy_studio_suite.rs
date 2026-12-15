//! Integration tests for `OwO Buddy.app` Studio UI, Control parity, Boring mode exit, and packaging.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use owo_buddyd::studio::{
    render_pixel_head_template_rgba, BuddyStatusBarPresentation, BuddyStudioLayout,
    BuddyStudioTab, BuddyStudioViewModel, OwodStudioClient, StudioControlTransport,
    BUDDY_APP_BUNDLE_NAME, WINDOW_LEVEL_FLOATING, WINDOW_LEVEL_NORMAL,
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

    // Seed display.mode = "fun" before starting BuddyService.
    {
        let mut admin = connect_inspector(&socket_path)?;
        let mut set_map = Map::new();
        set_map.insert(
            "entries".into(),
            json!([
                { "key": "display.mode", "value": "fun" },
                { "key": "buddy.enabled", "value": true }
            ]),
        );
        let _ = admin.call("config.set", set_map)?;
    }

    let mut svc_cfg = BuddyServiceConfig::new(buddy_root.clone());
    svc_cfg.display_mode = "fun".to_owned();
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
fn headless_and_boring_mode_exit_cleanly() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("boring-exit")?;
    let daemon_bin = env!("CARGO_BIN_EXE_owo-buddyd");
    let app_bin = env!("CARGO_BIN_EXE_owo-buddy-app");

    // 1. Headless `owo-buddyd` in Boring mode exits 0 with zero files created.
    let daemon_boring_root = tmp.path().join("daemon-boring");
    let out = Command::new(daemon_bin)
        .args([
            "--display-mode",
            "boring",
            "--buddy-root",
            &daemon_boring_root.to_string_lossy(),
        ])
        .output()?;
    assert!(
        out.status.success(),
        "owo-buddyd boring exit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !daemon_boring_root.exists(),
        "clean Boring mode must leave zero disk footprint for owo-buddyd"
    );

    // 2. Standalone `owo-buddy-app` in Boring mode also exits 0 with zero files created.
    let app_boring_root = tmp.path().join("app-boring");
    let out = Command::new(app_bin)
        .args([
            "--display-mode",
            "boring",
            "--buddy-root",
            &app_boring_root.to_string_lossy(),
        ])
        .output()?;
    assert!(
        out.status.success(),
        "owo-buddy-app boring exit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !app_boring_root.exists(),
        "clean Boring mode must leave zero disk footprint for owo-buddy-app"
    );

    // 3. Headless `owo-buddyd --self-check` still returns valid JSON status.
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
        .args(["--out", &tmp.path().to_string_lossy(), "--binary", app_bin])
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
