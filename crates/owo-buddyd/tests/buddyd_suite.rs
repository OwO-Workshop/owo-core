//! Comprehensive unit, integration, and live `owod` `HubServer` verification suite for `owo-buddyd`.

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use owo_buddyd::{
    BUDDY_DB_FILENAME, BUDDY_SERVICE_ID, BrainEvent, BrainKind, BuddyBrain, BuddyBrainRuntime,
    BuddyDb, BuddyError, BuddyMigration, BuddyProfileRow, BuddyService, BuddyServiceConfig,
    CRABBY_JUMP_ID, CareAction, CodeBrain, DB_VERSIONS_FILENAME, DEBOUNCE_STAGE1_MS,
    DEBOUNCE_STAGE2_MS, DaemonExitReason, DbVersionRecord, ENERGY_MAX, ENERGY_MIN, HAPPINESS_MIN,
    LocalLlmBrain, MiniGameFrame, MiniGameInput, NewLedgerEntry, OffBrain, PackWatcher, PropFsm,
    TamagotchiStats, blake3_hex, buddy_db_migrations, compute_hw_asset_blake3, create_minigame,
    is_pack_watch_path, pre_migration_backup_path, read_sqlite_header_user_version,
    run_owod_service_loop, should_self_exit, validate_single_file_buddy_dir, verify_png_complete,
};
use owo_ctl::{
    AudioCmd, ClientIdentity, Clock, CtlClient, Envelope, ErrorCode, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, HelloParams, MAX_FRAME_BYTES, MAX_STATE_PAYLOAD_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR, PeerAuthPolicy,
    PeerRole, ServiceCallParams, ShmRegion, StreamFdKind, StreamOpenParams, StreamOpenResult,
    StreamTransport, read_frame, recv_stream_fd, write_frame,
};
use owo_packs::{PackManifest, PropTriggerEvent, parse_manifest_str, png_crc32};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{Map, Value, json};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "owo-buddyd-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).ok();
        Self { path }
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

/// Deterministic atomic mock clock (`0ms` real wall-clock sleep).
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

/// Generates a minimal, spec-valid PNG with exact dimensions, valid CRC32 chunks, and `IEND`.
fn make_valid_png(width: u32, height: u32, seed_byte: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit
    ihdr[9] = 6; // RGBA
    push_png_chunk(&mut out, *b"IHDR", &ihdr);

    // Valid non-empty IDAT payload (owo-packs validates framing, CRC32, dimensions, and IEND).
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

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn write_pincer_buddy(buddy_root: &Path, png_seed: u8) -> Result<(PathBuf, PathBuf), std::io::Error> {
    let dir = buddy_root.join("global").join("buddies").join("pincer");
    fs::create_dir_all(&dir)?;
    let spec_pincer = workspace_root().join("spec/buddies/pincer/buddy.json");
    let json_bytes = fs::read(spec_pincer)?;
    let manifest_path = dir.join("buddy.json");
    fs::write(&manifest_path, json_bytes)?;

    // Pincer spec uses frame_w=64, frame_h=64, 4 rows (0..3), 8 frames/row -> 512x256.
    let sheet_path = dir.join("sheet.png");
    fs::write(&sheet_path, make_valid_png(512, 256, png_seed))?;
    Ok((manifest_path, sheet_path))
}

fn write_temple_brazier_prop(buddy_root: &Path) -> Result<PathBuf, std::io::Error> {
    let dir = buddy_root
        .join("global")
        .join("props")
        .join("temple-brazier");
    fs::create_dir_all(&dir)?;
    let fixture =
        workspace_root().join("spec/schemas/v2/fixtures/valid/prop-pack-temple-brazier.json");
    let json_bytes = fs::read(fixture)?;
    fs::write(dir.join("prop.json"), json_bytes)?;
    // 24x24, 3 rows (0..2), max 6 frames -> 144x72.
    fs::write(dir.join("temple-brazier.png"), make_valid_png(144, 72, 7))?;
    Ok(dir)
}

#[test]
fn component_manifest_matches_schema_v2_and_adr_0002() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
    let text = fs::read_to_string(&manifest_path)?;
    let val: Value = serde_json::from_str(&text)?;

    assert_eq!(val["schema_version"], json!(2));
    assert_eq!(val["service_id"], json!(BUDDY_SERVICE_ID));
    assert_eq!(val["transport"], json!("owod"));
    assert_eq!(val["launch"]["bin_rel"], json!("libexec/owo-buddyd"));
    assert!(val.get("direct_socket_path").is_none());
    assert!(val.get("unix_path").is_none());
    assert_eq!(val["storage"]["sqlite_dbs"][0]["name"], json!("buddy.db"));
    assert_eq!(
        val["storage"]["sqlite_dbs"][0]["rel_path"],
        json!("buddy.db")
    );
    assert_eq!(val["storage"]["sqlite_dbs"][0]["schema_version"], json!(1));
    assert_eq!(val["doctor"]["checks"][0]["kind"], json!("sqlite_header"));
    assert_eq!(val["doctor"]["checks"][1]["kind"], json!("mode_check"));
    assert!(!text.contains(concat!("/", "Users", "/")));
    assert!(!text.contains(concat!("/", "Volumes", "/")));
    assert!(!text.contains(concat!("/", "opt", "/homebrew")));
    Ok(())
}

