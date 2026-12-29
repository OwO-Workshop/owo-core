//! Integration tests for `OwO Buddy.app` Studio UI, Control parity, minimal-biome focus, and packaging.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_buddyd::studio::{
    render_pixel_head_template_rgba, BuddyStatusBarPresentation, BuddyStudioLayout, BuddyStudioTab,
    BuddyStudioViewModel, StudioCommand, StudioConnectionState, StudioControlSession,
    StudioSessionConfig, StudioSessionUpdate, StudioSyncOutcome, BUDDY_APP_BUNDLE_NAME,
    DEFAULT_STUDIO_BIOME, STUDIO_POLL_TIMEOUT, WINDOW_LEVEL_FLOATING, WINDOW_LEVEL_NORMAL,
};
use owo_buddyd::{
    run_owod_service_loop, BrainKind, BuddyDb, BuddyService, BuddyServiceConfig, CareAction,
    BUDDY_DB_FILENAME, BUDDY_SERVICE_ID, STATE_KEY_AMBIENT,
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

type WorkerHandle = (Arc<AtomicBool>, thread::JoinHandle<()>);
type SharedWorkerList = Arc<Mutex<Vec<WorkerHandle>>>;
type SharedWorkerSlot = Arc<Mutex<Option<WorkerHandle>>>;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn test_session_config(socket_path: &Path) -> StudioSessionConfig {
    StudioSessionConfig::new(socket_path.to_path_buf())
        .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
        .with_reconnect_backoff(Duration::from_millis(50))
}

fn wait_for_update_matching<F>(
    session: &StudioControlSession,
    rev: &mut u64,
    timeout: Duration,
    mut predicate: F,
) -> Result<StudioSessionUpdate, Box<dyn std::error::Error>>
where
    F: FnMut(&StudioSessionUpdate) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if let Some(upd) = session.wait_for_update(rev, remaining.min(Duration::from_millis(100))) {
            if predicate(&upd) {
                return Ok(upd);
            }
        }
    }
    Err("timed out waiting for matching StudioControlSession update".into())
}

fn wait_for_connected_update(
    session: &StudioControlSession,
    rev: &mut u64,
    timeout: Duration,
) -> Result<StudioSessionUpdate, Box<dyn std::error::Error>> {
    wait_for_update_matching(session, rev, timeout, |u| {
        matches!(u.outcome, StudioSyncOutcome::Connected(_))
    })
}

fn wait_for_disconnected_update(
    session: &StudioControlSession,
    rev: &mut u64,
    timeout: Duration,
) -> Result<StudioSessionUpdate, Box<dyn std::error::Error>> {
    wait_for_update_matching(session, rev, timeout, |u| {
        matches!(u.outcome, StudioSyncOutcome::Disconnected(_))
    })
}

fn spawn_mock_buddy(
    socket_path: &Path,
    instance_prefix: &str,
    initial_ambient: Option<Value>,
    status_payload: Value,
) -> Result<(Arc<AtomicBool>, thread::JoinHandle<()>), Box<dyn std::error::Error>> {
    let mut mock_buddy = CtlClient::connect_with_policy(
        socket_path,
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
            instance_id: format!("{instance_prefix}-{pid}"),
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
    if let Some(ambient) = initial_ambient {
        let mut sp = Map::new();
        sp.insert("service_id".into(), json!(BUDDY_SERVICE_ID));
        sp.insert("key".into(), json!("buddy.ambient"));
        sp.insert("payload".into(), ambient);
        let _ = mock_buddy.call("state.publish", sp)?;
    }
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
                        "status" | "buddy.status" => status_payload.clone(),
                        "list" | "buddy.list" => json!({ "buddies": [], "gear": [] }),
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
    Ok((stop, responder))
}

fn run_studio_cmd(
    session: &StudioControlSession,
    vm: &mut BuddyStudioViewModel,
    cmd: StudioCommand,
    timeout: Duration,
) -> Result<StudioSessionUpdate, Box<dyn std::error::Error>> {
    let cmd_id = vm.dispatch_command(session, cmd)?;
    let upd = session.wait_for_command(cmd_id, timeout)?;
    vm.apply_session_update(upd.clone());
    Ok(upd)
}

fn resolve_owo_cli_bin() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let buddyd_bin = PathBuf::from(env!("CARGO_BIN_EXE_owo-buddyd"));
    let parent = buddyd_bin
        .parent()
        .ok_or("missing parent dir for owo-buddyd binary")?;
    let sibling = parent.join("owo");
    if sibling.is_file() {
        return Ok(sibling);
    }
    let mut build_args = vec!["build", "--locked", "--bin", "owo"];
    if parent.file_name().and_then(|n| n.to_str()) == Some("release") {
        build_args.push("--release");
    }
    let cargo = env!("CARGO");
    let status = Command::new(cargo)
        .current_dir(workspace_root())
        .args(&build_args)
        .status()?;
    if !status.success() || !sibling.is_file() {
        return Err(format!("failed to build owo CLI binary at {}", sibling.display()).into());
    }
    Ok(sibling)
}

fn invoke_owo_cli_buddy(
    owo_bin: &Path,
    socket_path: &Path,
    owo_home: &Path,
    action: &str,
    payload: &Value,
) -> Result<(bool, String), Box<dyn std::error::Error>> {
    let out = Command::new(owo_bin)
        .args(["buddy", action, "--json", &payload.to_string()])
        .env("OWO_CTL_SOCK", socket_path)
        .env("OWO_HOME", owo_home)
        .env("OWO_LAUNCHCTL", "forbid")
        .env("OWO_APP_LAUNCH", "forbid")
        .output()?;
    if out.status.success() {
        Ok((true, String::from_utf8(out.stdout)?.trim().to_owned()))
    } else {
        Ok((false, String::from_utf8(out.stderr)?.trim().to_owned()))
    }
}

