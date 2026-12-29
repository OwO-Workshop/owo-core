//! Regression & integration tests for OwO-Workshop/owo-core-v2#89:
//! - Immediate Tier 1 AMOLED draw on `HwLeaseAcquire` `ResOk` + `terminal_connected` wake + re-acquire
//! - Multi-frame column extraction (`frame_col`) + ~3 Hz ambient animation loop + bob offsets
//! - All 10 Variant #16 biome AMOLED palettes + `config_sync` (`buddy.active`/`buddy.species`)
//! - Distinct `Pet`/`Feed`/`Play`/`Nap`/`Wake` & `animate` visual feedback + 2.5 s auto-revert
//! - Smooth `CrabbyJump` animated runner, horizon-safe blit clamp, GAME OVER 3 s hold/retry/exit + Tier 1 resume

use std::collections::BTreeSet;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_buddyd::hw_push::{
    decode_png_rgba8, extract_pose_frame_rgb565, resolve_oled_biome_palette,
};
use owo_buddyd::{
    compute_hw_asset_blake3, rgb8_to_rgb565, run_owod_service_loop, BuddyDb, BuddyEffects,
    BuddyService, BuddyServiceConfig, BuddyStudioViewModel, CareAction, HwIntent, HwReply,
    StudioCommand, StudioControlSession, StudioSessionConfig, StudioSyncOutcome,
    BUDDY_DB_FILENAME, CRABBY_JUMP_ID, HW_TIER_AMBIENT, HW_TIER_INTERACTIVE,
};
use owo_ctl::{
    read_frame, wait_ready, write_frame, AbilityManifest, ClientIdentity, Clock, CtlClient,
    DrawCmd, Envelope, ErrorCode, ErrorObject, HelloParams, PeerAuthPolicy, PeerRole, PollInterest,
    RegisterParams, ServiceCallParams, StatePublishParams, SummaryState, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type HwActionLog = Vec<(String, Map<String, Value>)>;
type RecordedHwActions = Arc<Mutex<HwActionLog>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, std::io::Error> {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "owo-buddyd-live-amoled-{tag}-{}-{n}",
            std::process::id()
        ));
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

#[derive(Debug)]
struct FakeClock {
    now_ms: AtomicU64,
}

impl FakeClock {
    fn new(start_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicU64::new(start_ms),
        })
    }

    fn advance(&self, delta_ms: u64) -> u64 {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn sleep(&self, duration: Duration) {
        let ms = u64::try_from(duration.as_millis()).unwrap_or(0);
        let _ = self.advance(ms);
    }
}