#[test]
fn watcher_debounces_80_plus_120_rejects_truncated_png_preserves_lkg_and_bumps_pack_rev()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("watcher");
    let buddy_root = tmp.path().join("buddy");
    let (_manifest_path, sheet_path) = write_pincer_buddy(&buddy_root, 1)?;

    let clock = FakeClock::new(1_000);
    let source = owo_buddyd::ManualFsEventSource::new();
    let mut watcher =
        PackWatcher::with_source(buddy_root.clone(), Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>, Box::new(source.clone()))?;

    assert_eq!(watcher.pack_rev(), 1);
    assert!(watcher.snapshot().buddies.contains_key("pincer"));
    let initial_sheet_entry = watcher
        .snapshot()
        .assets
        .get("global/buddies/pincer/sheet.png")
        .cloned()
        .ok_or("missing indexed pincer sheet.png")?;
    assert_eq!(initial_sheet_entry.blake3.len(), 64);

    // Write a truncated PNG missing IEND and trigger an FS event at t=1000.
    let mut broken_png = make_valid_png(512, 256, 2);
    broken_png.truncate(broken_png.len() - 12); // strip IEND chunk!
    assert!(verify_png_complete(&broken_png).is_err());
    fs::write(&sheet_path, &broken_png)?;
    source.push_event(&sheet_path);

    // Stage 1 (80 ms): NOT ready yet.
    assert!(watcher.poll()?.is_none());
    clock.advance(DEBOUNCE_STAGE1_MS);
    assert!(watcher.poll()?.is_none());
    // 119 ms into Stage 2 (199 ms total): still NOT ready.
    clock.advance(DEBOUNCE_STAGE2_MS - 1);
    assert!(watcher.poll()?.is_none());
    // Exactly at 200 ms (`80 + 120`): scans, rejects truncated PNG, keeps LKG, no pack_rev bump!
    clock.advance(1);
    assert!(watcher.poll()?.is_none());
    assert_eq!(watcher.pack_rev(), 1);
    assert_eq!(watcher.lkg_fallback_count(), 1);
    assert!(watcher.snapshot().buddies.contains_key("pincer"));
    assert_eq!(
        watcher
            .snapshot()
            .assets
            .get("global/buddies/pincer/sheet.png")
            .map(|e| e.blake3.as_str()),
        Some(initial_sheet_entry.blake3.as_str())
    );
    assert!(!watcher.snapshot().notices.is_empty());

    // Now write a valid updated PNG and send a burst of events to prove Stage 1 + Stage 2 quiet reset.
    let updated_png = make_valid_png(512, 256, 99);
    let expected_hash = blake3_hex(&updated_png);
    fs::write(&sheet_path, &updated_png)?;

    source.push_event(&sheet_path); // t = 1200
    assert!(watcher.poll()?.is_none());
    clock.advance(50); // t = 1250
    source.push_event(&sheet_path);
    assert!(watcher.poll()?.is_none());
    clock.advance(60); // t = 1310 (last_event = 1310 -> quiet due = 1430)
    source.push_event(&sheet_path);
    assert!(watcher.poll()?.is_none());
    clock.advance(119); // t = 1429 -> NOT yet
    assert!(watcher.poll()?.is_none());
    clock.advance(1); // t = 1430 -> flushes in one atomic pass!
    let new_rev = watcher.poll()?;
    assert_eq!(new_rev, Some(2));
    assert_eq!(watcher.pack_rev(), 2);
    assert_eq!(
        watcher
            .snapshot()
            .assets
            .get("global/buddies/pincer/sheet.png")
            .map(|e| e.blake3.as_str()),
        Some(expected_hash.as_str())
    );
    assert!(watcher.snapshot().notices.is_empty());

    Ok(())
}

#[test]
fn strictly_one_file_buddy_enforces_voice_prompt_280_and_rejects_overlays()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("onefile");
    let buddy_root = tmp.path().join("buddy");
    let (manifest_path, _) = write_pincer_buddy(&buddy_root, 3)?;
    let buddy_dir = manifest_path.parent().ok_or("missing buddy dir")?;

    // Valid pincer passes.
    let ok_buddy = validate_single_file_buddy_dir(buddy_dir)?;
    assert_eq!(ok_buddy.id, "pincer");

    // voice_prompt == 280 chars passes; 281 chars fails closed.
    let mut json_val: Value = serde_json::from_str(&fs::read_to_string(&manifest_path)?)?;
    json_val["voice_prompt"] = Value::String("a".repeat(280));
    fs::write(&manifest_path, serde_json::to_vec_pretty(&json_val)?)?;
    assert!(validate_single_file_buddy_dir(buddy_dir).is_ok());

    json_val["voice_prompt"] = Value::String("a".repeat(281));
    fs::write(&manifest_path, serde_json::to_vec_pretty(&json_val)?)?;
    assert!(validate_single_file_buddy_dir(buddy_dir).is_err());

    // Restore valid voice_prompt, then add an overlay subdirectory -> rejected fail-closed!
    json_val["voice_prompt"] = Value::String("Snappy valid prompt.".into());
    fs::write(&manifest_path, serde_json::to_vec_pretty(&json_val)?)?;
    let overlay_dir = buddy_dir.join("overlay");
    fs::create_dir(&overlay_dir)?;
    assert!(validate_single_file_buddy_dir(buddy_dir).is_err());
    fs::remove_dir(&overlay_dir)?;

    // Adding a second JSON file inside buddy dir -> rejected fail-closed!
    let extra_json = buddy_dir.join("extra.json");
    fs::write(&extra_json, "{}")?;
    assert!(validate_single_file_buddy_dir(buddy_dir).is_err());
    fs::remove_file(&extra_json)?;

    // Cross-buddy path borrowing (`../other/sheet.png`) -> rejected fail-closed!
    json_val["sprite"]["sheet_path"] = Value::String("../other/sheet.png".into());
    fs::write(&manifest_path, serde_json::to_vec_pretty(&json_val)?)?;
    assert!(validate_single_file_buddy_dir(buddy_dir).is_err());

    Ok(())
}