fn invoke_owo_mcp_buddy(
    owo_bin: &Path,
    socket_path: &Path,
    owo_home: &Path,
    action: &str,
    payload: &Value,
) -> Result<(bool, String), Box<dyn std::error::Error>> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": format!("owo_buddy_{action}"),
            "arguments": payload
        }
    });
    let mut child = Command::new(owo_bin)
        .arg("mcp")
        .env("OWO_CTL_SOCK", socket_path)
        .env("OWO_HOME", owo_home)
        .env("OWO_LAUNCHCTL", "forbid")
        .env("OWO_APP_LAUNCH", "forbid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        writeln!(stdin, "{req}")?;
    }
    let out = child.wait_with_output()?;
    let stdout = String::from_utf8(out.stdout)?;
    let reply = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v.get("id") == Some(&json!(1)))
        .ok_or_else(|| {
            format!(
                "missing MCP response id=1; stdout={stdout:?} stderr={:?}",
                String::from_utf8_lossy(&out.stderr)
            )
        })?;
    if let Some(err) = reply.get("error") {
        return Ok((false, err.to_string()));
    }
    let result = &reply["result"];
    let text = result["content"][0]["text"]
        .as_str()
        .ok_or("MCP response missing content[0].text")?;
    let is_err = result["isError"].as_bool().unwrap_or(false);
    Ok((!is_err, text.to_owned()))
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

    // Connect persistent StudioControlSession and wait for initial synced snapshot.
    let session = StudioControlSession::start(
        StudioSessionConfig::new(socket_path.clone())
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
            .with_reconnect_backoff(Duration::from_millis(50)),
    )?;
    let mut rev = 0;
    let initial = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;

    let mut vm = BuddyStudioViewModel::new(buddy_root.to_string_lossy().into_owned());
    vm.apply_session_update(initial);
    assert!(vm.snapshot.connected);
    assert_eq!(vm.snapshot.active_buddy_id, "pincer");
    assert!(vm.snapshot.buddies.iter().any(|b| b.id == "nori"));
    assert!(vm.snapshot.gear.iter().any(|g| g.id == "wizard-hat"));

    // 1. Buddy selection routes through `owod` (`buddy.select`) and updates independent Control view.
    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::SelectBuddy("nori".into()),
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
    assert_eq!(vm.snapshot.active_buddy_id, "nori");
    let mut inspector = connect_inspector(&socket_path)?;
    let status_after_select = call_buddy_rpc(&mut inspector, "status", Map::new())?;
    assert_eq!(status_after_select["active_buddy_id"], json!("nori"));

    // 2. Hat/Gear equip and unequip route through `owod` (`buddy.equip`).
    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::EquipGear {
            slot: "hat".into(),
            gear_id: Some("wizard-hat".into()),
        },
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
    assert_eq!(
        vm.snapshot.equipped_gear.get("hat").map(String::as_str),
        Some("wizard-hat")
    );
    let list_after_equip = call_buddy_rpc(&mut inspector, "list", Map::new())?;
    assert_eq!(list_after_equip["equipped_gear"]["hat"], json!("wizard-hat"));

    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::EquipGear {
            slot: "hat".into(),
            gear_id: None,
        },
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
    assert!(!vm.snapshot.equipped_gear.contains_key("hat"));

    // 3. Care action routes through `owod` (`buddy.care`) and updates live quip/pose projection.
    let before_happiness = vm.snapshot.stats.happiness;
    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::Care(CareAction::Pet),
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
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

    // 4. Brain switch routes through single `buddy.set_brain` RPC (owner persists hub `config_kv`).
    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::SetBrain(BrainKind::Off),
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
    assert_eq!(vm.snapshot.brain, BrainKind::Off);
    let status_off = call_buddy_rpc(&mut inspector, "status", Map::new())?;
    assert_eq!(status_off["brain"], json!("off"));
    let cfg_off = inspector.call("config.get", Map::new())?;
    assert_eq!(cfg_off["config"]["buddy.brain"], json!("off"));

    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::SetBrain(BrainKind::Code),
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
    assert_eq!(vm.snapshot.brain, BrainKind::Code);

    // 5. Settings backed by `~/.owo/` route through `owod` (`config.set`) and converge via reactive watch.
    let _ = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::SetConfigBatch(vec![
            ("display.audio".into(), json!(true)),
            ("display.biome".into(), json!("pixel-biome")),
            ("buddy.enabled".into(), json!(false)),
        ]),
        Duration::from_secs(3),
    )?;

    let sync_deadline = Instant::now() + Duration::from_secs(3);
    let mut synced = false;
    while Instant::now() < sync_deadline {
        if vm.snapshot.display_audio
            && vm.snapshot.display_biome == "pixel-biome"
            && !vm.snapshot.buddy_enabled
            && !vm.snapshot.has_saved_running_drift()
        {
            synced = true;
            break;
        }
        if let Some(next_upd) = session.wait_for_update(&mut rev, Duration::from_millis(50)) {
            vm.apply_session_update(next_upd);
        }
    }
    assert!(
        synced,
        "Studio settings must propagate through owod config.set -> owo-buddyd -> state.watch"
    );

    // 6. Pack reload routes cleanly through `buddy.pack_reload`, reusing the exact same 1 connection.
    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::PackReload,
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
    assert_eq!(
        session.connect_count(),
        1,
        "entire multi-mutation Studio roundtrip must reuse 1 persistent owod.sock connection"
    );

    // 7. Pin toggle switches Studio window level deterministically.
    assert!(!vm.is_pinned);
    assert_eq!(vm.toggle_pin(), WINDOW_LEVEL_FLOATING);
    assert!(vm.is_pinned);
    assert_eq!(vm.toggle_pin(), WINDOW_LEVEL_NORMAL);

    drop(session);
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

    // Connecting to an unreachable socket transitions cleanly to Disconnected and surfaces the error
    // instead of falling back to misleading `clean-studio` display.
    let missing_sock = PathBuf::from("/tmp").join(format!(
        "ob-missing-{}-{}.sock",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let dead_session = StudioControlSession::start(
        StudioSessionConfig::new(missing_sock)
            .with_timeouts(STUDIO_POLL_TIMEOUT, STUDIO_POLL_TIMEOUT)
            .with_reconnect_backoff(Duration::from_millis(100)),
    )?;
    let mut rev = 0;
    let update = wait_for_disconnected_update(&dead_session, &mut rev, Duration::from_secs(2))?;
    drop(dead_session);
    vm.apply_session_update(update);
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
    let allow_spawn = Arc::new(AtomicBool::new(true));
    let active_workers: SharedWorkerList = Arc::new(Mutex::new(Vec::new()));

    let ensure_sock = socket_path.clone();
    let ensure_root = buddy_root.clone();
    let ensure_counter = Arc::clone(&spawn_count);
    let ensure_allow = Arc::clone(&allow_spawn);
    let ensure_workers = Arc::clone(&active_workers);
    let session = StudioControlSession::start(
        test_session_config(&socket_path).with_ensure_embedded_service(move |shutdown| {
            if shutdown.load(Ordering::Acquire) || !ensure_allow.load(Ordering::Acquire) {
                return false;
            }
            ensure_counter.fetch_add(1, Ordering::AcqRel);
            let mut svc_cfg = BuddyServiceConfig::new(ensure_root.clone());
            svc_cfg.display_biome = "ancient-temple".to_owned();
            svc_cfg.buddy_enabled = true;
            svc_cfg.active_buddy_id = Some("pincer".to_owned());
            let Ok((svc, _)) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new()))
            else {
                return false;
            };
            let shared = Arc::new(Mutex::new(svc));
            let stop = Arc::new(AtomicBool::new(false));
            let s = ensure_sock.clone();
            let st = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let _ = run_owod_service_loop(&s, shared, st);
            });
            if let Ok(mut guard) = ensure_workers.lock() {
                guard.push((stop, handle));
            }
            true
        }),
    )?;

    let mut rev = 0;
    let upd1 = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    assert_eq!(spawn_count.load(Ordering::Acquire), 1);
    assert_eq!(session.connect_count(), 1);
    vm.apply_session_update(upd1);
    assert_eq!(vm.connection_state, StudioConnectionState::Connected);
    // Menu-bar tooltip reflects live Buddy state even while popover remains closed (`!vm.is_visible`).
    assert!(vm.status_bar_presentation().tooltip().contains("Pincer"));
    assert!(vm.display_biome_label().contains("ancient-temple"));

    // 2. Stop owod #1 + BuddyService #1 -> session reports Disconnected and surfaces error.
    allow_spawn.store(false, Ordering::Release);
    if let Ok(mut guard) = active_workers.lock() {
        for (stop, handle) in guard.drain(..) {
            stop.store(true, Ordering::Release);
            let _ = handle.join();
        }
    }
    server1.stop();
    drop(server1);
    let _ = fs::remove_file(&socket_path);

    let upd_down = wait_for_disconnected_update(&session, &mut rev, Duration::from_secs(3))?;
    vm.apply_session_update(upd_down);
    assert_eq!(vm.connection_state, StudioConnectionState::Disconnected);
    assert_eq!(
        vm.status_bar_presentation().tooltip(),
        "OwO Buddy — Disconnected from owod"
    );
    assert!(!vm.display_biome_label().contains("clean-studio"));

    // 3. Restart owod #2 on the same socket -> while ensure_embedded_service returns false,
    // session stays Disconnected ("not yet registered").
    let hub2 = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server2 = HubServer::bind(&socket_path, hub2)?;
    let _ = session.enqueue(StudioCommand::Refresh)?;
    let _ = wait_for_update_matching(&session, &mut rev, Duration::from_secs(3), |u| {
        matches!(u.outcome, StudioSyncOutcome::Disconnected(ref msg) if msg.contains("not yet registered"))
    })?;

    // Next sync spawns embedded BuddyService #2 and recovers cleanly to Connected on the single session.
    allow_spawn.store(true, Ordering::Release);
    let _ = session.enqueue(StudioCommand::Refresh)?;
    let upd2 = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    assert_eq!(spawn_count.load(Ordering::Acquire), 2);
    assert_eq!(session.connect_count(), 2);
    vm.apply_session_update(upd2);
    assert_eq!(vm.connection_state, StudioConnectionState::Connected);
    assert!(vm.last_error.is_none());
    assert!(vm.status_bar_presentation().tooltip().contains("Pincer"));

    drop(session);
    if let Ok(mut guard) = active_workers.lock() {
        for (stop, handle) in guard.drain(..) {
            stop.store(true, Ordering::Release);
            let _ = handle.join();
        }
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

    let worker_slot: SharedWorkerSlot = Arc::new(Mutex::new(None));
    let ensure_slot = Arc::clone(&worker_slot);
    let ensure_sock = socket_path.clone();
    let ensure_root = buddy_root.clone();
    let session = StudioControlSession::start(
        test_session_config(&socket_path).with_ensure_embedded_service(move |_| {
            let svc_cfg = BuddyServiceConfig::new(ensure_root.clone());
            let Ok((svc, _)) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new()))
            else {
                return false;
            };
            let shared = Arc::new(Mutex::new(svc));
            let stop = Arc::new(AtomicBool::new(false));
            let s = ensure_sock.clone();
            let st = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let _ = run_owod_service_loop(&s, shared, st);
            });
            if let Ok(mut guard) = ensure_slot.lock() {
                *guard = Some((stop, handle));
            }
            true
        }),
    )?;
    let mut rev = 0;
    let upd = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;

    let mut vm = BuddyStudioViewModel::new("~/.owo/buddy".to_owned());
    vm.apply_session_update(upd);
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

    drop(session);
    if let Ok(mut guard) = worker_slot.lock() {
        if let Some((stop, handle)) = guard.take() {
            stop.store(true, Ordering::Release);
            let _ = handle.join();
        }
    }
    server.stop();
    Ok(())
}