fn active_habitat_config(buddy_root: PathBuf) -> BuddyServiceConfig {
    let mut cfg = BuddyServiceConfig::new(buddy_root);
    cfg.buddy_enabled = true;
    cfg.display_biome = "ancient-temple".to_owned();
    cfg
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn seed_real_pincer(buddy_root: &Path) -> Result<(), std::io::Error> {
    let dir = buddy_root.join("global").join("buddies").join("pincer");
    fs::create_dir_all(&dir)?;
    let spec_dir = workspace_root().join("spec/buddies/pincer");
    fs::copy(spec_dir.join("buddy.json"), dir.join("buddy.json"))?;
    fs::copy(spec_dir.join("sheet.png"), dir.join("sheet.png"))?;
    Ok(())
}

fn seed_second_buddy(
    buddy_root: &Path,
    id: &str,
    label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = buddy_root.join("global").join("buddies").join(id);
    fs::create_dir_all(&dir)?;
    let spec_dir = workspace_root().join("spec/buddies/pincer");
    let mut manifest: Value =
        serde_json::from_str(&fs::read_to_string(spec_dir.join("buddy.json"))?)?;
    manifest["id"] = Value::String(id.to_owned());
    manifest["label"] = Value::String(label.to_owned());
    fs::write(
        dir.join("buddy.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    fs::copy(spec_dir.join("sheet.png"), dir.join("sheet.png"))?;
    Ok(())
}

fn decode_draw_cmds(call: &HwIntent) -> Result<Vec<DrawCmd>, String> {
    call.draw_commands()
        .map(|cmds| cmds.to_vec())
        .ok_or_else(|| format!("expected hw.draw intent, got {}", call.action_name()))
}

fn confirm_hw_lease(
    svc: &mut BuddyService,
    tier: u8,
    lease_id: &str,
) -> Result<BuddyEffects, owo_buddyd::BuddyError> {
    // Habitat-off abandons the in-flight acquire, so a late grant may arrive with no generation.
    let generation = svc.hw_lease_acquire_generation().unwrap_or(0);
    svc.handle_hw_reply(HwReply::LeaseAcquired {
        requested_tier: tier,
        resolved_tier: tier,
        lease_id: lease_id.to_owned(),
        generation,
    })
}

fn enable_hw_display(svc: &mut BuddyService) -> Result<BuddyEffects, owo_buddyd::BuddyError> {
    let mut params = Map::new();
    params.insert("service_id".into(), json!("hw"));
    params.insert("key".into(), json!("hw.display_active"));
    params.insert(
        "payload".into(),
        json!({ "active": true, "terminal_connected": true, "audio_muted": false }),
    );
    svc.handle_notify("state.delta", &params)
}

fn drop_hw_lease(svc: &mut BuddyService) -> Result<(), owo_buddyd::BuddyError> {
    if let Some(lease_id) = svc.hw_status().active_lease_id.clone() {
        let _ = svc.handle_hw_reply(HwReply::DrawFailed { lease_id })?;
    }
    Ok(())
}

fn is_lease_acquire_tier(intent: &HwIntent, expected: u8) -> bool {
    intent.lease_acquire_tier() == Some(expected)
}

#[test]
fn tier1_immediate_draw_on_lease_acquire_resok_and_terminal_connected_wake() -> TestResult {
    let tmp = TempDir::new("tier1_resok")?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;

    let sock_path = tmp.path().join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut hub_server = HubServer::bind(&sock_path, hub)?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let recorded_hw_actions: RecordedHwActions = Arc::new(Mutex::new(Vec::new()));

    // Spawn mock `hw` service that publishes `active: false, terminal_connected: true`
    // and answers `lease_acquire`, `asset_upload`, and `draw`.
    let mock_hw_ready = Arc::new(AtomicBool::new(false));
    let hw_thread = {
        let sock = sock_path.clone();
        let stop = Arc::clone(&shutdown);
        let log = Arc::clone(&recorded_hw_actions);
        let ready_flag = Arc::clone(&mock_hw_ready);
        thread::spawn(move || -> Result<(), String> {
            let mut client = CtlClient::connect_with_policy(
                &sock,
                Duration::from_secs(5),
                &PeerAuthPolicy::default(),
            )
            .map_err(|e| e.to_string())?;
            let pid = std::process::id().max(1);
            let _ = client
                .handshake(&HelloParams {
                    protocol: PROTOCOL_NAME.to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    min_protocol_version: MIN_PROTOCOL_VERSION,
                    spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    role: PeerRole::Product,
                    client: ClientIdentity {
                        service_id: Some("hw".to_owned()),
                        version: "2.0.0".to_owned(),
                        pid,
                        instance_id: format!("mock-hw-{pid}"),
                    },
                    capabilities: vec!["commands".into(), "state".into()],
                    features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
                    required_features: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
            let reg = RegisterParams {
                service_id: "hw".to_owned(),
                version: "2.0.0".to_owned(),
                abilities: AbilityManifest {
                    commands: Vec::new(),
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                capabilities: vec!["commands".into(), "state".into()],
                pid,
                host_id: None,
                extra: Map::new(),
            };
            let reg_map = match serde_json::to_value(&reg).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("reg not object".into()),
            };
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;

            let mut stream = client.into_inner();
            let mut payload = Map::new();
            payload.insert("active".into(), json!(false));
            payload.insert("terminal_connected".into(), json!(true));
            payload.insert("audio_muted".into(), json!(false));
            let pub_params = StatePublishParams {
                service_id: "hw".to_owned(),
                key: "hw.display_active".to_owned(),
                summary_state: Some(SummaryState::Idle),
                payload,
                host_id: None,
            };
            let pub_map = match serde_json::to_value(&pub_params).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("state publish not object".into()),
            };
            write_frame(
                &mut stream,
                &Envelope::Notify {
                    method: "state.publish".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: pub_map,
                },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
            ready_flag.store(true, Ordering::Release);

            while !stop.load(Ordering::Acquire) {
                match wait_ready(
                    stream.as_raw_fd(),
                    PollInterest::Readable,
                    Duration::from_millis(20),
                ) {
                    Ok(r) if r.readable => {}
                    Ok(r) if r.hangup => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let Ok(env) = read_frame(&mut stream, MAX_FRAME_BYTES) else {
                    break;
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let action = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let args = params
                            .get("arguments")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if let Ok(mut guard) = log.lock() {
                            guard.push((action.clone(), args.clone()));
                        }
                        let mut res = Map::new();
                        if action == "lease_acquire" {
                            let tier = args.get("tier").and_then(Value::as_u64).unwrap_or(1);
                            res.insert("lease_id".into(), json!(format!("lease_t{tier}_live")));
                            res.insert("tier".into(), json!(tier));
                        } else {
                            res.insert("ok".into(), json!(true));
                        }
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result: res },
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
    while !mock_hw_ready.load(Ordering::Acquire) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        mock_hw_ready.load(Ordering::Acquire),
        "mock hw failed to start"
    );

    let clock = FakeClock::new(1_000);
    let mut cfg = active_habitat_config(buddy_root.clone());
    cfg.display_biome = "space".to_owned();
    let (svc, _) =
        BuddyService::new_manual(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?;
    let shared_svc = Arc::new(Mutex::new(svc));

    let buddy_thread = {
        let sock = sock_path.clone();
        let svc_arc = Arc::clone(&shared_svc);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || run_owod_service_loop(&sock, svc_arc, stop))
    };

    // Wait for `lease_acquire(tier=1)` -> immediate `asset_upload` + `draw` on `ResOk`!
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_lease_and_draw = false;
    while Instant::now() < deadline {
        if let Ok(guard) = recorded_hw_actions.lock() {
            let has_lease = guard.iter().any(|(a, args)| {
                a == "lease_acquire" && args.get("tier").and_then(Value::as_u64) == Some(1)
            });
            let has_draw = guard.iter().any(|(a, args)| {
                a == "draw" && args.get("lease_id").and_then(Value::as_str) == Some("lease_t1_live")
            });
            if has_lease && has_draw {
                saw_lease_and_draw = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_lease_and_draw,
        "owo-buddyd must wake on terminal_connected=true, acquire Tier 1, and immediately draw on ResOk; got: {:?}",
        recorded_hw_actions.lock().map(|g| g.iter().map(|(a, _)| a.clone()).collect::<Vec<_>>())
    );

    shutdown.store(true, Ordering::Release);
    let _ = buddy_thread.join();
    let _ = hw_thread.join();
    hub_server.stop();

    // Unit-level re-acquisition guard check: failed in-flight acquire -> `tick()` acquires ONCE,
    // second immediate `tick()` does NOT spam while in-flight!
    let clock2 = FakeClock::new(5_000);
    let (mut svc2, _) = BuddyService::new_manual(
        active_habitat_config(buddy_root),
        Arc::clone(&clock2) as Arc<dyn Clock + Send + Sync>,
    )?;
    let mut delta = Map::new();
    delta.insert("service_id".into(), json!("hw"));
    delta.insert("key".into(), json!("hw.display_active"));
    delta.insert(
        "payload".into(),
        json!({ "active": false, "terminal_connected": true, "audio_muted": false }),
    );
    let wake_eff = svc2.handle_notify("state.delta", &delta)?;
    assert!(wake_eff
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "lease_acquire"));
    assert!(wake_eff.hw_calls.iter().all(|c| c.action_name() != "draw"));

    // In-flight guard: immediate tick must NOT spam a duplicate lease_acquire!
    let inflight_tick = svc2.tick()?;
    assert!(
        inflight_tick
            .hw_calls
            .iter()
            .all(|c| c.action_name() != "lease_acquire"),
        "tick() must not spam lease_acquire while one is in-flight"
    );

    // Fail the in-flight acquire, wait out backoff, then tick() re-acquires Tier 1 cleanly!
    let generation = svc2.hw_lease_acquire_generation().ok_or_else(|| {
        owo_buddyd::BuddyError::Conflict("no in-flight hw.lease_acquire generation".to_owned())
    })?;
    let _ = svc2.handle_hw_reply(HwReply::LeaseAcquireFailed {
        requested_tier: HW_TIER_AMBIENT,
        generation,
    })?;
    clock2.advance(500);
    let reacquire_tick = svc2.tick()?;
    assert!(
        reacquire_tick
            .hw_calls
            .iter()
            .any(|c| is_lease_acquire_tier(c, HW_TIER_AMBIENT)),
        "tick() must re-acquire Tier 1 when active_lease_id is None"
    );
    Ok(())
}

#[test]
fn multi_frame_column_extraction_and_ambient_3hz_loop_with_bob() -> TestResult {
    let sheet_path = workspace_root().join("spec/buddies/pincer/sheet.png");
    let decoded = decode_png_rgba8(&fs::read(&sheet_path)?)?;

    // Verify column extraction across 0..8 produces distinct frames and wraps cleanly at col 8 == col 0.
    let mut col_digests = BTreeSet::new();
    let mut col0_digest = String::new();
    for col in 0..8u16 {
        let (fw, fh, px) = extract_pose_frame_rgb565(
            &decoded,
            "working",
            "typing",
            Some(0),
            col,
            (64, 64),
            (0x07, 0x0b, 0x14),
        )?;
        assert_eq!((fw, fh), (64, 64));
        let d = compute_hw_asset_blake3(fw, fh, &px);
        if col == 0 {
            col0_digest = d.clone();
        }
        col_digests.insert(d);
    }
    assert!(
        col_digests.len() >= 2,
        "extract_pose_frame_rgb565 must extract distinct columns, got {} unique frames",
        col_digests.len()
    );
    let (_, _, wrapped_px) = extract_pose_frame_rgb565(
        &decoded,
        "working",
        "typing",
        Some(0),
        8,
        (64, 64),
        (0x07, 0x0b, 0x14),
    )?;
    assert_eq!(compute_hw_asset_blake3(64, 64, &wrapped_px), col0_digest);

    // Verify default initial animation is "typing" (not "idle"/"alarmed"), unknown falls back to "typing",
    // and tick() advances ambient frames at ~3 Hz (330 ms) with bob offsets!
    let tmp = TempDir::new("ambient_3hz")?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;

    let clock = FakeClock::new(10_000);
    let (mut svc, _) = BuddyService::new_manual(
        active_habitat_config(buddy_root),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    assert_eq!(svc.ambient_state().animation, "typing");

    let mut unknown_anim = Map::new();
    unknown_anim.insert("animation".into(), json!("does_not_exist"));
    let fallback_out = svc.dispatch_action("animate", &unknown_anim)?;
    assert_eq!(fallback_out.result["resolved"], json!("typing"));

    // Enable display + confirm Tier 1 lease + switch to "waving" (which has non-zero bob dy in pincer/buddy.json).
    let _ = enable_hw_display(&mut svc)?;
    let _ = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_anim")?;
    let mut wave_args = Map::new();
    wave_args.insert("animation".into(), json!("waving"));
    let wave_out = svc.dispatch_action("animate", &wave_args)?;
    let mut seen_hashes = BTreeSet::new();
    let mut seen_blit_ys = BTreeSet::new();
    for call in &wave_out.effects.hw_calls {
        if call.action_name() == "draw" {
            for cmd in decode_draw_cmds(call)? {
                if let DrawCmd::BlitAsset {
                    asset_blake3, y, ..
                } = cmd
                {
                    seen_hashes.insert(asset_blake3);
                    seen_blit_ys.insert(y);
                }
            }
        }
    }

    // Step 4 ticks at 330 ms each -> ambient loop must push multiple frames and apply waving bob dy!
    let mut draw_count = 0usize;
    for _ in 0..4 {
        clock.advance(330);
        let eff = svc.tick()?;
        for call in &eff.hw_calls {
            if call.action_name() == "draw" {
                draw_count += 1;
                for cmd in decode_draw_cmds(call)? {
                    if let DrawCmd::BlitAsset {
                        asset_blake3, y, ..
                    } = cmd
                    {
                        seen_hashes.insert(asset_blake3);
                        seen_blit_ys.insert(y);
                    }
                }
            }
        }
    }
    assert_eq!(draw_count, 4, "expected 1 ambient draw per 330 ms tick");
    assert!(
        seen_hashes.len() >= 2,
        "ambient animation loop must cycle across distinct sprite columns"
    );
    assert!(
        seen_blit_ys.len() >= 2,
        "waving bob offsets must vary BlitAsset y position; got {seen_blit_ys:?}"
    );
    Ok(())
}

#[test]
fn biome_tinted_amoled_all_ten_biomes_and_config_sync_species_switch() -> TestResult {
    let tmp = TempDir::new("biomes_config")?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;
    seed_second_buddy(&buddy_root, "koko", "Koko")?;

    let clock = FakeClock::new(20_000);
    let mut cfg = active_habitat_config(buddy_root.clone());
    cfg.display_biome = "halloween".to_owned();
    cfg.active_buddy_id = Some("pincer".to_owned());
    let (mut svc, _) =
        BuddyService::new_manual(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?;
    assert_eq!(svc.ambient_state().active_buddy_id, "pincer");
    let _ = enable_hw_display(&mut svc)?;
    let _ = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_biome")?;

    // Verify all 5 canonical minimal clean biomes (including high-contrast) resolve distinct native palettes.
    for (minimal_id, expected_label) in [
        ("slate-dark", "SLATE DARK"),
        ("graphite", "GRAPHITE"),
        ("paper-light", "PAPER LIGHT"),
        ("nord-clean", "NORD CLEAN"),
        ("high-contrast", "HIGH CONTRAST"),
    ] {
        let pal = resolve_oled_biome_palette(minimal_id);
        assert_eq!(pal.label, expected_label);
    }

    let ten_biomes = [
        ("ancient-temple", "ANCIENT TEMPLE"),
        ("space", "SPACE"),
        ("christmas", "CHRISTMAS"),
        ("cozy-studio", "COZY STUDIO"),
        ("deep-ocean", "DEEP OCEAN"),
        ("sakura-shrine", "SAKURA SHRINE"),
        ("cyber-arcade", "CYBER ARCADE"),
        ("enchanted-forest", "ENCHANTED FOREST"),
        ("fourth-of-july", "4TH OF JULY"),
        ("halloween", "HALLOWEEN"),
    ];

    let mut clear_colors = BTreeSet::new();
    for (biome_id, expected_label) in ten_biomes {
        let palette = resolve_oled_biome_palette(biome_id);
        let expected_bg = rgb8_to_rgb565(palette.bg_rgb.0, palette.bg_rgb.1, palette.bg_rgb.2);
        let expected_accent = rgb8_to_rgb565(
            palette.accent_rgb.0,
            palette.accent_rgb.1,
            palette.accent_rgb.2,
        );

        let mut args = Map::new();
        args.insert("display.biome".into(), json!(biome_id));
        let out = svc.dispatch_action("config_sync", &args)?;
        assert_eq!(out.result["display_biome"], json!(biome_id));

        let draw_call = out
            .effects
            .hw_calls
            .iter()
            .find(|c| c.action_name() == "draw")
            .ok_or_else(|| format!("biome '{biome_id}' config_sync must emit immediate hw.draw"))?;
        let cmds = decode_draw_cmds(draw_call)?;

        assert!(
            matches!(cmds.first(), Some(DrawCmd::Clear { color_rgb565 }) if *color_rgb565 == expected_bg),
            "biome '{biome_id}' Clear color must match Variant #16 bg"
        );
        assert!(
            cmds.iter().any(|c| matches!(c, DrawCmd::DrawRect { color_rgb565, .. } if *color_rgb565 == expected_accent)),
            "biome '{biome_id}' header border must match Variant #16 accent"
        );
        assert!(
            cmds.iter().any(
                |c| matches!(c, DrawCmd::DrawText { text, .. } if text.contains(expected_label))
            ),
            "biome '{biome_id}' HUD header must include biome label '{expected_label}'"
        );
        clear_colors.insert(expected_bg);
    }
    assert!(
        clear_colors.len() >= 8,
        "10 biomes must yield distinct AMOLED backgrounds"
    );

    // Switch species via `buddy.species` alias -> updates active_buddy_id, clears cached_sheet,
    // persists both `display.biome` & `buddy.active` in buddy.db, and emits immediate hw.draw!
    let mut sp_args = Map::new();
    sp_args.insert("buddy.species".into(), json!("koko"));
    let sp_out = svc.dispatch_action("config_sync", &sp_args)?;
    assert_eq!(sp_out.result["active_buddy_id"], json!("koko"));
    assert_eq!(svc.ambient_state().active_buddy_id, "koko");
    assert_eq!(svc.ambient_state().active_buddy_label, "Koko");
    assert!(
        sp_out
            .effects
            .hw_calls
            .iter()
            .any(|c| c.action_name() == "draw"),
        "species switch must push updated AMOLED frame immediately"
    );

    // Verify persistence in buddy.db kv_state!
    let db = BuddyDb::open_readonly(&buddy_root.join(BUDDY_DB_FILENAME))?;
    assert_eq!(db.kv_get("display.biome")?, Some(json!("halloween")));
    assert_eq!(db.kv_get("buddy.active")?, Some(json!("koko")));

    // Toggle buddy.enabled false -> true re-acquires Tier 1 lease!
    let mut disable = Map::new();
    disable.insert("buddy.enabled".into(), json!(false));
    let dis_out = svc.dispatch_action("config_sync", &disable)?;
    assert!(dis_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "lease_release"));

    let mut enable = Map::new();
    enable.insert("buddy.enabled".into(), json!(true));
    let en_out = svc.dispatch_action("config_sync", &enable)?;
    assert!(en_out
        .effects
        .hw_calls
        .iter()
        .any(|c| is_lease_acquire_tier(c, HW_TIER_AMBIENT)));
    Ok(())
}

#[test]
fn distinct_care_and_animate_quips_poses_and_auto_revert() -> TestResult {
    let tmp = TempDir::new("care_animate")?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;

    let clock = FakeClock::new(30_000);
    let (mut svc, _) = BuddyService::new_manual(
        active_habitat_config(buddy_root),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    let _ = enable_hw_display(&mut svc)?;
    let _ = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_care")?;

    // Pet
    let mut pet = Map::new();
    pet.insert("action".into(), json!("pet"));
    let pet_out = svc.dispatch_action("care", &pet)?;
    assert_eq!(svc.ambient_state().pose, "happy");
    assert_eq!(svc.ambient_state().quip.as_deref(), Some("*purr* thanks!"));
    assert!(pet_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));

    // Before 2500 ms -> stays happy with quip.
    clock.advance(2_499);
    let _ = svc.tick()?;
    assert_eq!(svc.ambient_state().pose, "happy");
    assert_eq!(svc.ambient_state().quip.as_deref(), Some("*purr* thanks!"));

    // At 2500 ms -> auto-reverts cleanly to cozy / typing + redraws AMOLED!
    clock.advance(1);
    let revert_eff = svc.tick()?;
    assert_eq!(svc.ambient_state().pose, "cozy");
    assert_eq!(svc.ambient_state().animation, "typing");
    assert_eq!(svc.ambient_state().quip, None);
    assert!(revert_eff
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));

    // Feed
    let mut feed = Map::new();
    feed.insert("action".into(), json!("feed"));
    let feed_out = svc.dispatch_action("care", &feed)?;
    assert_eq!(svc.ambient_state().quip.as_deref(), Some("fed +15 energy!"));
    assert!(feed_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));

    // Play
    let mut play = Map::new();
    play.insert("action".into(), json!("play"));
    let play_out = svc.dispatch_action("care", &play)?;
    assert_eq!(svc.ambient_state().quip.as_deref(), Some("playtime +5 xp!"));
    assert!(play_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));

    // Nap (stays snoozing past 2500 ms!)
    let mut nap = Map::new();
    nap.insert("action".into(), json!("nap"));
    let nap_out = svc.dispatch_action("care", &nap)?;
    assert_eq!(svc.ambient_state().pose, "snoozing");
    assert_eq!(svc.ambient_state().quip.as_deref(), Some("zzz..."));
    assert!(nap_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));
    clock.advance(5_000);
    let _ = svc.tick()?;
    assert_eq!(svc.ambient_state().pose, "snoozing");

    // Wake
    let mut wake = Map::new();
    wake.insert("action".into(), json!("wake"));
    let wake_out = svc.dispatch_action("care", &wake)?;
    assert_eq!(svc.ambient_state().quip.as_deref(), Some("wide awake!"));
    assert!(wake_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));
    clock.advance(2_500);
    let _ = svc.tick()?;
    assert_eq!(svc.ambient_state().pose, "cozy");
    assert_eq!(svc.ambient_state().animation, "typing");
    assert_eq!(svc.ambient_state().quip, None);

    // action_animate sets semantic pose and clears stale quip!
    let mut anim = Map::new();
    anim.insert("animation".into(), json!("alarmed"));
    let anim_out = svc.dispatch_action("animate", &anim)?;
    assert_eq!(svc.ambient_state().pose, "alarmed");
    assert_eq!(svc.ambient_state().quip, None);
    assert!(anim_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));
    Ok(())
}

#[test]
fn crabbyjump_animated_runner_horizon_clamp_gameover_hold_retry_and_tier1_resume() -> TestResult {
    let tmp = TempDir::new("crabby_gameover")?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;

    let clock = FakeClock::new(40_000);
    let (mut svc, _) = BuddyService::new_manual(
        active_habitat_config(buddy_root.clone()),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    let _ = enable_hw_display(&mut svc)?;
    let _ = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_init")?;

    // Start CrabbyJump -> Tier 2 lease acquire -> confirm -> immediate draw!
    let mut start_args = Map::new();
    start_args.insert("game_id".into(), json!(CRABBY_JUMP_ID));
    start_args.insert("seed".into(), json!(42));
    let start_out = svc.dispatch_action("minigame_start", &start_args)?;
    assert!(start_out
        .effects
        .hw_calls
        .iter()
        .any(|c| { is_lease_acquire_tier(c, HW_TIER_INTERACTIVE) }));
    let init_draw = confirm_hw_lease(&mut svc, HW_TIER_INTERACTIVE, "lease_t2_game")?;
    assert!(init_draw.hw_calls.iter().any(|c| c.action_name() == "draw"));

    // Tick without jumping until collision occurs; verify runner animation & horizon-safe BlitAsset y <= 294!
    let mut runner_hashes = BTreeSet::new();
    let mut saw_gameover_banner = false;
    let mut gameover_released_early = false;
    for _ in 0..120 {
        clock.advance(33);
        let eff = svc.tick()?;
        for call in &eff.hw_calls {
            if call.action_name() == "lease_release" {
                gameover_released_early = true;
            }
            if call.action_name() == "draw" {
                let cmds = decode_draw_cmds(call)?;
                for cmd in &cmds {
                    if let DrawCmd::BlitAsset {
                        asset_blake3, y, ..
                    } = cmd
                    {
                        assert!(
                            *y <= 294,
                            "CrabbyJump 64x64 BlitAsset y={y} must stay <= 294 above y=358 horizon"
                        );
                        runner_hashes.insert(asset_blake3.clone());
                    }
                    if let DrawCmd::DrawText { text, .. } = cmd {
                        if text.contains("GAME OVER  SCORE ")
                            && text.contains("[K1/K2 RETRY  K3 EXIT]")
                        {
                            saw_gameover_banner = true;
                        }
                    }
                }
            }
        }
        if saw_gameover_banner {
            break;
        }
    }
    assert!(
        runner_hashes.len() >= 2,
        "CrabbyJump runner sprite must animate across columns; got {}",
        runner_hashes.len()
    );
    assert!(
        saw_gameover_banner,
        "collision must render GAME OVER retry/exit banner"
    );
    assert!(
        !gameover_released_early,
        "Tier 2 lease must NOT release immediately on collision"
    );

    // Hold for 2999 ms: Tier 2 stays held!
    clock.advance(2_999);
    let mid_hold = svc.tick()?;
    assert!(
        mid_hold
            .hw_calls
            .iter()
            .all(|c| c.action_name() != "lease_release"),
        "Tier 2 lease must hold for full 3000 ms"
    );

    // At 3000 ms: releases Tier 2 AND immediately requests Tier 1 ambient lease!
    clock.advance(1);
    let end_hold = svc.tick()?;
    let rel_idx = end_hold
        .hw_calls
        .iter()
        .position(|c| c.action_name() == "lease_release")
        .ok_or("expected Tier 2 lease_release after 3000 ms GAME OVER hold")?;
    let acq_idx = end_hold
        .hw_calls
        .iter()
        .position(|c| is_lease_acquire_tier(c, HW_TIER_AMBIENT))
        .ok_or("expected immediate Tier 1 lease_acquire after Tier 2 release")?;
    assert!(
        rel_idx < acq_idx,
        "lease_release must precede Tier 1 lease_acquire"
    );

    // Confirming Tier 1 immediately plans ambient HUD draw!
    let resumed = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_resumed")?;
    assert!(resumed.hw_calls.iter().any(|c| c.action_name() == "draw"));

    // Sub-case: Retry on GAME OVER via `minigame_input("k1")` restarts without releasing Tier 2!
    let _ = svc.dispatch_action("minigame_start", &start_args)?;
    let _ = confirm_hw_lease(&mut svc, HW_TIER_INTERACTIVE, "lease_t2_retry")?;
    for _ in 0..120 {
        clock.advance(33);
        let _ = svc.tick()?;
        if !svc.minigame_state().active {
            break;
        }
    }
    let mut retry_args = Map::new();
    retry_args.insert("input".into(), json!("k1"));
    let retry_out = svc.dispatch_action("minigame_input", &retry_args)?;
    assert_eq!(retry_out.result["frame"]["game_over"], json!(false));
    assert_eq!(retry_out.result["frame"]["running"], json!(true));
    assert!(svc.minigame_state().active);
    assert!(retry_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "draw"));

    // Sub-case: `minigame_stop` releases Tier 2 and immediately re-acquires Tier 1!
    let stop_out = svc.dispatch_action("minigame_stop", &Map::new())?;
    assert!(stop_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "lease_release"));
    assert!(stop_out
        .effects
        .hw_calls
        .iter()
        .any(|c| is_lease_acquire_tier(c, HW_TIER_AMBIENT)));

    // Sub-case: K3 exit during GAME OVER hold releases Tier 2, re-acquires Tier 1, without double-recording ledger.
    let db = BuddyDb::open_readonly(&buddy_root.join(BUDDY_DB_FILENAME))?;
    let ledger_before = db.recent_ledger("pincer", 20)?.len();
    let _ = svc.dispatch_action("minigame_start", &start_args)?;
    let _ = confirm_hw_lease(&mut svc, HW_TIER_INTERACTIVE, "lease_t2_k3_exit")?;
    for _ in 0..120 {
        clock.advance(33);
        let _ = svc.tick()?;
        if !svc.minigame_state().active {
            break;
        }
    }
    let mut exit_args = Map::new();
    exit_args.insert("input".into(), json!("k3"));
    let exit_out = svc.dispatch_action("minigame_input", &exit_args)?;
    assert_eq!(exit_out.result["ended"], json!(true));
    assert!(exit_out
        .effects
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "lease_release"));
    assert!(exit_out
        .effects
        .hw_calls
        .iter()
        .any(|c| is_lease_acquire_tier(c, HW_TIER_AMBIENT)));
    assert_eq!(
        db.recent_ledger("pincer", 20)?.len(),
        ledger_before + 1,
        "K3 exit during GAME OVER hold must not double-record score ledger"
    );

    Ok(())
}

#[test]
fn idle_ambient_ticks_suppress_redundant_hw_draw_and_disconnected_terminal() -> TestResult {
    let tmp = TempDir::new("idle_draw_dedup")?;
    let buddy_root = tmp.path().join("buddy");
    fs::create_dir_all(&buddy_root)?;

    let clock = FakeClock::new(50_000);
    let (mut svc, _) = BuddyService::new_manual(
        active_habitat_config(buddy_root),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;

    // 1. Explicit `terminal_connected: false` must keep HW display inactive even if `active: true`.
    let mut disconnected = Map::new();
    disconnected.insert("service_id".into(), json!("hw"));
    disconnected.insert("key".into(), json!("hw.display_active"));
    disconnected.insert(
        "payload".into(),
        json!({ "active": true, "terminal_connected": false, "audio_muted": false }),
    );
    let dis_eff = svc.handle_notify("state.delta", &disconnected)?;
    assert!(
        !svc.hw_status().hw_display_active,
        "terminal_connected=false must not activate HW ambient push"
    );
    assert!(dis_eff.hw_calls.is_empty());
    for _ in 0..5 {
        clock.advance(330);
        let eff = svc.tick()?;
        assert!(eff.hw_calls.is_empty());
    }
    assert_eq!(svc.hw_status().draw_calls, 0);

    // 2. Connected terminal (`terminal_connected: true`) acquires Tier 1 and draws ONCE.
    let mut connected = Map::new();
    connected.insert("service_id".into(), json!("hw"));
    connected.insert("key".into(), json!("hw.display_active"));
    connected.insert(
        "payload".into(),
        json!({ "active": true, "terminal_connected": true, "audio_muted": false }),
    );
    let conn_eff = svc.handle_notify("state.delta", &connected)?;
    assert!(svc.hw_status().hw_display_active);
    assert!(conn_eff
        .hw_calls
        .iter()
        .any(|c| c.action_name() == "lease_acquire"));

    let first_eff = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_idle")?;
    assert_eq!(
        first_eff
            .hw_calls
            .iter()
            .filter(|c| c.action_name() == "draw")
            .count(),
        1,
        "initial Tier 1 lease confirm must emit 1 hw.draw"
    );
    assert_eq!(svc.hw_status().draw_calls, 1);

    // 3. Repeated 330 ms idle ticks with unchanged rendered frame emit ZERO redundant hw.draw RPCs.
    for _ in 0..10 {
        clock.advance(330);
        let eff = svc.tick()?;
        assert!(
            eff.hw_calls.iter().all(|c| c.action_name() != "draw"),
            "idle tick with identical ambient frame must not emit redundant hw.draw"
        );
    }
    assert_eq!(svc.hw_status().draw_calls, 1);

    // 4. Routine TTL renewal of the same Tier 1 lease does not emit a duplicate hw.draw.
    let renew_eff = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_idle")?;
    assert!(
        renew_eff.hw_calls.iter().all(|c| c.action_name() != "draw"),
        "same-lease renewal with unchanged frame must not emit redundant hw.draw"
    );
    assert_eq!(svc.hw_status().draw_calls, 1);

    // 5. Visual state change (`care: pet`) immediately emits a new hw.draw, then settles again.
    let mut pet = Map::new();
    pet.insert("action".into(), json!("pet"));
    let pet_out = svc.dispatch_action("care", &pet)?;
    assert_eq!(
        pet_out
            .effects
            .hw_calls
            .iter()
            .filter(|c| c.action_name() == "draw")
            .count(),
        1,
        "visual state change must emit a new hw.draw"
    );
    assert_eq!(svc.hw_status().draw_calls, 2);
    for _ in 0..4 {
        clock.advance(330);
        let eff = svc.tick()?;
        assert!(eff.hw_calls.iter().all(|c| c.action_name() != "draw"));
    }
    assert_eq!(svc.hw_status().draw_calls, 2);

    // 6. Lease clear + re-acquire with a new lease_id forces a fresh draw even for identical state.
    drop_hw_lease(&mut svc)?;
    let reacquire_plan = svc.tick()?;
    assert!(
        reacquire_plan
            .hw_calls
            .iter()
            .any(|c| c.action_name() == "lease_acquire"),
        "cleared lease must plan a fresh Tier 1 acquire before confirm"
    );
    let reacquire_eff = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_reacquired")?;
    assert_eq!(
        reacquire_eff
            .hw_calls
            .iter()
            .filter(|c| c.action_name() == "draw")
            .count(),
        1,
        "new lease_id after re-acquire must redraw immediately"
    );
    assert_eq!(svc.hw_status().draw_calls, 3);

    // 6b. Broker restart (`active_lease_id: null` with `terminal_connected: true`) clears stale
    // cached lease/frame so Buddy re-acquires and redraws even if the broker reuses the same ID.
    let mut broker_restarted = Map::new();
    broker_restarted.insert("service_id".into(), json!("hw"));
    broker_restarted.insert("key".into(), json!("hw.display_active"));
    broker_restarted.insert(
        "payload".into(),
        json!({ "active": true, "terminal_connected": true, "active_lease_id": null, "audio_muted": false }),
    );
    let restart_eff = svc.handle_notify("state.delta", &broker_restarted)?;
    assert!(
        restart_eff
            .hw_calls
            .iter()
            .any(|c| c.action_name() == "lease_acquire"),
        "hw restart with active_lease_id=null must trigger immediate lease re-acquire"
    );
    let restart_draw = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_reacquired")?;
    assert_eq!(
        restart_draw
            .hw_calls
            .iter()
            .filter(|c| c.action_name() == "draw")
            .count(),
        1,
        "hw restart must redraw even when the restarted broker reuses the prior lease_id"
    );
    assert_eq!(svc.hw_status().draw_calls, 4);

    // 7. Terminal disconnect transitions hw_display_active -> false and stops all HW calls.
    let _ = svc.handle_notify("state.delta", &disconnected)?;
    assert!(!svc.hw_status().hw_display_active);
    clock.advance(330);
    let after_disconnect = svc.tick()?;
    assert!(after_disconnect.hw_calls.is_empty());

    Ok(())
}

fn call_buddy(
    client: &mut CtlClient<UnixStream>,
    action: &str,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let call = ServiceCallParams {
        service_id: "buddy".to_owned(),
        action: action.to_owned(),
        arguments,
        timeout_ms: Some(2_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let map = match serde_json::to_value(&call)? {
        Value::Object(m) => m,
        _ => return Err("ServiceCallParams not object".into()),
    };
    Ok(client.call("service.call", map)?)
}

#[test]
fn stale_tier2_draw_reserr_does_not_clobber_reacquired_tier1_lease() -> TestResult {
    let tmp = TempDir::new("race")?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;

    let sock_path = tmp.path().join("owod.sock");
    assert!(
        sock_path.starts_with(tmp.path()),
        "race fixture must use an isolated hub socket"
    );
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut hub_server = HubServer::bind(&sock_path, hub)?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let recorded_hw_actions: RecordedHwActions = Arc::new(Mutex::new(Vec::new()));
    let mock_hw_ready = Arc::new(AtomicBool::new(false));
    let hw_thread = {
        let sock = sock_path.clone();
        let stop = Arc::clone(&shutdown);
        let log = Arc::clone(&recorded_hw_actions);
        let ready_flag = Arc::clone(&mock_hw_ready);
        thread::spawn(move || -> Result<(), String> {
            let mut client = CtlClient::connect_with_policy(
                &sock,
                Duration::from_secs(5),
                &PeerAuthPolicy::default(),
            )
            .map_err(|e| e.to_string())?;
            let pid = std::process::id().max(1);
            let _ = client
                .handshake(&HelloParams {
                    protocol: PROTOCOL_NAME.to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    min_protocol_version: MIN_PROTOCOL_VERSION,
                    spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    role: PeerRole::Product,
                    client: ClientIdentity {
                        service_id: Some("hw".to_owned()),
                        version: "2.0.0".to_owned(),
                        pid,
                        instance_id: format!("mock-hw-race-{pid}"),
                    },
                    capabilities: vec!["commands".into(), "state".into()],
                    features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
                    required_features: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
            let reg = RegisterParams {
                service_id: "hw".to_owned(),
                version: "2.0.0".to_owned(),
                abilities: AbilityManifest {
                    commands: Vec::new(),
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                capabilities: vec!["commands".into(), "state".into()],
                pid,
                host_id: None,
                extra: Map::new(),
            };
            let reg_map = match serde_json::to_value(&reg).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("reg not object".into()),
            };
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;

            let mut stream = client.into_inner();
            let mut payload = Map::new();
            payload.insert("active".into(), json!(true));
            payload.insert("terminal_connected".into(), json!(true));
            payload.insert("audio_muted".into(), json!(false));
            let pub_params = StatePublishParams {
                service_id: "hw".to_owned(),
                key: "hw.display_active".to_owned(),
                summary_state: Some(SummaryState::Idle),
                payload,
                host_id: None,
            };
            let pub_map = match serde_json::to_value(&pub_params).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("state publish not object".into()),
            };
            write_frame(
                &mut stream,
                &Envelope::Notify {
                    method: "state.publish".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: pub_map,
                },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
            ready_flag.store(true, Ordering::Release);

            let mut lease_seq = 0u64;
            let mut held_t2_draws: Vec<u64> = Vec::new();
            let mut t2_lease: Option<String> = None;
            let mut injected_stale_err = false;

            while !stop.load(Ordering::Acquire) {
                match wait_ready(
                    stream.as_raw_fd(),
                    PollInterest::Readable,
                    Duration::from_millis(20),
                ) {
                    Ok(r) if r.readable => {}
                    Ok(r) if r.hangup => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let Ok(env) = read_frame(&mut stream, MAX_FRAME_BYTES) else {
                    break;
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let action = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let args = params
                            .get("arguments")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if let Ok(mut guard) = log.lock() {
                            guard.push((action.clone(), args.clone()));
                        }
                        if action == "draw" {
                            let lease_id = args
                                .get("lease_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if t2_lease.as_deref() == Some(lease_id) && !injected_stale_err {
                                held_t2_draws.push(id);
                                continue;
                            }
                        }
                        let mut res = Map::new();
                        if action == "lease_acquire" {
                            lease_seq = lease_seq.saturating_add(1);
                            let tier = args.get("tier").and_then(Value::as_u64).unwrap_or(1);
                            let lease_id = format!("lease_t{tier}_{lease_seq}");
                            if tier == 2 {
                                t2_lease = Some(lease_id.clone());
                            }
                            res.insert("lease_id".into(), json!(lease_id));
                            res.insert("tier".into(), json!(tier));
                            let _ = write_frame(
                                &mut stream,
                                &Envelope::ResOk { id, result: res },
                                MAX_FRAME_BYTES,
                            );
                            if tier == 1 && t2_lease.is_some() && !injected_stale_err {
                                for held in held_t2_draws.drain(..) {
                                    let _ = write_frame(
                                        &mut stream,
                                        &Envelope::ResErr {
                                            id: held,
                                            error: ErrorObject::new(
                                                ErrorCode::Unavailable,
                                                "stale tier2 draw",
                                            ),
                                        },
                                        MAX_FRAME_BYTES,
                                    );
                                }
                                injected_stale_err = true;
                            }
                        } else {
                            res.insert("ok".into(), json!(true));
                            let _ = write_frame(
                                &mut stream,
                                &Envelope::ResOk { id, result: res },
                                MAX_FRAME_BYTES,
                            );
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !mock_hw_ready.load(Ordering::Acquire) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        mock_hw_ready.load(Ordering::Acquire),
        "mock hw failed to start"
    );

    let clock = FakeClock::new(1_000);
    let (svc, _) = BuddyService::new_manual(
        active_habitat_config(buddy_root),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let buddy_thread = {
        let sock = sock_path.clone();
        let svc_arc = Arc::clone(&shared_svc);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || run_owod_service_loop(&sock, svc_arc, stop))
    };

    let mut client = CtlClient::connect_with_policy(
        &sock_path,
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
            version: "2.0.0".to_owned(),
            pid,
            instance_id: format!("stale-draw-client-{pid}"),
        },
        capabilities: vec!["commands".into(), "state".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;

    let wait_for = |pred: &dyn Fn(&HwActionLog) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok(guard) = recorded_hw_actions.lock() {
                if pred(&guard) {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    };

    assert!(
        wait_for(&|log| {
            log.iter().any(|(a, args)| {
                a == "lease_acquire" && args.get("tier").and_then(Value::as_u64) == Some(1)
            }) && log.iter().any(|(a, _)| a == "draw")
        }),
        "buddy must acquire Tier 1 and draw before the race"
    );

    let _ = call_buddy(&mut client, "minigame_start", Map::new())?;
    assert!(
        wait_for(&|log| {
            log.iter().any(|(a, args)| {
                a == "lease_acquire" && args.get("tier").and_then(Value::as_u64) == Some(2)
            }) && log.iter().any(|(a, args)| {
                a == "draw"
                    && args
                        .get("lease_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with("lease_t2_"))
            })
        }),
        "minigame_start must acquire Tier 2 and emit a held hw.draw"
    );

    let _ = call_buddy(&mut client, "minigame_stop", Map::new())?;
    assert!(
        wait_for(&|log| {
            let t1_acquires = log
                .iter()
                .filter(|(a, args)| {
                    a == "lease_acquire" && args.get("tier").and_then(Value::as_u64) == Some(1)
                })
                .count();
            t1_acquires >= 2 && log.iter().any(|(a, _)| a == "lease_release")
        }),
        "minigame_stop must release Tier 2 and re-acquire Tier 1"
    );

    thread::sleep(Duration::from_millis(150));
    let status = call_buddy(&mut client, "status", Map::new())?;
    let active_lease = status
        .get("hw")
        .and_then(Value::as_object)
        .and_then(|hw| hw.get("active_lease_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    assert!(
        active_lease.starts_with("lease_t1_"),
        "late Tier 2 draw ResErr must not clobber the re-acquired Tier 1 lease; got {active_lease:?} status={status:?}"
    );

    shutdown.store(true, Ordering::Release);
    let _ = buddy_thread.join();
    let _ = hw_thread.join();
    hub_server.stop();
    Ok(())
}

#[test]
fn studio_care_and_select_share_buddy_owner_on_isolated_hub() -> TestResult {
    let tmp = TempDir::new("studio")?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;
    seed_second_buddy(&buddy_root, "koko", "Koko")?;

    let sock_path = tmp.path().join("owod.sock");
    assert!(sock_path.starts_with(tmp.path()));
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_root))?;
    let mut hub_server = HubServer::bind(&sock_path, hub)?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let recorded_hw_actions: RecordedHwActions = Arc::new(Mutex::new(Vec::new()));
    let mock_hw_ready = Arc::new(AtomicBool::new(false));
    let hw_thread = {
        let sock = sock_path.clone();
        let stop = Arc::clone(&shutdown);
        let log = Arc::clone(&recorded_hw_actions);
        let ready_flag = Arc::clone(&mock_hw_ready);
        thread::spawn(move || -> Result<(), String> {
            let mut client = CtlClient::connect_with_policy(
                &sock,
                Duration::from_secs(5),
                &PeerAuthPolicy::default(),
            )
            .map_err(|e| e.to_string())?;
            let pid = std::process::id().max(1);
            let _ = client
                .handshake(&HelloParams {
                    protocol: PROTOCOL_NAME.to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    min_protocol_version: MIN_PROTOCOL_VERSION,
                    spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    role: PeerRole::Product,
                    client: ClientIdentity {
                        service_id: Some("hw".to_owned()),
                        version: "2.0.0".to_owned(),
                        pid,
                        instance_id: format!("mock-hw-studio-{pid}"),
                    },
                    capabilities: vec!["commands".into(), "state".into()],
                    features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
                    required_features: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
            let reg = RegisterParams {
                service_id: "hw".to_owned(),
                version: "2.0.0".to_owned(),
                abilities: AbilityManifest {
                    commands: Vec::new(),
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                capabilities: vec!["commands".into(), "state".into()],
                pid,
                host_id: None,
                extra: Map::new(),
            };
            let reg_map = match serde_json::to_value(&reg).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("reg not object".into()),
            };
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;
            let mut stream = client.into_inner();
            let mut payload = Map::new();
            payload.insert("active".into(), json!(true));
            payload.insert("terminal_connected".into(), json!(true));
            payload.insert("audio_muted".into(), json!(false));
            let pub_params = StatePublishParams {
                service_id: "hw".to_owned(),
                key: "hw.display_active".to_owned(),
                summary_state: Some(SummaryState::Idle),
                payload,
                host_id: None,
            };
            let pub_map = match serde_json::to_value(&pub_params).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("state publish not object".into()),
            };
            write_frame(
                &mut stream,
                &Envelope::Notify {
                    method: "state.publish".to_owned(),
                    seq: None,
                    ts_ms: None,
                    params: pub_map,
                },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
            ready_flag.store(true, Ordering::Release);
            let mut lease_seq = 0u64;
            while !stop.load(Ordering::Acquire) {
                match wait_ready(
                    stream.as_raw_fd(),
                    PollInterest::Readable,
                    Duration::from_millis(20),
                ) {
                    Ok(r) if r.readable => {}
                    Ok(r) if r.hangup => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let Ok(env) = read_frame(&mut stream, MAX_FRAME_BYTES) else {
                    break;
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let action = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let args = params
                            .get("arguments")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if let Ok(mut guard) = log.lock() {
                            guard.push((action.clone(), args.clone()));
                        }
                        let mut res = Map::new();
                        if action == "lease_acquire" {
                            lease_seq = lease_seq.saturating_add(1);
                            let tier = args.get("tier").and_then(Value::as_u64).unwrap_or(1);
                            res.insert(
                                "lease_id".into(),
                                json!(format!("lease_t{tier}_{lease_seq}")),
                            );
                            res.insert("tier".into(), json!(tier));
                        } else {
                            res.insert("ok".into(), json!(true));
                        }
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result: res },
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
    while !mock_hw_ready.load(Ordering::Acquire) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        mock_hw_ready.load(Ordering::Acquire),
        "mock hw failed to start"
    );

    let clock = FakeClock::new(1_000);
    let (svc, _) = BuddyService::new_manual(
        active_habitat_config(buddy_root),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let buddy_thread = {
        let sock = sock_path.clone();
        let svc_arc = Arc::clone(&shared_svc);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || run_owod_service_loop(&sock, svc_arc, stop))
    };

    let registered_deadline = Instant::now() + Duration::from_secs(3);
    let session = StudioControlSession::start(
        StudioSessionConfig::new(sock_path.clone())
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
            .with_reconnect_backoff(Duration::from_millis(50)),
    )?;
    let mut studio = BuddyStudioViewModel::new("studio-fixture".to_owned());
    let mut rev = 0;
    while Instant::now() < registered_deadline {
        if let Some(update) = session.wait_for_update(&mut rev, Duration::from_millis(100)) {
            let connected = matches!(update.outcome, StudioSyncOutcome::Connected(_));
            studio.apply_session_update(update);
            if connected {
                break;
            }
        }
    }
    assert!(studio.snapshot.connected, "studio session did not connect");
    let care_id = studio.dispatch_command(&session, StudioCommand::Care(CareAction::Pet))?;
    let care_upd = session.wait_for_command(care_id, Duration::from_secs(3))?;
    studio.apply_session_update(care_upd);
    assert_eq!(studio.snapshot.stats.hearts, 3);
    let sel_id = studio.dispatch_command(&session, StudioCommand::SelectBuddy("koko".into()))?;
    let sel_upd = session.wait_for_command(sel_id, Duration::from_secs(3))?;
    studio.apply_session_update(sel_upd);
    assert_eq!(studio.snapshot.active_buddy_id, "koko");
    assert_eq!(session.connect_count(), 1);
    drop(session);

    let draw_deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_draw = false;
    while Instant::now() < draw_deadline {
        if recorded_hw_actions
            .lock()
            .map(|g| g.iter().any(|(a, _)| a == "draw"))
            .unwrap_or(false)
        {
            saw_draw = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_draw,
        "Studio care/select must still project hw.draw through the owning buddy service"
    );

    shutdown.store(true, Ordering::Release);
    let _ = buddy_thread.join();
    let _ = hw_thread.join();
    hub_server.stop();
    Ok(())
}

#[test]
fn custom_biome_packs_resolve_on_amoled_and_publish_studio_habitat_and_palette() -> TestResult {
    let tmp = TempDir::new("custom-biomes-589")?;
    let buddy_root = tmp.path().join("buddy");
    seed_real_pincer(&buddy_root)?;

    // Install custom pixel pack `custom-sunset` and custom minimal pack `custom-minimal`
    // under `$OWO_HOME/buddy/products/mux/` (scanned by PackWatcher).
    let mux_packs = buddy_root.join("products").join("mux");
    fs::create_dir_all(mux_packs.join("custom-sunset"))?;
    fs::write(
        mux_packs.join("custom-sunset").join("biome.json"),
        r##"{
            "schema": "owo.biome-pack.v2",
            "id": "custom-sunset",
            "name": "Custom Sunset",
            "mode": "pixel",
            "chrome_style": "pixel",
            "show_habitat": true,
            "palette": {
                "bg": "rgb(28, 16, 36)",
                "surface": "rgb(42, 24, 54)",
                "chrome": "rgb(56, 32, 72)",
                "border": "#a855f7",
                "accent": "#fb7185",
                "glow": "rgba(251, 113, 133, 0.5)",
                "text": "#fff1f2",
                "muted": "#f9a8d4"
            }
        }"##,
    )?;
    fs::create_dir_all(mux_packs.join("custom-minimal"))?;
    fs::write(
        mux_packs.join("custom-minimal").join("biome.json"),
        r##"{
            "schema": "owo.biome-pack.v2",
            "id": "custom-minimal",
            "name": "Custom Minimal",
            "mode": "boring",
            "chrome_style": "minimal",
            "show_habitat": false,
            "palette": {
                "bg": "#111827",
                "surface": "#1f2937",
                "chrome": "#374151",
                "border": "#4b5563",
                "accent": "#10b981",
                "glow": "#10b98140",
                "text": "#f9fafb",
                "muted": "#9ca3af"
            }
        }"##,
    )?;

    let clock = FakeClock::new(1_000);
    let mut cfg = active_habitat_config(buddy_root);
    cfg.display_biome = "ancient-temple".to_owned();
    let (mut svc, _) =
        BuddyService::new_manual(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?;

    // 1. Custom pixel pack renders custom RGB565 background & label on AMOLED and publishes palette.
    let _ = enable_hw_display(&mut svc)?;
    let _ = confirm_hw_lease(&mut svc, HW_TIER_AMBIENT, "lease_t1_custom")?;

    let mut args = Map::new();
    args.insert("display.biome".into(), json!("custom-sunset"));
    let out = svc.dispatch_action("config_sync", &args)?;
    let draw_call = out
        .effects
        .hw_calls
        .iter()
        .find(|c| c.action_name() == "draw")
        .ok_or("expected hw.draw for custom-sunset")?;
    let cmds = decode_draw_cmds(draw_call)?;
    let expected_bg = rgb8_to_rgb565(28, 16, 36);
    assert!(
        matches!(cmds.first(), Some(DrawCmd::Clear { color_rgb565 }) if *color_rgb565 == expected_bg),
        "custom-sunset Clear color must use custom RGB (28, 16, 36), not fallback"
    );
    assert!(
        cmds.iter().any(|c| matches!(c, DrawCmd::DrawText { text, .. } if text == "BIOME: CUSTOM SUNSET")),
        "custom-sunset AMOLED HUD must render custom biome label 'BIOME: CUSTOM SUNSET'"
    );

    let status = svc.status();
    assert!(status.habitat_active);
    let pal = status
        .active_biome_palette
        .as_ref()
        .ok_or("status missing active_biome_palette")?;
    assert_eq!(pal.id, "custom-sunset");
    assert_eq!(pal.label, "CUSTOM SUNSET");
    assert_eq!(pal.bg_rgb, [28, 16, 36]);
    assert_eq!(pal.accent_rgb, [0xfb, 0x71, 0x85]);

    // Bounded < 4 KiB StateTable invariant holds with published palette.
    let ambient_map = svc.ambient_state_map()?;
    let encoded = serde_json::to_vec(&ambient_map)?;
    assert!(
        encoded.len() < owo_ctl::MAX_STATE_PAYLOAD_BYTES,
        "buddy.ambient exceeded 4 KiB cap: {} B",
        encoded.len()
    );

    // 2. P3.3 counterexample: switching to `custom-minimal` (`mode: "boring"`, `show_habitat: false`,
    // `buddy.enabled: true`) suppresses habitat (`habitat_active == false`) and publishes custom
    // palette tokens so Studio renders "Habitat: Inactive (custom-minimal)" with custom RGBs.
    let mut min_args = Map::new();
    min_args.insert("display.biome".into(), json!("custom-minimal"));
    let _ = svc.dispatch_action("config_sync", &min_args)?;
    assert!(!svc.habitat_active());
    let min_status = svc.status();
    assert!(!min_status.habitat_active);
    assert!(min_status.buddy_enabled);
    let min_pal = min_status
        .active_biome_palette
        .as_ref()
        .ok_or("missing custom-minimal active_biome_palette")?;
    assert_eq!(min_pal.id, "custom-minimal");
    assert_eq!(min_pal.label, "CUSTOM MINIMAL");
    assert_eq!(min_pal.bg_rgb, [0x11, 0x18, 0x27]);
    assert_eq!(min_pal.accent_rgb, [0x10, 0xb9, 0x81]);

    let min_amb = svc.ambient_state();
    assert!(!min_amb.habitat_active);
    assert_eq!(min_amb.active_biome_palette.as_ref(), Some(min_pal));

    Ok(())
}