#[test]
fn buddy_db_enforces_0600_wal_fullfsync_migrations_pre_bak_and_downgrade_refusal()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("db");
    let db_path = tmp.path().join("buddy").join(BUDDY_DB_FILENAME);

    let db = BuddyDb::open(&db_path)?;
    assert_eq!(db.migration_outcome().current_version, 1);
    assert!(db.journal_mode()?.eq_ignore_ascii_case("wal"));
    assert!(db.fullfsync_enabled()?);

    // Verify 0600 file permissions and 0700 parent dir permissions.
    let mode = fs::metadata(&db_path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = fs::metadata(db_path.parent().ok_or("no parent")?)?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 1);

    // Exercise kv_state, buddy_profiles, and ledger tables.
    db.kv_set("active_biome", &json!("sunlit-temple"))?;
    assert_eq!(db.kv_get("active_biome")?, Some(json!("sunlit-temple")));

    db.upsert_profile(&BuddyProfileRow {
        buddy_id: "pincer".to_owned(),
        label: "Pincer".to_owned(),
        stats: TamagotchiStats {
            happiness: 10, // must clamp to soft floor 40!
            energy: 5,     // must clamp to soft floor 30!
            focus_xp: 42,
        },
        equipped_gear: Default::default(),
        updated_ts_ms: 100,
    })?;
    let loaded = db.get_profile("pincer")?.ok_or("missing pincer profile")?;
    assert_eq!(loaded.stats.happiness, HAPPINESS_MIN);
    assert_eq!(loaded.stats.energy, ENERGY_MIN);
    assert_eq!(loaded.stats.focus_xp, 42);

    // Attempting to overwrite with lower focus_xp preserves monotonic MAX in SQLite.
    db.upsert_profile(&BuddyProfileRow {
        buddy_id: "pincer".to_owned(),
        label: "Pincer".to_owned(),
        stats: TamagotchiStats {
            happiness: 85,
            energy: 90,
            focus_xp: 10,
        },
        equipped_gear: Default::default(),
        updated_ts_ms: 200,
    })?;
    let loaded2 = db.get_profile("pincer")?.ok_or("missing pincer profile")?;
    assert_eq!(loaded2.stats.focus_xp, 42);

    let row_id = db.append_ledger(&NewLedgerEntry {
        buddy_id: "pincer",
        kind: "minigame:crabby-jump",
        delta_happiness: 6,
        delta_energy: -5,
        delta_xp: 12,
        score: Some(250),
        metadata: json!({"run": 1}),
    })?;
    assert!(row_id >= 1);
    assert_eq!(db.high_score("pincer", CRABBY_JUMP_ID)?, 250);
    assert_eq!(db.recent_ledger("pincer", 5)?.len(), 1);
    assert!(db.checkpoint_and_close()?);

    // Migrate v1 -> v2 and verify pre-migration VACUUM INTO .pre-v2.bak + db-versions.json!
    let mut v2_migrations = buddy_db_migrations().to_vec();
    v2_migrations.push(BuddyMigration {
        version: 2,
        name: "add_test_badge_col",
        sql: "ALTER TABLE kv_state ADD COLUMN note TEXT;",
    });
    let db_v2 = BuddyDb::open_with_migrations(&db_path, &v2_migrations)?;
    let bak_path = pre_migration_backup_path(&db_path, 2);
    assert_eq!(
        db_v2.migration_outcome().pre_migration_backup.as_deref(),
        Some(bak_path.as_path())
    );
    assert!(bak_path.is_file());
    assert_eq!(fs::metadata(&bak_path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(read_sqlite_header_user_version(&bak_path)?, 1);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 2);

    let versions_path = db_path.parent().ok_or("no parent")?.join(DB_VERSIONS_FILENAME);
    let records: std::collections::BTreeMap<String, DbVersionRecord> =
        serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
    let rec = records
        .get(BUDDY_DB_FILENAME)
        .ok_or("missing buddy.db record in db-versions.json")?;
    assert_eq!(rec.user_version, 2);
    assert_eq!(
        rec.pre_migration_backup.as_deref(),
        Some("buddy.db.pre-v2.bak")
    );
    assert!(db_v2.checkpoint_and_close()?);

    // Opening v2 DB with v1 binary must fail closed with SchemaDowngrade!
    let downgrade_err = BuddyDb::open(&db_path).err().ok_or("expected downgrade err")?;
    assert_eq!(downgrade_err.error_code(), ErrorCode::UnsupportedVersion);

    // Symlink path must be refused fail-closed!
    let link_path = tmp.path().join("buddy").join("link.db");
    std::os::unix::fs::symlink(&db_path, &link_path)?;
    let sym_err = BuddyDb::open(&link_path).err().ok_or("expected symlink refusal")?;
    assert!(matches!(sym_err, BuddyError::SymlinkRefused(_)));

    Ok(())
}

#[test]
fn buddy_brains_enforce_wildcard_none_reaction_depth_zero_and_self_log_suppression()
-> Result<(), Box<dyn std::error::Error>> {
    // Direct CodeBrain wildcard `_ => None` invariant.
    let code = CodeBrain;
    assert_eq!(code.kind(), BrainKind::Code);
    assert!(code.react(&BrainEvent::new("owod", "error")).is_some());
    assert!(code.react(&BrainEvent::new("macros", "macro.fired")).is_some());
    assert_eq!(code.react(&BrainEvent::new("owod", "unknown.custom.event")), None);
    assert_eq!(code.react(&BrainEvent::new("owod", "rpc")), None);
    assert_eq!(code.react(&BrainEvent::new("buddy", "error")), None);
    assert_eq!(
        code.react(&BrainEvent::new("owod", "error").with_reaction_depth(1)),
        None
    );

    // Runtime loop guardrails + clean switching across code | local_llm | off.
    let mut rt = BuddyBrainRuntime::new(BrainKind::Code);

    // Self-log suppressed cleanly.
    assert_eq!(rt.evaluate(&BrainEvent::new("buddy", "build_green"))?, None);
    assert_eq!(rt.suppressed_self_logs(), 1);

    // reaction_depth > 0 rejected with ErrorCode::CycleDetected.
    let cycle_err = rt
        .evaluate(&BrainEvent::new("owod", "build_green").with_reaction_depth(1))
        .err()
        .ok_or("expected CycleDetected")?;
    assert_eq!(cycle_err.error_code(), ErrorCode::CycleDetected);
    assert_eq!(rt.rejected_cycles(), 1);

    // Switch to LocalLlm with a local model file and validated voice_prompt.
    let tmp = TempDir::new("llm");
    let fake_model = tmp.path().join("tiny.gguf");
    fs::write(&fake_model, b"GGUF")?;
    let mut llm = LocalLlmBrain::new(
        Some(fake_model),
        Some("You are Pincer, snappy crab guard.".to_owned()),
    )?;
    assert!(llm.model_loaded());
    rt.set_local_llm(llm.clone());
    rt.set_kind(BrainKind::LocalLlm);
    let llm_react = rt
        .evaluate(&BrainEvent::new("owod", "build_green"))?
        .ok_or("expected LocalLlm reaction")?;
    assert!(
        llm_react
            .quip
            .as_deref()
            .is_some_and(|q| q.contains("You are Pincer"))
    );
    // Still returns None for unknown events under LocalLlm!
    assert_eq!(rt.evaluate(&BrainEvent::new("owod", "unrecognized"))?, None);

    // Low-battery fallback gracefully drops back to CodeBrain quips.
    llm.set_low_battery_fallback(true);
    assert!(!llm.model_loaded());
    rt.set_local_llm(llm);
    let fallback_react = rt
        .evaluate(&BrainEvent::new("owod", "build_green"))?
        .ok_or("expected fallback reaction")?;
    assert_eq!(fallback_react.quip.as_deref(), Some("all checks green!"));

    // Switch to Off -> always None.
    rt.set_kind(BrainKind::Off);
    assert_eq!(OffBrain.kind(), BrainKind::Off);
    assert_eq!(rt.evaluate(&BrainEvent::new("owod", "error"))?, None);
    assert_eq!(rt.evaluate(&BrainEvent::new("owod", "build_green"))?, None);

    Ok(())
}