#[test]
fn studio_enqueue_is_non_blocking_on_hung_socket() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("hung-sock")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let sock_path = tmp.path().join("hung.sock");
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

    // Accept connections and hold them open without replying so the background worker hits its
    // bounded connect timeout while the UI caller thread stays completely non-blocking.
    let stop_accept = Arc::new(AtomicBool::new(false));
    let stop_accept_c = Arc::clone(&stop_accept);
    listener.set_nonblocking(true)?;
    let accept_thread = thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_accept_c.load(Ordering::Acquire) {
            if let Ok((conn, _)) = listener.accept() {
                held.push(conn);
            }
            thread::sleep(Duration::from_millis(10));
        }
        drop(held);
    });

    let session = StudioControlSession::start(
        StudioSessionConfig::new(sock_path)
            .with_timeouts(Duration::from_millis(200), Duration::from_millis(200))
            .with_reconnect_backoff(Duration::from_millis(200)),
    )?;
    // Allow worker thread to enter connect/handshake against the hung listener.
    thread::sleep(Duration::from_millis(30));

    // Enqueue 5 commands against the hung socket: all must enqueue in < 5 ms and batch-fail within
    // ~1x connect_timeout instead of stalling 5x connect_timeout (`Correctness #14`).
    let started = Instant::now();
    let _c1 = session.enqueue(StudioCommand::Care(CareAction::Pet))?;
    let _c2 = session.enqueue(StudioCommand::Care(CareAction::Pet))?;
    let _c3 = session.enqueue(StudioCommand::Care(CareAction::Pet))?;
    let _c4 = session.enqueue(StudioCommand::Care(CareAction::Pet))?;
    let cmd_id = session.enqueue(StudioCommand::Care(CareAction::Pet))?;
    let enqueue_elapsed = started.elapsed();
    assert!(
        enqueue_elapsed < Duration::from_millis(5),
        "5 StudioControlSession::enqueue calls must return in < 5 ms even on a hung socket, took {enqueue_elapsed:?}"
    );

    let wait_started = Instant::now();
    let upd = session.wait_for_command(cmd_id, Duration::from_millis(1_500))?;
    let wait_elapsed = wait_started.elapsed();
    assert!(
        matches!(upd.outcome, StudioSyncOutcome::Disconnected(_)),
        "hung socket command must resolve to Disconnected, got {upd:?}"
    );
    assert!(
        wait_elapsed < Duration::from_millis(1_000),
        "batch-failed hung socket commands must resolve near 1x connect_timeout, took {wait_elapsed:?}"
    );

    drop(session);
    stop_accept.store(true, Ordering::Release);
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

    let mut inspector = connect_inspector(&socket_path)?;
    let mut seed_map = Map::new();
    seed_map.insert(
        "entries".into(),
        json!([
            { "key": "display.biome", "value": "space" },
            { "key": "buddy.enabled", "value": true }
        ]),
    );
    let _ = inspector.call("config.set", seed_map)?;

    let session = StudioControlSession::start(
        StudioSessionConfig::new(socket_path.clone())
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
            .with_reconnect_backoff(Duration::from_millis(50)),
    )?;
    let mut rev = 0;
    let init = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    let mut vm = BuddyStudioViewModel::new("~/.owo/buddy".to_owned());
    vm.apply_session_update(init);
    assert!(vm.display_biome_badge_text().contains("SPACE"));
    assert!(vm.display_biome_badge_text().contains("space"));

    let rev_before = inspector.call("config.get", Map::new())?["config_rev"]
        .as_u64()
        .ok_or("missing config_rev before minimal focus")?;
    let upd = run_studio_cmd(
        &session,
        &mut vm,
        StudioCommand::SetMinimalFocusMode,
        Duration::from_secs(3),
    )?;
    assert!(upd.command_error.is_none());
    assert!(
        !vm.quit_requested,
        "minimal clean focus must keep Studio UI & Helper online"
    );
    let cfg_after = inspector.call("config.get", Map::new())?;
    assert_eq!(cfg_after["config"]["display.biome"], json!("slate-dark"));
    assert_eq!(cfg_after["config"]["buddy.enabled"], json!(false));
    assert_eq!(
        cfg_after["config_rev"].as_u64(),
        Some(rev_before + 1),
        "SetMinimalFocusMode must commit both keys in one atomic config.set batch (+1 config_rev)"
    );

    // Wait for `owo-buddyd` to apply the atomic config change and push live state back.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && (vm.snapshot.display_biome != "slate-dark" || vm.snapshot.buddy_enabled)
    {
        if let Some(next_upd) = session.wait_for_update(&mut rev, Duration::from_millis(50)) {
            vm.apply_session_update(next_upd);
        }
    }
    assert_eq!(vm.snapshot.display_biome, "slate-dark");
    assert!(!vm.snapshot.buddy_enabled);

    // 6. Ticket #393: Buddy Studio uses 3 biome-styled hearts with zero Happiness/Energy/Focus XP.
    let status_line = vm.buddy_status_line();
    assert!(!status_line.contains("Happiness"));
    assert!(!status_line.contains("Energy"));
    assert!(!status_line.contains("Focus XP"));
    let (w, h, filled_rgba) = owo_buddyd::studio::render_studio_heart_rgba("space", true, 2);
    let (ew, eh, empty_rgba) = owo_buddyd::studio::render_studio_heart_rgba("space", false, 2);
    assert_eq!((w, h), (18, 16));
    assert_eq!((ew, eh), (18, 16));
    assert_ne!(filled_rgba, empty_rgba);

    drop(session);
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
    let (stop, responder) = spawn_mock_buddy(
        &socket_path,
        "legacy-buddy",
        Some(old_ambient),
        json!({
            "display_biome": "ancient-temple",
            "buddy_enabled": true,
            "active_buddy_id": "pincer"
        }),
    )?;

    let session = StudioControlSession::start(test_session_config(&socket_path))?;
    let mut rev = 0;
    let upd = wait_for_connected_update(&session, &mut rev, Duration::from_secs(3))?;
    let StudioSyncOutcome::Connected(snap) = upd.outcome else {
        return Err("expected Connected snapshot".into());
    };
    drop(session);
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