#[test]
fn declarative_prop_fsm_temple_brazier_tamagotchi_soft_floor_and_minigame_seam()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. Declarative JSON FSM prop: `temple-brazier`.
    let fixture_path =
        workspace_root().join("spec/schemas/v2/fixtures/valid/prop-pack-temple-brazier.json");
    let raw = fs::read_to_string(&fixture_path)?;
    let PackManifest::Prop(prop_pack) = parse_manifest_str(&raw, true)? else {
        return Err("fixture was not a PropPack".into());
    };
    let mut fsm = PropFsm::new(*prop_pack, 1_000)?;
    assert_eq!(fsm.current_state(), "smoldering");

    // Double-tap ignites smoldering -> flaring with audio cue.
    let tr1 = fsm
        .handle_event(PropTriggerEvent::DoubleTap, 1_000)
        .ok_or("expected double_tap transition")?;
    assert_eq!(tr1.from_state, "smoldering");
    assert_eq!(tr1.to_state, "flaring");
    assert_eq!(tr1.audio_cue.as_deref(), Some("brazier.ignite"));

    // auto_next after 4000ms transitions flaring -> embers.
    assert!(fsm.tick(4_999).is_none());
    let tr2 = fsm.tick(5_000).ok_or("expected flaring -> embers auto_next")?;
    assert_eq!(tr2.to_state, "embers");
    assert!(tr2.automatic);

    // auto_next after 8000ms transitions embers -> smoldering.
    assert!(fsm.tick(12_999).is_none());
    let tr3 = fsm.tick(13_000).ok_or("expected embers -> smoldering auto_next")?;
    assert_eq!(tr3.to_state, "smoldering");

    // Wildcard build_green transitions from any state -> flaring; cooldown (1000ms) throttles bursts.
    assert!(fsm.handle_event(PropTriggerEvent::BuildGreen, 14_000).is_some());
    assert!(fsm.handle_event(PropTriggerEvent::BuildGreen, 14_500).is_none());

    // 2. Non-punishing soft-floor Tamagotchi stats.
    let mut stats = TamagotchiStats {
        happiness: 75,
        energy: 70,
        focus_xp: 100,
    };
    // Boring mode pauses decay completely.
    let paused = stats.tick_elapsed(86_400_000, true, false);
    assert_eq!(paused.delta_happiness, 0);
    assert_eq!(paused.delta_energy, 0);
    assert_eq!(stats.happiness, 75);
    assert_eq!(stats.energy, 70);
    assert_eq!(stats.focus_xp, 100);

    // Extreme active elapsed time clamps cleanly to soft floors (40 / 30) and never decays XP!
    let _ = stats.tick_elapsed(86_400_000, false, false);
    assert_eq!(stats.happiness, HAPPINESS_MIN);
    assert_eq!(stats.energy, ENERGY_MIN);
    assert_eq!(stats.focus_xp, 100);

    // Sleeping recharges energy back to 100 without dropping happiness.
    let _ = stats.tick_elapsed(3_600_000, false, true);
    assert_eq!(stats.energy, ENERGY_MAX);
    assert_eq!(stats.happiness, HAPPINESS_MIN);

    // Care action boosts happiness & monotonic XP.
    let care = stats.apply_action(CareAction::Pet);
    assert!(care.delta_happiness > 0);
    assert!(stats.focus_xp > 100);

    // 3. Compiled Rust MiniGame trait seam (`crabby-jump`).
    let mut game = create_minigame(CRABBY_JUMP_ID)?;
    game.reset(42);
    assert!(game.is_running());
    let start_frame = game.render_frame();
    assert!(!start_frame.jumping);

    let jump_step = game.on_input(MiniGameInput::Jump, 1_000);
    assert!(jump_step.frame.jumping);
    assert_eq!(jump_step.audio_cue.as_deref(), Some("minigame.jump"));
    assert!(jump_step.frame.score > 0);

    let draw_cmds = jump_step.frame.to_hw_draw_cmds();
    for cmd in &draw_cmds {
        cmd.validate()?;
    }
    let shm_bytes = jump_step.frame.encode_shm_bytes()?;
    assert!(shm_bytes.len() < 2048);

    Ok(())
}