#[test]
fn fetch_snapshot_preserves_running_status_when_saved_config_drifts(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("drift-honesty")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let socket_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    // Saved hub config has moved to "space", while the live buddy process is still running "ancient-temple".
    {
        let mut admin = connect_inspector(&socket_path)?;
        let mut set_map = Map::new();
        set_map.insert(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "space" },
                { "key": "buddy.enabled", "value": false },
                { "key": "display.audio", "value": true }
            ]),
        );
        let _ = admin.call("config.set", set_map)?;
    }

    let (stop, responder) = spawn_mock_buddy(
        &socket_path,
        "drift-buddy",
        None,
        json!({
            "display_biome": "ancient-temple",
            "buddy_enabled": true,
            "habitat_active": true,
            "audio": { "display_audio_enabled": false },
            "active_buddy_id": "pincer"
        }),
    )?;

    let session = StudioControlSession::start(test_session_config(&socket_path))?;
    let mut rev = 0;
    let upd = wait_for_connected_update(&session, &mut rev, Duration::from_secs(3))?;
    let StudioSyncOutcome::Connected(snap) = upd.outcome else {
        return Err("expected Connected snapshot".into());
    };
    drop(session);
    stop.store(true, Ordering::Release);
    let _ = responder.join();
    server.stop();

    assert_eq!(
        snap.display_biome, "ancient-temple",
        "snapshot must reflect live running display_biome instead of overwriting with saved config"
    );
    assert!(snap.buddy_enabled, "snapshot must reflect live buddy_enabled");
    assert!(
        !snap.display_audio,
        "snapshot must reflect live display_audio"
    );
    assert_eq!(snap.saved_config.display_biome.as_deref(), Some("space"));
    assert_eq!(snap.saved_config.buddy_enabled, Some(false));
    assert_eq!(snap.saved_config.display_audio, Some(true));
    assert!(snap.has_saved_running_drift());
    Ok(())
}