#[test]
fn audio_opt_in_speak_hard_mute_and_hw_display_active_zero_work_gate()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("audio_hw");
    let buddy_root = tmp.path().join("buddy");
    let _ = write_pincer_buddy(&buddy_root, 5)?;
    let _ = write_temple_brazier_prop(&buddy_root)?;

    let clock = FakeClock::new(10_000);
    let cfg = BuddyServiceConfig::new(buddy_root);
    let (mut svc, _) = BuddyService::new_manual(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?;

    // Verify bounded `< 4 KiB` ambient StateTable payload.
    let ambient_map = svc.ambient_state_map()?;
    let ambient_bytes = serde_json::to_vec(&ambient_map)?;
    assert!(ambient_bytes.len() < MAX_STATE_PAYLOAD_BYTES);

    // Default state: display.audio == false AND hw.display_active == false -> ZERO AudioCmd and ZERO HW calls!
    let (_, effects_inactive) = svc.observe_log_event(&BrainEvent::new("owod", "build_green"))?;
    assert!(effects_inactive.audio_cmds.is_empty());
    assert!(effects_inactive.hw_calls.is_empty());
    assert_eq!(svc.hw_status().upload_calls, 0);
    assert_eq!(svc.hw_status().draw_calls, 0);

    // Even starting & stepping a mini-game while `hw.display_active == false` emits ZERO HW calls!
    let start_out = svc.dispatch_action("minigame_start", &Map::new())?;
    assert!(start_out.effects.hw_calls.is_empty());
    let mut jump_args = Map::new();
    jump_args.insert("input".into(), json!("jump"));
    let jump_out = svc.dispatch_action("minigame_input", &jump_args)?;
    assert!(jump_out.effects.hw_calls.is_empty());
    assert_eq!(svc.hw_status().upload_calls, 0);
    assert_eq!(svc.hw_status().draw_calls, 0);
    let _ = svc.dispatch_action("minigame_stop", &Map::new())?;

    // Opt into `display.audio = true` -> cues emit!
    // Note: the earlier `build_green` auto-propagated to `temple-brazier` (`smoldering` -> `flaring`);
    // advance clock by 4000ms (`flaring` -> `embers`) and 8000ms (`embers` -> `smoldering`) to reset.
    clock.advance(4_000);
    let _ = svc.tick()?;
    clock.advance(8_000);
    let _ = svc.tick()?;

    let mut audio_cfg = Map::new();
    audio_cfg.insert("display.audio".into(), json!(true));
    let _ = svc.apply_config_map(&audio_cfg)?;

    let mut prop_args = Map::new();
    prop_args.insert("prop_id".into(), json!("temple-brazier"));
    prop_args.insert("event".into(), json!("double_tap"));
    let prop_out = svc.dispatch_action("prop_event", &prop_args)?;
    assert!(matches!(
        prop_out.effects.audio_cmds.first(),
        Some(AudioCmd::PlayCue { cue_id, .. }) if cue_id == "brazier.ignite"
    ));

    // Fail-closed `OwO Speak` `Listening` hard-mute immediately emits SetMute + Stop and suppresses cues!
    let mute_effects = svc.set_speak_listening(true);
    assert!(matches!(
        mute_effects.audio_cmds.first(),
        Some(AudioCmd::SetMute { muted: true, .. })
    ));
    assert!(matches!(
        mute_effects.audio_cmds.get(1),
        Some(AudioCmd::Stop { cue_id: None })
    ));
    let (_, muted_effects) = svc.observe_log_event(&BrainEvent::new("owod", "build_green"))?;
    assert!(muted_effects.audio_cmds.is_empty());

    // Clear Speak Listening -> audio resumes cleanly.
    let unmute = svc.set_speak_listening(false);
    assert!(matches!(
        unmute.audio_cmds.first(),
        Some(AudioCmd::SetMute { muted: false, .. })
    ));

    // Activate `hw.display_active == true` -> emits `hw.lease_acquire` ONLY (never draws with fake lease_id!).
    let hw_on = svc.set_hw_display_active(true, false);
    assert_eq!(hw_on.hw_calls.len(), 1);
    assert_eq!(hw_on.hw_calls[0].action, "lease_acquire");

    // Before lease is confirmed, observe_log emits asset_upload (cached) and ZERO fake-lease draw!
    let (_, pre_lease_push) = svc.observe_log_event(&BrainEvent::new("owod", "build_green"))?;
    assert_eq!(pre_lease_push.hw_calls.len(), 1);
    assert_eq!(pre_lease_push.hw_calls[0].action, "asset_upload");
    assert_eq!(svc.hw_status().upload_calls, 1);
    assert_eq!(svc.hw_status().draw_calls, 0);

    // Confirm Tier 1 lease -> subsequent ambient draws reuse the cached BLAKE3 asset AND keep BlitAsset!
    svc.record_hw_lease_acquired(1, "lease_t1_000001".to_owned());
    let expected_badge_hash =
        compute_hw_asset_blake3(16, 16, &[owo_buddyd::rgb8_to_rgb565(255, 106, 92); 256]);
    let (_, hw_push1) = svc.observe_log_event(&BrainEvent::new("owod", "build_green"))?;
    assert_eq!(hw_push1.hw_calls.len(), 1);
    assert_eq!(hw_push1.hw_calls[0].action, "draw");
    let cmds_json = serde_json::to_string(&hw_push1.hw_calls[0].arguments["commands"])?;
    assert!(
        cmds_json.contains(&expected_badge_hash),
        "ambient draw must include BlitAsset with width||height||pixels BLAKE3 digest on draw #2+"
    );
    assert_eq!(svc.hw_status().upload_calls, 1);
    assert_eq!(svc.hw_status().draw_calls, 1);

    // Next draw also reuses cached BLAKE3 asset (0 duplicate uploads!).
    let (_, hw_push2) = svc.observe_log_event(&BrainEvent::new("macros", "macro.fired"))?;
    assert_eq!(hw_push2.hw_calls.len(), 1);
    assert_eq!(hw_push2.hw_calls[0].action, "draw");
    assert_eq!(svc.hw_status().upload_calls, 1);
    assert_eq!(svc.hw_status().draw_calls, 2);

    Ok(())
}

#[test]
fn live_owod_hub_registration_shm_minigame_and_boring_mode_clean_exit()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("live_hub");
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    let shm_dir = hub_root.join("shm");
    fs::create_dir_all(&shm_dir)?;
    fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;
    let buddy_root = tmp.path().join("buddy");
    let _ = write_pincer_buddy(&buddy_root, 11)?;
    let _ = write_temple_brazier_prop(&buddy_root)?;

    let sock_path = tmp.path().join("owod.sock");
    let hub_cfg = HubConfig::in_dir(&hub_root);
    let hub = MicrokernelHub::open(hub_cfg)?;
    let mut hub_server = HubServer::bind(&sock_path, hub)?;

    let clock = FakeClock::new(50_000);
    let cfg = BuddyServiceConfig::new(buddy_root.clone());
    let (svc, _) = BuddyService::new_manual(cfg, Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>)?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let shutdown = Arc::new(AtomicBool::new(false));

    let sock_clone = sock_path.clone();
    let svc_clone = Arc::clone(&shared_svc);
    let shut_clone = Arc::clone(&shutdown);
    let daemon_handle = thread::spawn(move || run_owod_service_loop(&sock_clone, svc_clone, shut_clone));

    // Connect an independent control client to `owod.sock` to drive `service_id = "buddy"`.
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
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("buddyd-test-client-{pid}"),
        },
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;

    // Wait briefly for `buddy` registration to land on `owod`.
    let mut registered = false;
    for _ in 0..50 {
        if let Ok(res) = client.call("service.discover", Map::new()) {
            if let Some(products) = res.get("products").and_then(Value::as_array) {
                if products
                    .iter()
                    .any(|s| s.get("service_id").and_then(Value::as_str) == Some(BUDDY_SERVICE_ID))
                {
                    registered = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(registered, "owo-buddyd did not register service_id='buddy'");

    // 1. Query `buddy.status` via `service.call`.
    let status_res = call_buddy(&mut client, "status", Map::new())?;
    assert_eq!(status_res["service_id"], json!("buddy"));
    assert_eq!(status_res["active_buddy_id"], json!("pincer"));
    assert_eq!(status_res["pack_index"]["pack_rev"], json!(1));

    // 2. Start mini-game, open `stream.open` `shm` over `SCM_RIGHTS` on a dedicated viewer client,
    // and receive live jump frame straight out of seqlock shared memory!
    let _ = call_buddy(&mut client, "minigame_start", Map::new())?;

    let mut viewer = CtlClient::connect_with_policy(
        &sock_path,
        Duration::from_secs(5),
        &PeerAuthPolicy::default(),
    )?;
    let _ = viewer.handshake(&HelloParams {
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
            instance_id: format!("buddyd-test-viewer-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;
    let mut viewer_io = viewer.into_inner();

    let open_params = StreamOpenParams {
        service_id: BUDDY_SERVICE_ID.to_owned(),
        purpose: "minigame_frame".to_owned(),
        transports: vec![StreamTransport::Shm],
        fd_kind: Some(StreamFdKind::Shm),
        max_bytes: Some(4096),
        host_id: None,
        extra: Map::new(),
    };
    let open_map: Map<String, Value> = match serde_json::to_value(&open_params)? {
        Value::Object(m) => m,
        _ => return Err("StreamOpenParams not object".into()),
    };
    write_frame(
        &mut viewer_io,
        &Envelope::Req {
            id: 99,
            method: "stream.open".into(),
            params: open_map,
        },
        MAX_FRAME_BYTES,
    )?;
    let open_env = read_frame(&mut viewer_io, MAX_FRAME_BYTES)?;
    let Envelope::ResOk { result, .. } = open_env else {
        return Err(format!("expected ResOk for stream.open, got {open_env:?}").into());
    };
    let opened: StreamOpenResult = serde_json::from_value(Value::Object(result))?;
    assert_eq!(opened.transport, StreamTransport::Shm);
    assert_eq!(opened.fd_kind, Some(StreamFdKind::Shm));

    let mut tag = [0u8; 4];
    let (n_tag, shm_fd) = recv_stream_fd(viewer_io.as_raw_fd(), &mut tag, StreamFdKind::Shm)?;
    assert_eq!(n_tag, 4);
    assert_eq!(u32::from_be_bytes(tag), opened.stream_id);
    let shm_reader = ShmRegion::map_from_fd(&shm_fd, false)?;

    // Send jump input and read zero-copy seqlock frame out of `shm`!
    let mut jump_args = Map::new();
    jump_args.insert("input".into(), json!("jump"));
    let _ = call_buddy(&mut client, "minigame_input", jump_args)?;

    let mut frame_opt = None;
    let mut buf = Vec::new();
    for _ in 0..30 {
        if shm_reader.read_slot(&mut buf, 16).is_ok() && !buf.is_empty() {
            let parsed: MiniGameFrame = serde_json::from_slice(&buf)?;
            if parsed.jumping {
                frame_opt = Some(parsed);
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    let frame = frame_opt.ok_or("did not receive jumping MiniGameFrame over shm")?;
    assert_eq!(frame.game_id, CRABBY_JUMP_ID);
    assert!(frame.jumping);

    // 3. Trigger Boring mode -> clean WAL checkpoint + daemon self-exit (`0 MB` footprint)!
    assert!(should_self_exit("boring"));
    assert!(!should_self_exit("fun"));
    let mut boring_args = Map::new();
    boring_args.insert("display.mode".into(), json!("boring"));
    let boring_res = call_buddy(&mut client, "config_sync", boring_args)?;
    assert_eq!(boring_res["boring_exit_requested"], json!(true));

    let exit_reason = daemon_handle
        .join()
        .map_err(|_| "daemon thread panicked")??;
    assert_eq!(exit_reason, DaemonExitReason::BoringMode);

    // Verify `buddy.db` WAL was truncated cleanly on Boring-mode exit!
    let wal_file = buddy_root.join("buddy.db-wal");
    if wal_file.exists() {
        assert_eq!(fs::metadata(&wal_file)?.len(), 0);
    }

    drop(viewer_io);
    drop(client);
    hub_server.stop();
    Ok(())
}

fn call_buddy(
    client: &mut CtlClient<UnixStream>,
    action: &str,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let call = ServiceCallParams {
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
    let map = match serde_json::to_value(&call)? {
        Value::Object(m) => m,
        _ => return Err("ServiceCallParams not object".into()),
    };
    Ok(client.call("service.call", map)?)
}

#[cfg(target_os = "macos")]
#[test]
fn macos_live_fsevents_watcher_starts_and_stops_cleanly() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("fsevents_live");
    let buddy_root = tmp.path().join("buddy");
    let _ = write_pincer_buddy(&buddy_root, 21)?;

    let cfg = BuddyServiceConfig::new(buddy_root);
    let svc = BuddyService::new_live(cfg)?;
    assert_eq!(svc.pack_rev(), 1);
    assert!(svc.pack_snapshot().buddies.contains_key("pincer"));
    drop(svc);
    Ok(())
}

#[test]
fn regression_awake_decay_equipped_gear_animation_fallback_and_notify_guardrails()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("regressions");
    let buddy_root = tmp.path().join("buddy");
    let _ = write_pincer_buddy(&buddy_root, 31)?;

    // Pre-seed equipped_gear in buddy.db and prove BuddyService preserves it across care/events.
    {
        let db = BuddyDb::open(&buddy_root.join(BUDDY_DB_FILENAME))?;
        let mut gear = std::collections::BTreeMap::new();
        gear.insert("hat".to_owned(), "scuba".to_owned());
        db.upsert_profile(&BuddyProfileRow {
            buddy_id: "pincer".to_owned(),
            label: "Pincer".to_owned(),
            stats: TamagotchiStats {
                happiness: 80,
                energy: 80,
                focus_xp: 10,
            },
            equipped_gear: gear,
            updated_ts_ms: 1,
        })?;
        assert!(db.checkpoint_and_close()?);
    }

    let clock = FakeClock::new(1_000);
    let (mut svc, source) = BuddyService::new_manual(
        BuddyServiceConfig::new(buddy_root.clone()),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    assert_eq!(svc.equipped_gear().get("hat").map(String::as_str), Some("scuba"));

    // 1. Watcher ignores `buddy.db*` and `db-versions.json` writes (zero FSEvents self-trigger).
    assert!(!is_pack_watch_path(&buddy_root, &buddy_root.join("buddy.db-wal")));
    assert!(!is_pack_watch_path(&buddy_root, &buddy_root.join("db-versions.json")));
    assert!(is_pack_watch_path(
        &buddy_root,
        &buddy_root.join("global/buddies/pincer/sheet.png")
    ));
    source.push_event(buddy_root.join("buddy.db-wal"));
    let _ = svc.tick()?;
    clock.advance(500);
    let tick_after_db = svc.tick()?;
    assert!(!tick_after_db.pack_updated);

    // 2. Awake decay ticks cleanly after 10 × 30 s = 300 s (5 minutes).
    for _ in 0..10 {
        clock.advance(30_000);
        let _ = svc.tick()?;
    }
    assert_eq!(svc.stats().happiness, 79);
    assert_eq!(svc.stats().energy, 79);

    // 3. `buddy.care` preserves `equipped_gear` in memory and in `buddy.db`.
    let mut care_args = Map::new();
    care_args.insert("action".into(), json!("pet"));
    let _ = svc.dispatch_action("care", &care_args)?;
    assert_eq!(svc.equipped_gear().get("hat").map(String::as_str), Some("scuba"));

    // 4. `buddy.animate` unknown slug falls back cleanly without error.
    let mut anim_args = Map::new();
    anim_args.insert("animation".into(), json!("nonexistent_pose"));
    let anim_out = svc.dispatch_action("animate", &anim_args)?;
    assert_eq!(anim_out.result["requested"], json!("nonexistent_pose"));
    assert_ne!(anim_out.result["resolved"], json!("nonexistent_pose"));

    // 5. `handle_notify` routes `events.emit` for `config.changed` and `speak.*`, rejects spoofed
    //    `state.delta`, fails closed on `reaction_depth: 256` / `"bad"`, and handles `hub.draining`.
    let mut cfg_ev = Map::new();
    cfg_ev.insert("topic".into(), json!("config.changed"));
    cfg_ev.insert("payload".into(), json!({"changed_keys": ["display.mode"]}));
    let cfg_eff = svc.handle_notify("events.emit", &cfg_ev)?;
    assert!(cfg_eff.refresh_config);

    let mut audio_on = Map::new();
    audio_on.insert("display.audio".into(), json!(true));
    let _ = svc.apply_config_map(&audio_on)?;
    let mut speak_ev = Map::new();
    speak_ev.insert("topic".into(), json!("speak.state"));
    speak_ev.insert("payload".into(), json!({"state": "Listening"}));
    let speak_eff = svc.handle_notify("events.emit", &speak_ev)?;
    assert!(matches!(
        speak_eff.audio_cmds.first(),
        Some(AudioCmd::SetMute { muted: true, .. })
    ));

    // Spoofed `hw.display_active` from wrong `service_id` must be ignored.
    let mut spoof = Map::new();
    spoof.insert("service_id".into(), json!("rogue"));
    spoof.insert("key".into(), json!("hw.display_active"));
    spoof.insert("payload".into(), json!({"active": true}));
    let _ = svc.handle_notify("state.delta", &spoof)?;
    assert!(!svc.hw_status().hw_display_active);

    // Oversize `reaction_depth: 256` and non-integer `"bad"` fail closed (zero reaction, rejected_cycles increments).
    let before_cycles = svc.status().rejected_cycles;
    let mut bad_depth_256 = Map::new();
    bad_depth_256.insert("service".into(), json!("owod"));
    bad_depth_256.insert("kind".into(), json!("error"));
    bad_depth_256.insert("payload".into(), json!({"reaction_depth": 256}));
    let eff256 = svc.handle_notify("log.record", &bad_depth_256)?;
    assert!(!eff256.state_dirty);
    assert_eq!(svc.status().rejected_cycles, before_cycles + 1);

    let mut bad_depth_str = Map::new();
    bad_depth_str.insert("service".into(), json!("owod"));
    bad_depth_str.insert("kind".into(), json!("error"));
    bad_depth_str.insert("payload".into(), json!({"reaction_depth": "one"}));
    let eff_str = svc.handle_notify("log.record", &bad_depth_str)?;
    assert!(!eff_str.state_dirty);
    assert_eq!(svc.status().rejected_cycles, before_cycles + 2);

    // `hub.draining` sets `hub_draining = true`.
    let drain_eff = svc.handle_notify("hub.draining", &Map::new())?;
    assert!(drain_eff.hub_draining);

    // 6. `CrabbyJump` `dt_ms == 0` is a pure no-op and `pack_index_state_map` stays `< 4 KiB`.
    let mut game = create_minigame(CRABBY_JUMP_ID)?;
    game.reset(7);
    let zero_step = game.tick(0, 100);
    assert_eq!(zero_step.frame.tick, 0);
    let idx_bytes = serde_json::to_vec(&svc.pack_index_state_map()?)?;
    assert!(idx_bytes.len() < MAX_STATE_PAYLOAD_BYTES);

    // Verify `equipped_gear` persisted intact in `buddy.db` after clean shutdown.
    let (checkpointed, _) = svc.shutdown_for_boring_mode()?;
    assert!(checkpointed);
    let reopen = BuddyDb::open(&buddy_root.join(BUDDY_DB_FILENAME))?;
    let row = reopen.get_profile("pincer")?.ok_or("missing pincer row")?;
    assert_eq!(row.equipped_gear.get("hat").map(String::as_str), Some("scuba"));
    Ok(())
}

#[test]
fn real_png32_buddy_sheet_blits_64x64_rgb565_frames_with_blake3_dedup_and_hud()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new("real_png32_blit");
    let buddy_root = tmp.path().join("buddy");
    let pincer_dir = buddy_root.join("global").join("buddies").join("pincer");
    fs::create_dir_all(&pincer_dir)?;
    let spec_dir = workspace_root().join("spec/buddies/pincer");
    fs::copy(spec_dir.join("buddy.json"), pincer_dir.join("buddy.json"))?;
    fs::copy(spec_dir.join("sheet.png"), pincer_dir.join("sheet.png"))?;

    let clock = FakeClock::new(10_000);
    let (mut svc, _) = BuddyService::new_manual(
        BuddyServiceConfig::new(buddy_root),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;

    // Zero PNG decode / upload / draw when `hw.display_active == false`.
    let (_, inactive_eff) = svc.observe_log_event(&BrainEvent::new("owod", "build_green"))?;
    assert!(inactive_eff.hw_calls.is_empty());
    assert_eq!(svc.hw_status().upload_calls, 0);

    // Enable hardware display & confirm Tier 1 lease.
    let lease_eff = svc.set_hw_display_active(true, false);
    assert_eq!(lease_eff.hw_calls.len(), 1);
    assert_eq!(lease_eff.hw_calls[0].action, "lease_acquire");
    svc.record_hw_lease_acquired(1, "lease_t1_real_png".to_owned());

    // First `build_green` uploads 64x64 (4096 u16 RGB565 pixels) from row 1 (`waving`) and draws BlitAsset.
    let (_, eff1) = svc.observe_log_event(&BrainEvent::new("owod", "build_green"))?;
    assert_eq!(eff1.hw_calls.len(), 2);
    assert_eq!(eff1.hw_calls[0].action, "asset_upload");
    assert_eq!(eff1.hw_calls[0].arguments["width"], json!(64));
    assert_eq!(eff1.hw_calls[0].arguments["height"], json!(64));
    let uploaded_pixels = eff1.hw_calls[0].arguments["pixels_rgb565"]
        .as_array()
        .ok_or("missing pixels_rgb565 array")?;
    assert_eq!(uploaded_pixels.len(), 64 * 64);
    let first_digest = eff1.hw_calls[0]
        .asset_digest
        .clone()
        .ok_or("missing asset_digest")?;
    assert_eq!(eff1.hw_calls[1].action, "draw");
    let draw1_json = serde_json::to_string(&eff1.hw_calls[1].arguments["commands"])?;
    assert!(draw1_json.contains(&first_digest));
    assert_eq!(svc.hw_status().upload_calls, 1);

    // Repeating `build_green` reuses cached 64x64 frame with ZERO duplicate `asset_upload`.
    let (_, eff2) = svc.observe_log_event(&BrainEvent::new("owod", "build_green"))?;
    assert_eq!(eff2.hw_calls.len(), 1);
    assert_eq!(eff2.hw_calls[0].action, "draw");
    assert_eq!(svc.hw_status().upload_calls, 1);

    // Switching pose to `build_fail` (`alarmed`, row 3) uploads the distinct 64x64 alarmed frame.
    let (_, eff3) = svc.observe_log_event(&BrainEvent::new("owod", "build_fail"))?;
    assert_eq!(eff3.hw_calls.len(), 2);
    assert_eq!(eff3.hw_calls[0].action, "asset_upload");
    let alarmed_digest = eff3.hw_calls[0]
        .asset_digest
        .clone()
        .ok_or("missing alarmed digest")?;
    assert_ne!(alarmed_digest, first_digest);
    assert_eq!(svc.hw_status().upload_calls, 2);

    // Verify CrabbyJump interactive frame with real sheet also validates and uses BlitAsset.
    let start_out = svc.dispatch_action("minigame_start", &Map::new())?;
    assert_eq!(start_out.effects.hw_calls[0].action, "lease_acquire");
    svc.record_hw_lease_acquired(2, "lease_t2_real_png".to_owned());
    let mut jump_args = Map::new();
    jump_args.insert("input".into(), json!("jump"));
    let jump_out = svc.dispatch_action("minigame_input", &jump_args)?;
    let has_draw = jump_out
        .effects
        .hw_calls
        .iter()
        .find(|c| c.action == "draw")
        .ok_or("expected interactive hw.draw")?;
    let jump_json = serde_json::to_string(&has_draw.arguments["commands"])?;
    assert!(jump_json.contains("blit_asset"));

    Ok(())
}

#[test]
fn buddy_crud_rpcs_list_select_equip_persist_and_manifest_fits_8kib()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. Manifest advertises buddy.list, buddy.select, and buddy.equip under 8 KiB cap.
    let manifest = owo_buddyd::service::build_ability_manifest();
    let names: Vec<&str> = manifest.commands.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"buddy.list"));
    assert!(names.contains(&"buddy.select"));
    assert!(names.contains(&"buddy.equip"));
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    assert!(
        manifest_bytes.len() <= 8_192,
        "ability manifest size {} exceeds 8 KiB cap",
        manifest_bytes.len()
    );

    // 2. Seed two real buddies (pincer + another) and starter-crown gear pack.
    let tmp = TempDir::new("buddy_crud_rpcs");
    let buddy_root = tmp.path().join("buddy");
    let spec_root = workspace_root().join("spec");
    for bid in ["pincer", "byte"] {
        let src = spec_root.join("buddies").join(bid);
        let dst = buddy_root.join("global").join("buddies").join(bid);
        fs::create_dir_all(&dst)?;
        fs::copy(src.join("buddy.json"), dst.join("buddy.json"))?;
        fs::copy(src.join("sheet.png"), dst.join("sheet.png"))?;
    }
    let gear_src = spec_root.join("packs/gear/starter-crown");
    let gear_dst = buddy_root.join("global").join("gear").join("starter-crown");
    fs::create_dir_all(&gear_dst)?;
    fs::copy(gear_src.join("gear.json"), gear_dst.join("gear.json"))?;
    fs::copy(gear_src.join("crown.svg"), gear_dst.join("crown.svg"))?;

    let clock = FakeClock::new(20_000);
    let (mut svc, _) = BuddyService::new_manual(
        BuddyServiceConfig::new(buddy_root.clone()),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;

    // 3. buddy.list returns loaded buddies, active marker, and loaded gear.
    let list_out = svc.dispatch_action("buddy.list", &Map::new())?;
    let buddies = list_out.result["buddies"]
        .as_array()
        .ok_or("missing buddies array")?;
    assert!(buddies.iter().any(|b| b["id"] == json!("pincer")));
    assert!(buddies.iter().any(|b| b["id"] == json!("byte")));
    let active_count = buddies
        .iter()
        .filter(|b| b["active"] == json!(true))
        .count();
    assert_eq!(active_count, 1);
    let gear = list_out.result["gear"]
        .as_array()
        .ok_or("missing gear array")?;
    assert!(gear.iter().any(|g| g["id"] == json!("starter-crown")));

    // 4. buddy.select switches buddy to pincer and persists across reopen.
    let mut select_args = Map::new();
    select_args.insert("buddy_id".into(), json!("pincer"));
    let select_out = svc.dispatch_action("buddy.select", &select_args)?;
    assert_eq!(select_out.result["active_buddy_id"], json!("pincer"));
    assert!(select_out.effects.state_dirty);

    // Reject unknown buddy_id and traversal fail-closed.
    let mut bad_sel = Map::new();
    bad_sel.insert("buddy_id".into(), json!("../pincer"));
    assert!(svc.dispatch_action("buddy.select", &bad_sel).is_err());
    bad_sel.insert("buddy_id".into(), json!("ghost_buddy"));
    assert!(svc.dispatch_action("buddy.select", &bad_sel).is_err());

    // 5. buddy.equip validates against loaded gear packs, persists, and rejects bad gear/traversal.
    let mut equip_args = Map::new();
    equip_args.insert("slot".into(), json!("hat"));
    equip_args.insert("gear_id".into(), json!("starter-crown"));
    let equip_out = svc.dispatch_action("buddy.equip", &equip_args)?;
    assert_eq!(
        equip_out.result["equipped_gear"]["hat"],
        json!("starter-crown")
    );
    assert!(equip_out.effects.state_dirty);

    // Reject unknown gear, wrong slot, and traversal.
    for (slot, gid) in [
        ("hat", "nonexistent-hat"),
        ("accessory", "starter-crown"),
        ("hat", "../starter-crown"),
        ("../slot", "starter-crown"),
    ] {
        let mut bad_eq = Map::new();
        bad_eq.insert("slot".into(), json!(slot));
        bad_eq.insert("gear_id".into(), json!(gid));
        assert!(
            svc.dispatch_action("buddy.equip", &bad_eq).is_err(),
            "expected equip failure for slot={slot} gear={gid}"
        );
    }

    // 6. Drop and reopen BuddyService against same buddy.db -> verify active buddy & gear persist!
    let _ = svc.shutdown_for_boring_mode()?;
    drop(svc);

    let (mut reopened, _) = BuddyService::new_manual(
        BuddyServiceConfig::new(buddy_root),
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    assert_eq!(reopened.status().active_buddy_id, "pincer");
    assert_eq!(
        reopened.equipped_gear().get("hat").map(String::as_str),
        Some("starter-crown")
    );

    // 7. Unequip with gear_id: null removes the slot cleanly.
    let mut unequip_args = Map::new();
    unequip_args.insert("slot".into(), json!("hat"));
    unequip_args.insert("gear_id".into(), Value::Null);
    let unequip_out = reopened.dispatch_action("buddy.equip", &unequip_args)?;
    assert!(unequip_out.result["equipped_gear"].get("hat").is_none());
    Ok(())
}