#[test]
fn studio_session_reuses_single_connection_across_five_mutations_and_atomic_batch_rollback(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("single-conn-5")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
    write_test_buddy_pack(&buddy_root, "nori", "Nori")?;
    write_test_gear_pack(&buddy_root, "wizard-hat", "Wizard Hat", "hat")?;

    let socket_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    let mut inspector = connect_inspector(&socket_path)?;
    {
        let mut set_map = Map::new();
        set_map.insert(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]),
        );
        let _ = inspector.call("config.set", set_map)?;
    }

    let mut svc_cfg = BuddyServiceConfig::new(buddy_root);
    svc_cfg.display_biome = "ancient-temple".to_owned();
    svc_cfg.buddy_enabled = true;
    svc_cfg.active_buddy_id = Some("pincer".to_owned());
    let (svc, _) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new()))?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let stop_svc = Arc::new(AtomicBool::new(false));
    let svc_handle = {
        let sock = socket_path.clone();
        let s = Arc::clone(&shared_svc);
        let st = Arc::clone(&stop_svc);
        thread::spawn(move || run_owod_service_loop(&sock, s, st))
    };

    let session = StudioControlSession::start(
        StudioSessionConfig::new(socket_path.clone())
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
            .with_reconnect_backoff(Duration::from_millis(50)),
    )?;
    let mut rev = 0;
    let _ = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    assert_eq!(session.connect_count(), 1);

    let rev_before = inspector.call("config.get", Map::new())?["config_rev"]
        .as_u64()
        .ok_or("missing config_rev")?;

    // Enqueue 5 consecutive Studio mutations back-to-back without blocking the caller thread.
    let started = Instant::now();
    let _id1 = session.enqueue(StudioCommand::SelectBuddy("nori".into()))?;
    let _id2 = session.enqueue(StudioCommand::EquipGear {
        slot: "hat".into(),
        gear_id: Some("wizard-hat".into()),
    })?;
    let _id3 = session.enqueue(StudioCommand::Care(CareAction::Pet))?;
    let _id4 = session.enqueue(StudioCommand::SetMinimalFocusMode)?;
    let id5 = session.enqueue(StudioCommand::PackReload)?;
    let enqueue_elapsed = started.elapsed();
    assert!(
        enqueue_elapsed < Duration::from_millis(5),
        "5 consecutive enqueue calls must be non-blocking (< 5 ms), took {enqueue_elapsed:?}"
    );

    let final_upd = session.wait_for_command(id5, Duration::from_secs(4))?;
    assert!(
        final_upd.command_error.is_none(),
        "unexpected command error: {:?}",
        final_upd.command_error
    );
    assert_eq!(
        session.connect_count(),
        1,
        "all 5 consecutive mutations + snapshot refreshes must reuse exactly 1 owod.sock connection"
    );

    let cfg_after_focus = inspector.call("config.get", Map::new())?;
    assert_eq!(
        cfg_after_focus["config_rev"].as_u64(),
        Some(rev_before + 1),
        "SetMinimalFocusMode must commit both keys in 1 atomic config.set batch (+1 config_rev)"
    );
    assert_eq!(
        cfg_after_focus["config"]["display.biome"],
        json!("slate-dark")
    );
    assert_eq!(cfg_after_focus["config"]["buddy.enabled"], json!(false));

    // Atomic batch failure/rollback: a batch with one valid key and one invalid-typed key must
    // reject atomically with zero partial writes and keep the persistent session Connected.
    let bad_batch_id = session.enqueue(StudioCommand::SetConfigBatch(vec![
        ("display.biome".into(), json!("space")),
        ("buddy.enabled".into(), json!("not-a-boolean")),
    ]))?;
    let bad_upd = session.wait_for_command(bad_batch_id, Duration::from_secs(3))?;
    assert!(
        bad_upd.command_error.is_some(),
        "invalid config.set batch must report a command error"
    );
    assert!(
        matches!(bad_upd.outcome, StudioSyncOutcome::Connected(_)),
        "domain validation error must keep the persistent session Connected, got {bad_upd:?}"
    );
    assert_eq!(
        session.connect_count(),
        1,
        "domain validation error must not drop or reconnect the persistent socket"
    );
    let cfg_after_bad = inspector.call("config.get", Map::new())?;
    assert_eq!(
        cfg_after_bad["config_rev"].as_u64(),
        Some(rev_before + 1),
        "failed multi-key batch must not advance config_rev"
    );
    assert_eq!(
        cfg_after_bad["config"]["display.biome"],
        json!("slate-dark"),
        "failed multi-key batch must not partially write display.biome"
    );

    drop(session);
    stop_svc.store(true, Ordering::Release);
    let _ = svc_handle.join();
    server.stop();
    Ok(())
}

#[test]
fn studio_session_reconnects_cleanly_after_hub_restart_during_queued_commands(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("tier3-restart")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
    write_test_buddy_pack(&buddy_root, "nori", "Nori")?;
    let socket_path = tmp.path().join("owod.sock");

    let spawn_buddy = |root: &Path, sock: &Path| -> Result<(Arc<AtomicBool>, thread::JoinHandle<()>), Box<dyn std::error::Error>> {
        let mut svc_cfg = BuddyServiceConfig::new(root.to_path_buf());
        svc_cfg.active_buddy_id = Some("pincer".to_owned());
        let (svc, _) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new()))?;
        let shared = Arc::new(Mutex::new(svc));
        let stop = Arc::new(AtomicBool::new(false));
        let s = sock.to_path_buf();
        let st = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let _ = run_owod_service_loop(&s, shared, st);
        });
        Ok((stop, handle))
    };

    // 1. Start owod #1 + BuddyService #1 + StudioControlSession.
    let hub1 = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server1 = HubServer::bind(&socket_path, hub1)?;
    let (stop1, handle1) = spawn_buddy(&buddy_root, &socket_path)?;

    let session = StudioControlSession::start(
        StudioSessionConfig::new(socket_path.clone())
            .with_timeouts(Duration::from_millis(500), Duration::from_secs(2))
            .with_reconnect_backoff(Duration::from_millis(50)),
    )?;
    let mut rev = 0;
    let _ = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    assert_eq!(session.connect_count(), 1);

    // 2. Stop owod #1 + BuddyService #1 and enqueue a command while offline: caller never blocks.
    stop1.store(true, Ordering::Release);
    let _ = handle1.join();
    server1.stop();
    drop(server1);
    let _ = fs::remove_file(&socket_path);

    let _ = wait_for_disconnected_update(&session, &mut rev, Duration::from_secs(3))?;
    let enqueue_t0 = Instant::now();
    let offline_id = session.enqueue(StudioCommand::Care(CareAction::Pet))?;
    assert!(
        enqueue_t0.elapsed() < Duration::from_millis(5),
        "enqueue during outage must remain non-blocking"
    );
    let offline_upd = session.wait_for_command(offline_id, Duration::from_secs(2))?;
    assert!(
        matches!(offline_upd.outcome, StudioSyncOutcome::Disconnected(_)),
        "offline command must report outage cleanly without hanging, got {offline_upd:?}"
    );

    // 3. Restart owod #2 + BuddyService #2 on the same socket and enqueue SelectBuddy("nori").
    let hub2 = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server2 = HubServer::bind(&socket_path, hub2)?;
    let (stop2, handle2) = spawn_buddy(&buddy_root, &socket_path)?;

    let _ = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    let sel_id = session.enqueue(StudioCommand::SelectBuddy("nori".into()))?;
    let sel_upd = session.wait_for_command(sel_id, Duration::from_secs(3))?;
    assert!(sel_upd.command_error.is_none());
    let StudioSyncOutcome::Connected(snap) = sel_upd.outcome else {
        return Err("expected Connected after hub restart recovery".into());
    };
    assert_eq!(snap.active_buddy_id, "nori");
    assert_eq!(
        session.connect_count(),
        2,
        "session must reconnect cleanly on one fresh background connection after hub restart"
    );

    drop(session);
    stop2.store(true, Ordering::Release);
    let _ = handle2.join();
    server2.stop();
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BuddyParityObservation {
    active_buddy_id: String,
    equipped_hat: Option<String>,
    status_brain: String,
    config_brain: String,
    config_rev_delta: u64,
    db_brain: Option<String>,
    restarted_status_brain: String,
    hearts: u8,
    pose: String,
    quip: Option<String>,
    ledger_count: usize,
    pack_rev_delta: u64,
    has_reloaded_koko: bool,
}

#[derive(Debug, Clone, Copy)]
enum ParitySurface {
    Studio,
    Cli,
    Mcp,
}

impl ParitySurface {
    const fn label(self) -> &'static str {
        match self {
            Self::Studio => "studio",
            Self::Cli => "cli",
            Self::Mcp => "mcp",
        }
    }
}

#[test]
fn tier5_control_parity_studio_cli_mcp_for_buddy_mutations(
) -> Result<(), Box<dyn std::error::Error>> {
    let owo_bin = resolve_owo_cli_bin()?;

    let run_surface = |surface: ParitySurface| -> Result<(BuddyParityObservation, Vec<Value>), Box<dyn std::error::Error>> {
        let tmp = TempDir::new(&format!("t5-{}", surface.label()))?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let hub_root = tmp.path().join("hub");
        let owo_home = tmp.path().join("owo-home");
        fs::create_dir_all(&hub_root)?;
        fs::create_dir_all(&owo_home)?;
        let buddy_root = tmp.path().join("buddy");
        write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
        write_test_buddy_pack(&buddy_root, "nori", "Nori")?;
        write_test_gear_pack(&buddy_root, "wizard-hat", "Wizard Hat", "hat")?;

        let socket_path = tmp.path().join("owod.sock");
        let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
        let mut server = HubServer::bind(&socket_path, hub)?;

        let mut inspector = connect_inspector(&socket_path)?;
        {
            let mut set_map = Map::new();
            set_map.insert(
                "entries".into(),
                json!([
                    { "key": "display.biome", "value": "ancient-temple" },
                    { "key": "buddy.enabled", "value": true },
                    { "key": "buddy.brain", "value": "code" }
                ]),
            );
            let _ = inspector.call("config.set", set_map)?;
        }

        let spawn_buddy = |root: &Path, sock: &Path| -> Result<(Arc<AtomicBool>, thread::JoinHandle<()>), Box<dyn std::error::Error>> {
            let mut svc_cfg = BuddyServiceConfig::new(root.to_path_buf());
            svc_cfg.display_biome = "ancient-temple".to_owned();
            svc_cfg.buddy_enabled = true;
            svc_cfg.active_buddy_id = Some("pincer".to_owned());
            let (svc, _) = BuddyService::new_manual(svc_cfg, Arc::new(UptimeClock::new()))?;
            let shared = Arc::new(Mutex::new(svc));
            let stop = Arc::new(AtomicBool::new(false));
            let s = sock.to_path_buf();
            let st = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let _ = run_owod_service_loop(&s, shared, st);
            });
            Ok((stop, handle))
        };

        let (stop1, handle1) = spawn_buddy(&buddy_root, &socket_path)?;
        let mut ready = false;
        for _ in 0..80 {
            if call_buddy_rpc(&mut inspector, "status", Map::new()).is_ok() {
                ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ready, "buddy did not register for Tier 5 surface {}", surface.label());

        let initial_pack_rev =
            call_buddy_rpc(&mut inspector, "status", Map::new())?["pack_index"]["pack_rev"]
                .as_u64()
                .ok_or("missing initial pack_rev")?;
        let initial_config_rev = inspector.call("config.get", Map::new())?["config_rev"]
            .as_u64()
            .ok_or("missing initial config_rev")?;

        let mut studio_opt = if matches!(surface, ParitySurface::Studio) {
            let s = StudioControlSession::start(test_session_config(&socket_path))?;
            let mut rev = 0;
            let init = wait_for_connected_update(&s, &mut rev, Duration::from_secs(4))?;
            let mut vm = BuddyStudioViewModel::new(buddy_root.to_string_lossy().into_owned());
            vm.apply_session_update(init);
            Some((s, vm))
        } else {
            None
        };

        let mut replies: Vec<Value> = Vec::new();
        let mut invoke = |action: &str,
                          payload: Value,
                          studio_cmd: StudioCommand,
                          expect_ok: bool|
         -> Result<(), Box<dyn std::error::Error>> {
            match surface {
                ParitySurface::Studio => {
                    let Some((ref s, ref mut vm)) = studio_opt else {
                        return Err("missing studio session".into());
                    };
                    let upd = run_studio_cmd(s, vm, studio_cmd, Duration::from_secs(3))?;
                    if expect_ok {
                        assert!(
                            upd.command_error.is_none(),
                            "studio {action} failed unexpectedly: {:?}",
                            upd.command_error
                        );
                    } else {
                        assert!(
                            upd.command_error.is_some(),
                            "studio invalid {action} must fail closed"
                        );
                    }
                }
                ParitySurface::Cli => {
                    let (ok, text) =
                        invoke_owo_cli_buddy(&owo_bin, &socket_path, &owo_home, action, &payload)?;
                    assert_eq!(ok, expect_ok, "CLI {action} ok={ok} text={text}");
                    if expect_ok {
                        replies.push(serde_json::from_str(&text)?);
                    }
                }
                ParitySurface::Mcp => {
                    let (ok, text) =
                        invoke_owo_mcp_buddy(&owo_bin, &socket_path, &owo_home, action, &payload)?;
                    assert_eq!(ok, expect_ok, "MCP {action} ok={ok} text={text}");
                    if expect_ok {
                        replies.push(serde_json::from_str(&text)?);
                    }
                }
            }
            Ok(())
        };

        // 1. Fail-closed invalid inputs produce zero state mutations (`PROG-019`, `PROG-104`).
        //    Note: Studio's `StudioCommand::SetBrain(BrainKind)` and `Care(CareAction)` make
        //    invalid brain/care verbs unrepresentable at compile time, so Studio tests invalid
        //    `buddy.brain` via `SetConfigBatch` while CLI/MCP exercise raw invalid JSON arguments.
        invoke(
            "select",
            json!({"buddy_id": "missing-buddy"}),
            StudioCommand::SelectBuddy("missing-buddy".into()),
            false,
        )?;
        invoke(
            "equip",
            json!({"slot": "hat", "gear_id": "missing-gear"}),
            StudioCommand::EquipGear {
                slot: "hat".into(),
                gear_id: Some("missing-gear".into()),
            },
            false,
        )?;
        invoke(
            "set_brain",
            json!({"brain": "telepathy"}),
            StudioCommand::SetConfigBatch(vec![("buddy.brain".into(), json!("telepathy"))]),
            false,
        )?;
        if !matches!(surface, ParitySurface::Studio) {
            invoke(
                "care",
                json!({"action": "teleport"}),
                StudioCommand::Refresh,
                false,
            )?;
        }

        // Assert ALL rejected calls left owner state, config_rev, and buddy.db untouched.
        let status_after_reject = call_buddy_rpc(&mut inspector, "status", Map::new())?;
        let list_after_reject = call_buddy_rpc(&mut inspector, "list", Map::new())?;
        let cfg_after_reject = inspector.call("config.get", Map::new())?;
        assert_eq!(status_after_reject["active_buddy_id"], json!("pincer"));
        assert_eq!(status_after_reject["brain"], json!("code"));
        assert_eq!(list_after_reject["equipped_gear"], json!({}));
        assert_eq!(cfg_after_reject["config"]["buddy.brain"], json!("code"));
        assert_eq!(
            cfg_after_reject["config_rev"].as_u64(),
            Some(initial_config_rev),
            "rejected calls must not increment config_rev"
        );
        {
            let db = BuddyDb::open_readonly(&buddy_root.join(BUDDY_DB_FILENAME))?;
            assert_eq!(
                db.recent_ledger("pincer", 10)?.len(),
                0,
                "rejected calls must write 0 ledger rows"
            );
        }

        // 2. Valid mutations: select -> equip -> set_brain -> care -> pack_reload.
        invoke(
            "select",
            json!({"buddy_id": "nori"}),
            StudioCommand::SelectBuddy("nori".into()),
            true,
        )?;
        invoke(
            "equip",
            json!({"slot": "hat", "gear_id": "wizard-hat"}),
            StudioCommand::EquipGear {
                slot: "hat".into(),
                gear_id: Some("wizard-hat".into()),
            },
            true,
        )?;
        invoke(
            "set_brain",
            json!({"brain": "off"}),
            StudioCommand::SetBrain(BrainKind::Off),
            true,
        )?;
        invoke(
            "care",
            json!({"action": "pet"}),
            StudioCommand::Care(CareAction::Pet),
            true,
        )?;

        // Add a third buddy pack on disk and trigger `buddy.pack_reload`.
        write_test_buddy_pack(&buddy_root, "koko", "Koko")?;
        invoke("pack_reload", json!({}), StudioCommand::PackReload, true)?;

        if let Some((ref s, _)) = studio_opt {
            assert_eq!(
                s.connect_count(),
                1,
                "Tier 5 Studio replay must use 1 persistent owod.sock connection"
            );
        }

        // Observe independent Control truth across status, list, ambient, config.get, and buddy.db.
        let status = call_buddy_rpc(&mut inspector, "status", Map::new())?;
        let list = call_buddy_rpc(&mut inspector, "list", Map::new())?;
        let cfg = inspector.call("config.get", Map::new())?;
        let mut st_params = Map::new();
        st_params.insert("service_id".into(), json!(BUDDY_SERVICE_ID));
        st_params.insert("key".into(), json!(STATE_KEY_AMBIENT));
        let ambient = inspector.call("state.get", st_params)?["entries"][0]["payload"].clone();

        let (db_brain, ledger_count) = {
            let db = BuddyDb::open_readonly(&buddy_root.join(BUDDY_DB_FILENAME))?;
            let brain = db
                .kv_get("buddy.brain")?
                .and_then(|v| v.as_str().map(ToOwned::to_owned));
            let ledger = db.recent_ledger("nori", 10)?.len();
            (brain, ledger)
        };

        let pack_rev_after = status["pack_index"]["pack_rev"]
            .as_u64()
            .ok_or("missing post-reload pack_rev")?;
        let has_reloaded_koko = list["buddies"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|b| b.get("id") == Some(&json!("koko"))));

        // Restart BuddyService against the SAME hub + buddy.db to verify brain == "off" persists.
        drop(studio_opt);
        stop1.store(true, Ordering::Release);
        let _ = handle1.join();

        let (stop2, handle2) = spawn_buddy(&buddy_root, &socket_path)?;
        let mut ready2 = false;
        for _ in 0..80 {
            if call_buddy_rpc(&mut inspector, "status", Map::new()).is_ok() {
                ready2 = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ready2, "BuddyService #2 failed to restart");
        let restarted_status_brain = call_buddy_rpc(&mut inspector, "status", Map::new())?["brain"]
            .as_str()
            .ok_or("missing restarted brain")?
            .to_owned();

        let config_rev_after = cfg["config_rev"]
            .as_u64()
            .ok_or("missing post-mutation config_rev")?;
        let obs = BuddyParityObservation {
            active_buddy_id: status["active_buddy_id"]
                .as_str()
                .ok_or("missing active_buddy_id")?
                .to_owned(),
            equipped_hat: list["equipped_gear"]["hat"].as_str().map(ToOwned::to_owned),
            status_brain: status["brain"]
                .as_str()
                .ok_or("missing status brain")?
                .to_owned(),
            config_brain: cfg["config"]["buddy.brain"]
                .as_str()
                .ok_or("missing config buddy.brain")?
                .to_owned(),
            config_rev_delta: config_rev_after.saturating_sub(initial_config_rev),
            db_brain,
            restarted_status_brain,
            hearts: u8::try_from(ambient["hearts"].as_u64().ok_or("missing hearts")?)?,
            pose: ambient["pose"].as_str().ok_or("missing pose")?.to_owned(),
            quip: ambient["quip"].as_str().map(ToOwned::to_owned),
            ledger_count,
            pack_rev_delta: pack_rev_after.saturating_sub(initial_pack_rev),
            has_reloaded_koko,
        };

        stop2.store(true, Ordering::Release);
        let _ = handle2.join();
        server.stop();
        Ok((obs, replies))
    };

    let (studio_obs, _) = run_surface(ParitySurface::Studio)?;
    let (cli_obs, cli_replies) = run_surface(ParitySurface::Cli)?;
    let (mcp_obs, mcp_replies) = run_surface(ParitySurface::Mcp)?;

    let expected = BuddyParityObservation {
        active_buddy_id: "nori".to_owned(),
        equipped_hat: Some("wizard-hat".to_owned()),
        status_brain: "off".to_owned(),
        config_brain: "off".to_owned(),
        config_rev_delta: 1,
        db_brain: Some("off".to_owned()),
        restarted_status_brain: "off".to_owned(),
        hearts: 3,
        pose: "happy".to_owned(),
        quip: Some("*purr* thanks!".to_owned()),
        ledger_count: 1,
        pack_rev_delta: 1,
        has_reloaded_koko: true,
    };
    assert_eq!(studio_obs, expected, "Studio observation mismatch");
    assert_eq!(cli_obs, studio_obs, "CLI diverged from Studio");
    assert_eq!(mcp_obs, studio_obs, "MCP diverged from Studio");
    assert_eq!(cli_replies.len(), 5);
    assert_eq!(
        cli_replies, mcp_replies,
        "CLI and MCP JSON replies must match across select/equip/set_brain/care/pack_reload"
    );

    // PROG-104 comparator falsifiability: deliberately divergent observation must fail equality.
    let mut divergent = mcp_obs;
    divergent.config_brain = "code".to_owned();
    assert_ne!(studio_obs, divergent);

    for action in [
        "buddy.select",
        "buddy.equip",
        "buddy.set_brain",
        "buddy.care",
        "buddy.pack_reload",
    ] {
        println!(
            "{}",
            json!({
                "action": action,
                "surfaces": ["studio", "cli", "mcp"],
                "status": "verified",
                "effects_per_intent": 1,
                "divergent_control": "detected"
            })
        );
    }
    Ok(())
}

#[test]
fn studio_session_ignores_unrelated_ptyd_stats_and_mux_config_storms(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("no-storm")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
    let socket_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    let (svc, _) = BuddyService::new_manual(
        BuddyServiceConfig::new(buddy_root),
        Arc::new(UptimeClock::new()),
    )?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let stop_svc = Arc::new(AtomicBool::new(false));
    let svc_handle = {
        let sock = socket_path.clone();
        let s = Arc::clone(&shared_svc);
        let st = Arc::clone(&stop_svc);
        thread::spawn(move || run_owod_service_loop(&sock, s, st))
    };

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_c = Arc::clone(&wake_count);
    let session = StudioControlSession::start(
        test_session_config(&socket_path).with_on_update(move || {
            wake_c.fetch_add(1, Ordering::AcqRel);
        }),
    )?;
    let mut rev = 0;
    let _ = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    thread::sleep(Duration::from_millis(80));
    let wakes_before = wake_count.load(Ordering::Acquire);

    // Publish 20 unrelated `stats` state deltas + unrelated `mux.skin` config writes.
    let mut stats_peer = CtlClient::connect_with_policy(
        &socket_path,
        Duration::from_secs(2),
        &PeerAuthPolicy::default(),
    )?;
    let pid = std::process::id().max(1);
    let _ = stats_peer.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some("stats".to_owned()),
            version: "2.0.0".into(),
            pid,
            instance_id: format!("storm-stats-{pid}"),
        },
        capabilities: vec!["state".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    let reg = owo_ctl::RegisterParams {
        service_id: "stats".to_owned(),
        version: "2.0.0".into(),
        abilities: owo_ctl::AbilityManifest::default(),
        capabilities: vec!["state".into()],
        pid,
        host_id: None,
        extra: Map::new(),
    };
    if let Value::Object(rmap) = serde_json::to_value(&reg)? {
        let _ = stats_peer.call("service.register", rmap)?;
    }
    for i in 0..20_u64 {
        let mut sp = Map::new();
        sp.insert("service_id".into(), json!("stats"));
        sp.insert("key".into(), json!("stats.card"));
        sp.insert("payload".into(), json!({ "cpu_pct": i }));
        let _ = stats_peer.call("state.publish", sp)?;
    }
    let mut admin = connect_inspector(&socket_path)?;
    for skin in ["dark-a", "dark-b", "dark-c"] {
        let mut cm = Map::new();
        cm.insert(
            "entries".into(),
            json!([{ "key": "mux.skin", "value": skin }]),
        );
        let _ = admin.call("config.set", cm)?;
    }

    thread::sleep(Duration::from_millis(200));
    let wakes_after = wake_count.load(Ordering::Acquire);
    assert_eq!(
        wakes_after, wakes_before,
        "unrelated stats state.delta and mux.* config.changed must trigger 0 Studio wakeups"
    );

    drop(session);
    stop_svc.store(true, Ordering::Release);
    let _ = svc_handle.join();
    server.stop();
    Ok(())
}

#[test]
fn studio_session_recovers_when_buddy_restarts_while_owod_stays_up(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("buddy-bounce")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    write_test_buddy_pack(&buddy_root, "pincer", "Pincer")?;
    let socket_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    let spawn_buddy = |root: &Path, sock: &Path| -> Result<WorkerHandle, Box<dyn std::error::Error>> {
        let (svc, _) = BuddyService::new_manual(
            BuddyServiceConfig::new(root.to_path_buf()),
            Arc::new(UptimeClock::new()),
        )?;
        let shared = Arc::new(Mutex::new(svc));
        let stop = Arc::new(AtomicBool::new(false));
        let s = sock.to_path_buf();
        let st = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let _ = run_owod_service_loop(&s, shared, st);
        });
        Ok((stop, handle))
    };

    let (stop1, handle1) = spawn_buddy(&buddy_root, &socket_path)?;
    let session = StudioControlSession::start(test_session_config(&socket_path))?;
    let mut rev = 0;
    let _ = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    assert_eq!(session.connect_count(), 1);

    // Stop ONLY BuddyService (keep `owod` alive) -> refresh reports Disconnected.
    stop1.store(true, Ordering::Release);
    let _ = handle1.join();
    let _ = session.enqueue(StudioCommand::Refresh)?;
    let _ = wait_for_disconnected_update(&session, &mut rev, Duration::from_secs(3))?;

    // Restart BuddyService on the SAME live `owod` -> session must recover to Connected without
    // wedging in Disconnected AND without dialing a new `owod.sock` connection.
    let (stop2, handle2) = spawn_buddy(&buddy_root, &socket_path)?;
    let _ = wait_for_connected_update(&session, &mut rev, Duration::from_secs(4))?;
    assert_eq!(
        session.connect_count(),
        1,
        "recovering from BuddyService restart while owod stays up must reuse the same connection"
    );

    drop(session);
    stop2.store(true, Ordering::Release);
    let _ = handle2.join();
    server.stop();
    Ok(())
}

#[test]
fn studio_session_backs_off_on_persistent_remote_status_errors(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("err-backoff")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let socket_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut server = HubServer::bind(&socket_path, hub)?;

    let status_calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&status_calls);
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
            instance_id: format!("err-buddy-{pid}"),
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
    if let Value::Object(rmap) = serde_json::to_value(&reg)? {
        let _ = mock_buddy.call("service.register", rmap)?;
    }
    let mut mock_stream = mock_buddy.into_inner();
    mock_stream.set_read_timeout(Some(Duration::from_millis(50)))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let responder = thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            if let Ok(owo_ctl::Envelope::Req { id, method, .. }) =
                owo_ctl::read_frame(&mut mock_stream, MAX_FRAME_BYTES)
            {
                if method == "service.call" {
                    calls_c.fetch_add(1, Ordering::AcqRel);
                    let err = owo_ctl::ErrorObject::new(
                        owo_ctl::ErrorCode::InternalError,
                        "synthetic status failure",
                    );
                    let _ = owo_ctl::write_frame(
                        &mut mock_stream,
                        &owo_ctl::Envelope::ResErr { id, error: err },
                        MAX_FRAME_BYTES,
                    );
                }
            }
        }
    });

    let session = StudioControlSession::start(
        StudioSessionConfig::new(socket_path.clone())
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
            .with_reconnect_backoff(Duration::from_millis(120)),
    )?;
    thread::sleep(Duration::from_millis(320));
    let total_calls = status_calls.load(Ordering::Acquire);
    assert!(
        (1..=6).contains(&total_calls),
        "persistent remote status errors must back off instead of spinning at 100% CPU, saw {total_calls} calls in 320 ms"
    );

    drop(session);
    stop.store(true, Ordering::Release);
    let _ = responder.join();
    server.stop();
    Ok(())
}
