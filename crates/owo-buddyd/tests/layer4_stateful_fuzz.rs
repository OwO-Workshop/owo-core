//! Layer 4 stateful sequence fuzzer for `owo-buddyd` (`CHARTER.md` Pillar 4, Almanac Ch 1 & Ch 3):
//! exercises seeded stateful sequences across `BuddyService`, `PackWatcher<ManualFsEventSource>`
//! two-stage debounce (`SimClock`), `BuddyDb` SQLite ledger, `BuddyBrain` untrusted LLM-JSON
//! validation (`parse_and_validate_ask_json`) & infinite-loop guardrails, Tamagotchi care
//! soft-floors, `CrabbyJump` MiniGame, Speak hard-mute, and `IdempotencyTable` replay/conflict —
//! verified against an independent direct-SQLite `buddy.db` `ledger` + `pack_rev` effect-counting
//! oracle with automatic `ddmin` shrinking and fault-injected checker self-tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use owo_buddyd::{
    parse_and_validate_ask_json, BrainEvent, BuddyService, BuddyServiceConfig, BUDDY_DB_FILENAME,
    CRABBY_JUMP_ID, DEBOUNCE_STAGE1_MS, DEBOUNCE_STAGE2_MS, ENERGY_MAX, ENERGY_MIN, HAPPINESS_MAX,
    HAPPINESS_MIN,
};
use owo_ctl::fuzz::{
    run_stateful_fuzzer, shrink_failing_sequence, EffectCounter, FuzzBudget, FuzzTempDir,
    SplitMix64,
};
use owo_ctl::{
    AudioCmd, CallerIdentity, Clock, ErrorCode, ForwardedServiceCall, IdempotencyTable, PeerRole,
    SimClock,
};
use owo_packs::encode_rgba_png;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn write_valid_pincer_pack(buddy_root: &Path, fill: u8) -> Result<PathBuf, String> {
    let dir = buddy_root.join("global").join("buddies").join("pincer");
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir pincer: {e}"))?;
    let spec_pincer = workspace_root().join("spec/buddies/pincer/buddy.json");
    let json_bytes = fs::read(&spec_pincer).map_err(|e| format!("read spec pincer: {e}"))?;
    let manifest_path = dir.join("buddy.json");
    fs::write(&manifest_path, json_bytes).map_err(|e| format!("write buddy.json: {e}"))?;
    // Pincer spec: 64x64, 4 rows, 8 frames/row => 512x256 RGBA PNG.
    let rgba = vec![fill; 512 * 256 * 4];
    let png = encode_rgba_png(512, 256, &rgba).map_err(|e| format!("encode pincer png: {e}"))?;
    fs::write(dir.join("sheet.png"), png).map_err(|e| format!("write sheet.png: {e}"))?;
    Ok(manifest_path)
}

fn write_corrupt_pincer_update(buddy_root: &Path, kind: u8) -> Result<PathBuf, String> {
    let dir = buddy_root.join("global").join("buddies").join("pincer");
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir pincer: {e}"))?;
    let manifest_path = dir.join("buddy.json");
    match kind % 4 {
        0 => {
            // Corrupt JSON in buddy.json.
            fs::write(&manifest_path, b"{broken json!!!").map_err(|e| format!("write bad json: {e}"))?;
            Ok(manifest_path)
        }
        1 => {
            // Truncated PNG missing IEND.
            let sheet = dir.join("sheet.png");
            fs::write(&sheet, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").map_err(|e| format!("write trunc png: {e}"))?;
            Ok(sheet)
        }
        2 => {
            // Strictly 1-file buddy isolation violation (extra overlay json).
            let extra = dir.join("overlay.json");
            fs::write(&extra, b"{\"override\":true}").map_err(|e| format!("write overlay: {e}"))?;
            Ok(extra)
        }
        _ => {
            // Oversized voice_prompt > 280 chars.
            let spec_pincer = workspace_root().join("spec/buddies/pincer/buddy.json");
            let mut val: Value = serde_json::from_slice(
                &fs::read(&spec_pincer).map_err(|e| format!("read spec pincer: {e}"))?,
            )
            .map_err(|e| format!("parse spec pincer: {e}"))?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("voice_prompt".into(), Value::String("x".repeat(400)));
            }
            fs::write(
                &manifest_path,
                serde_json::to_vec(&val).map_err(|e| format!("encode bad voice_prompt: {e}"))?,
            )
            .map_err(|e| format!("write bad voice_prompt: {e}"))?;
            Ok(manifest_path)
        }
    }
}

/// Independent SQLite reader counting durable rows directly in `buddy.db` `ledger`.
fn read_buddy_ledger_count(db_path: &Path) -> Result<u64, String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open buddy.db ro: {e}"))?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM ledger", [], |r| r.get(0))
        .map_err(|e| format!("count ledger: {e}"))?;
    u64::try_from(count).map_err(|_| format!("negative ledger count {count}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BuddyFuzzOp {
    /// Invoke `buddy.care` through `IdempotencyTable` with optional duplicate replay & conflict.
    CareIdempotent {
        action_idx: u8,
        replay_same_key: bool,
        conflict_retry: bool,
    },
    /// Fuzz `parse_and_validate_ask_json` with adversarial LLM outputs (unknown actions, disallowed
    /// biomes, malformed JSON, control chars, oversized replies).
    FuzzUntrustedLlmJson { kind: u8, seed: u64 },
    /// Exercise `BuddyBrain` loop guardrails (`service="buddy"` self-log, `reaction_depth > 0`
    /// `CycleDetected`, unknown wildcard event `_ => None`).
    BrainLoopGuardrail { kind: u8 },
    /// Hot-reload packs via `ManualFsEventSource` + `SimClock` (`80ms + 120ms` debounce):
    /// valid reload bumps `pack_rev`; corrupt update preserves LKG without advancing `pack_rev`!
    HotReloadPack { valid: bool, variant: u8 },
    /// Toggle Speak listening hard-mute and verify audio mute invariant.
    ToggleSpeakMute { listening: bool },
    /// Start, step, or stop `CrabbyJump` MiniGame and verify bounded projection invariants.
    DriveMiniGame { op_kind: u8 },
    /// Advance `SimClock` across care decay / nap recharge intervals and assert soft-floor bounds.
    AdvanceClockAndTick { delta_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuddyFaultMode {
    None,
    /// Deliberate Almanac Ch 1 counterexample fault: on an exact idempotent replay of `buddy.care`
    /// (e.g. `pet` when happiness is already clamped at 100!), executes a second real `buddy.care`
    /// mutation so final `happiness` snapshot stays IDENTICAL while `buddy.db` `ledger` gets an
    /// extra committed row!
    DuplicateCareLedgerOnReplay,
}

fn generate_buddy_sequence(rng: &mut SplitMix64, len: usize) -> Vec<BuddyFuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(7) {
            0 => BuddyFuzzOp::CareIdempotent {
                action_idx: (rng.next_u64() % 5) as u8,
                replay_same_key: rng.next_bool(),
                conflict_retry: rng.next_bool(),
            },
            1 => BuddyFuzzOp::FuzzUntrustedLlmJson {
                kind: (rng.next_u64() % 6) as u8,
                seed: rng.next_u64(),
            },
            2 => BuddyFuzzOp::BrainLoopGuardrail {
                kind: (rng.next_u64() % 3) as u8,
            },
            3 => BuddyFuzzOp::HotReloadPack {
                valid: rng.next_bool(),
                variant: (rng.next_u64() % 4) as u8,
            },
            4 => BuddyFuzzOp::ToggleSpeakMute {
                listening: rng.next_bool(),
            },
            5 => BuddyFuzzOp::DriveMiniGame {
                op_kind: (rng.next_u64() % 3) as u8,
            },
            _ => BuddyFuzzOp::AdvanceClockAndTick {
                delta_ms: [100, 250, 60_000, 1_800_000][rng.next_usize(4)],
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_buddy_op(op: &BuddyFuzzOp) -> usize {
    match op {
        BuddyFuzzOp::CareIdempotent { .. } => 0,
        BuddyFuzzOp::FuzzUntrustedLlmJson { .. } => 1,
        BuddyFuzzOp::BrainLoopGuardrail { .. } => 2,
        BuddyFuzzOp::HotReloadPack { .. } => 3,
        BuddyFuzzOp::ToggleSpeakMute { .. } => 4,
        BuddyFuzzOp::DriveMiniGame { .. } => 5,
        BuddyFuzzOp::AdvanceClockAndTick { .. } => 6,
    }
}

fn care_action_name(idx: u8) -> &'static str {
    match idx % 5 {
        0 => "pet",
        1 => "feed",
        2 => "play",
        3 => "nap",
        _ => "wake",
    }
}

fn run_buddy_sequence(ops: &[BuddyFuzzOp], fault_mode: BuddyFaultMode) -> Result<(), String> {
    let tmp = FuzzTempDir::new("buddyd-seq")?;
    let buddy_root = tmp.path().join("buddy");
    let db_path = buddy_root.join(BUDDY_DB_FILENAME);
    let _ = write_valid_pincer_pack(&buddy_root, 0x30)?;

    let clock = Arc::new(SimClock::new(10_000));
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&clock) as _;
    let mut cfg = BuddyServiceConfig::new(buddy_root.clone());
    cfg.display_biome = "deep-ocean".to_owned();
    cfg.buddy_enabled = true;
    cfg.display_audio = true;
    let (mut svc, fs_events) =
        BuddyService::new_manual(cfg, clock_dyn).map_err(|e| format!("new_manual: {e}"))?;

    let mut idempotency = IdempotencyTable::default();
    let caller = CallerIdentity {
        pid: Some(5050),
        service_id: None,
        role: Some(PeerRole::Client),
    };

    let init_ledger = read_buddy_ledger_count(&db_path)?;
    let mut ledger_oracle = EffectCounter::new(init_ledger);
    let mut lkg_pack_rev = svc.pack_index_summary().pack_rev;
    let mut lkg_pincer_present = svc.pack_index_summary().buddy_ids.iter().any(|b| b == "pincer");
    if !lkg_pincer_present {
        return Err("initial pack index missing valid pincer buddy".into());
    }
    let mut speak_muted = false;
    let mut key_seq: u64 = 1;
    let mut pack_fill: u8 = 0x40;

    for (step_idx, op) in ops.iter().enumerate() {
        match op {
            BuddyFuzzOp::CareIdempotent {
                action_idx,
                replay_same_key,
                conflict_retry,
            } => {
                let action = care_action_name(*action_idx);
                let ik = format!("ik_buddy_care_{key_seq}");
                key_seq += 1;
                let mut args = Map::new();
                args.insert("action".into(), json!(action));
                let call = ForwardedServiceCall {
                    service_id: "buddy".into(),
                    action: "care".into(),
                    arguments: args,
                    timeout_ms: None,
                    call_stack: Vec::new(),
                    deadline_unix_ms: None,
                    idempotency_key: Some(ik.clone()),
                    target_host: None,
                    approval_token: None,
                    caller_pid: caller.pid,
                    caller_service_id: caller.service_id.clone(),
                    caller_role: caller.role,
                };

                let before_rows = read_buddy_ledger_count(&db_path)?;
                let mut emitted_play_cue_while_muted = false;
                let first = idempotency
                    .run_call_with_clock(&call, clock.as_ref(), |c| {
                        let out = svc
                            .dispatch_action(&c.action, &c.arguments)
                            .map_err(|e| e.to_error_object())?;
                        if speak_muted
                            && out
                                .effects
                                .audio_cmds
                                .iter()
                                .any(|cmd| matches!(cmd, AudioCmd::PlayCue { .. }))
                        {
                            emitted_play_cue_while_muted = true;
                        }
                        Ok(out.result)
                    })
                    .map_err(|e| format!("step {step_idx} buddy.care '{action}' failed: {e:?}"))?;
                if emitted_play_cue_while_muted {
                    return Err(format!(
                        "step {step_idx}: buddy.care emitted AudioCmd::PlayCue while Speak hard-mute active"
                    ));
                }
                let after_first = read_buddy_ledger_count(&db_path)?;
                let delta = after_first.saturating_sub(before_rows);
                if delta != 1 {
                    return Err(format!(
                        "step {step_idx}: buddy.care '{action}' must append exactly 1 ledger row (got {delta})"
                    ));
                }
                ledger_oracle.record_committed(1);
                ledger_oracle.verify_owner_effects(&format!("step {step_idx} care"), after_first)?;

                if *replay_same_key {
                    let before_replay = read_buddy_ledger_count(&db_path)?;
                    if fault_mode == BuddyFaultMode::DuplicateCareLedgerOnReplay {
                        // Deliberate fault: executes `buddy.care` directly bypassing idempotency!
                        // Even if happiness was already clamped at 100, `ledger` gains an extra row!
                        let _ = svc.dispatch_action("care", &call.arguments);
                    } else {
                        let replay = idempotency
                            .run_call_with_clock(&call, clock.as_ref(), |c| {
                                svc.dispatch_action(&c.action, &c.arguments)
                                    .map(|o| o.result)
                                    .map_err(|e| e.to_error_object())
                            })
                            .map_err(|e| format!("step {step_idx} care replay failed: {e:?}"))?;
                        if replay != first {
                            return Err(format!(
                                "step {step_idx}: care replay returned divergent result"
                            ));
                        }
                    }
                    ledger_oracle.record_replayed();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} care replay"),
                        before_replay,
                        read_buddy_ledger_count(&db_path)?,
                    )?;
                }

                if *conflict_retry {
                    let alt_action = care_action_name(action_idx.wrapping_add(1));
                    let mut alt_args = Map::new();
                    alt_args.insert("action".into(), json!(alt_action));
                    let conflict_call = ForwardedServiceCall {
                        arguments: alt_args,
                        ..call
                    };
                    let before_conflict = read_buddy_ledger_count(&db_path)?;
                    match idempotency.run_call_with_clock(&conflict_call, clock.as_ref(), |c| {
                        svc.dispatch_action(&c.action, &c.arguments)
                            .map(|o| o.result)
                            .map_err(|e| e.to_error_object())
                    }) {
                        Err(err) if err.code == ErrorCode::Conflict => {}
                        other => {
                            return Err(format!(
                                "step {step_idx}: conflicting care idempotency_key must fail with Conflict, got {other:?}"
                            ));
                        }
                    }
                    ledger_oracle.record_denied();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} care conflict"),
                        before_conflict,
                        read_buddy_ledger_count(&db_path)?,
                    )?;
                }
            }
            BuddyFuzzOp::FuzzUntrustedLlmJson { kind, seed } => {
                let biomes = vec!["minimal".to_owned(), "deep-ocean".to_owned()];
                let raw = match kind % 6 {
                    0 => format!("not json at all {seed:x} {{{{]]"),
                    1 => json!({
                        "reply": "Switching biome!",
                        "quip": "ok",
                        "pose": "happy",
                        "action": { "type": "set_biome", "biome": "../../etc/passwd" }
                    })
                    .to_string(),
                    2 => json!({
                        "reply": "Running hidden shell!",
                        "quip": "ok",
                        "pose": "working",
                        "action": { "type": "exec_shell", "cmd": "rm -rf /" }
                    })
                    .to_string(),
                    3 => json!({
                        "reply": format!("hello\u{0000}\u{001B}[31mred {}", "A".repeat(800)),
                        "quip": "B".repeat(300),
                        "pose": "INVALID_POSE_999"
                    })
                    .to_string(),
                    4 => json!({
                        "reply": "Petting buddy!",
                        "quip": "yay",
                        "pose": "happy",
                        "action": { "type": "care", "action": "destroy_db" }
                    })
                    .to_string(),
                    _ => json!({
                        "reply": "All clean in deep-ocean.",
                        "quip": "splash",
                        "pose": "cozy",
                        "action": { "type": "set_biome", "biome": "deep-ocean" }
                    })
                    .to_string(),
                };
                let parsed = parse_and_validate_ask_json(&raw, &biomes, None, "steady");
                match kind % 6 {
                    0 => {
                        if parsed.is_ok() {
                            return Err(format!("step {step_idx}: malformed LLM JSON failed OPEN"));
                        }
                    }
                    1 | 2 | 4 => {
                        // Invalid/disallowed workspace actions MUST either fail closed OR drop
                        // the disallowed action (`action == None`); never emit an unauthorized action!
                        if let Ok((_, _, _, Some(act))) = parsed {
                            return Err(format!(
                                "step {step_idx}: disallowed LLM action kind={kind} survived validation: {act:?}"
                            ));
                        }
                    }
                    3 => {
                        // Control chars & NUL MUST be stripped and reply/quip bounded.
                        if let Ok((reply, quip, _, _)) = parsed {
                            if reply.contains('\0') || reply.contains('\x1b') || quip.contains('\0')
                            {
                                return Err(format!(
                                    "step {step_idx}: untrusted LLM output leaked control/ANSI chars"
                                ));
                            }
                        }
                    }
                    _ => {
                        let (_, _, _, act) = parsed
                            .map_err(|e| format!("step {step_idx}: valid LLM JSON rejected: {e}"))?;
                        if act.is_none() {
                            return Err(format!(
                                "step {step_idx}: valid set_biome action was unexpectedly dropped"
                            ));
                        }
                    }
                }
            }
            BuddyFuzzOp::BrainLoopGuardrail { kind } => {
                let before_rows = read_buddy_ledger_count(&db_path)?;
                match kind % 3 {
                    0 => {
                        // Self-log (`service == "buddy"`) MUST be ignored (0 reaction, 0 effects).
                        let ev = BrainEvent::new("buddy", "macro.fired");
                        let (reaction, fx) = svc
                            .observe_log_event(&ev)
                            .map_err(|e| format!("step {step_idx} self-log: {e}"))?;
                        if reaction.is_some() || fx.state_dirty || !fx.hw_calls.is_empty() {
                            return Err(format!(
                                "step {step_idx}: self-log from service='buddy' triggered effects"
                            ));
                        }
                    }
                    1 => {
                        // `reaction_depth > 0` MUST fail closed with `CycleDetected`.
                        let mut ev = BrainEvent::new("macros", "macro.fired");
                        ev.reaction_depth = 1;
                        match svc.observe_log_event(&ev) {
                            Err(err) if err.error_code() == ErrorCode::CycleDetected => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: reaction_depth=1 must fail closed with CycleDetected, got {other:?}"
                                ));
                            }
                        }
                        ledger_oracle.record_denied();
                    }
                    _ => {
                        // Unknown event wildcard MUST return None (0 mutations).
                        let ev = BrainEvent::new("unknown-svc", "random.unmatched.topic");
                        let (reaction, fx) = svc
                            .observe_log_event(&ev)
                            .map_err(|e| format!("step {step_idx} wildcard event: {e}"))?;
                        if reaction.is_some() || !fx.hw_calls.is_empty() {
                            return Err(format!(
                                "step {step_idx}: unmatched wildcard event synthesized reaction/HW intents"
                            ));
                        }
                    }
                }
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} brain guardrail"),
                    before_rows,
                    read_buddy_ledger_count(&db_path)?,
                )?;
            }
            BuddyFuzzOp::HotReloadPack { valid, variant } => {
                // Remove any leftover overlay file from earlier corrupt steps before testing valid reload.
                let overlay = buddy_root
                    .join("global")
                    .join("buddies")
                    .join("pincer")
                    .join("overlay.json");
                if *valid {
                    let _ = fs::remove_file(&overlay);
                    pack_fill = pack_fill.wrapping_add(17);
                    let touched = write_valid_pincer_pack(&buddy_root, pack_fill)?;
                    fs_events.push_event(touched);
                } else {
                    let touched = write_corrupt_pincer_update(&buddy_root, *variant)?;
                    fs_events.push_event(touched);
                }
                // Drive two-stage debounce (`80ms + 120ms`) deterministically with SimClock.
                let _ = svc.tick().map_err(|e| format!("step {step_idx} tick0: {e}"))?;
                clock.advance_ms(DEBOUNCE_STAGE1_MS + 5);
                let _ = svc.tick().map_err(|e| format!("step {step_idx} tick1: {e}"))?;
                clock.advance_ms(DEBOUNCE_STAGE2_MS + 5);
                let _ = svc.tick().map_err(|e| format!("step {step_idx} tick2: {e}"))?;

                let summary = svc.pack_index_summary();
                lkg_pincer_present = summary.buddy_ids.iter().any(|b| b == "pincer");
                if !lkg_pincer_present {
                    return Err(format!(
                        "step {step_idx}: pack reload (valid={valid}) lost LKG pincer buddy!"
                    ));
                }
                if *valid {
                    if summary.pack_rev <= lkg_pack_rev {
                        return Err(format!(
                            "step {step_idx}: valid pack reload with new PNG bytes failed to advance pack_rev ({} <= {lkg_pack_rev})",
                            summary.pack_rev
                        ));
                    }
                    lkg_pack_rev = summary.pack_rev;
                } else {
                    // Clean up corrupt files afterwards so future valid reloads start clean.
                    let _ = fs::remove_file(&overlay);
                    if summary.pack_rev != lkg_pack_rev {
                        return Err(format!(
                            "step {step_idx}: corrupt pack update unexpectedly changed pack_rev ({lkg_pack_rev} -> {})",
                            summary.pack_rev
                        ));
                    }
                }
            }
            BuddyFuzzOp::ToggleSpeakMute { listening } => {
                let fx = svc.set_speak_listening(*listening);
                speak_muted = *listening;
                if svc.status().audio.speak_listening != speak_muted {
                    return Err(format!(
                        "step {step_idx}: Speak hard-mute state diverged from {speak_muted}"
                    ));
                }
                if speak_muted
                    && fx
                        .audio_cmds
                        .iter()
                        .any(|cmd| matches!(cmd, AudioCmd::PlayCue { .. }))
                {
                    return Err(format!(
                        "step {step_idx}: set_speak_listening(true) emitted PlayCue instead of Stop"
                    ));
                }
            }
            BuddyFuzzOp::DriveMiniGame { op_kind } => {
                let before_rows = read_buddy_ledger_count(&db_path)?;
                match op_kind % 3 {
                    0 => {
                        let mut args = Map::new();
                        args.insert("game_id".into(), json!(CRABBY_JUMP_ID));
                        let out = svc
                            .dispatch_action("minigame_start", &args)
                            .map_err(|e| format!("step {step_idx} minigame_start: {e}"))?;
                        if speak_muted
                            && out
                                .effects
                                .audio_cmds
                                .iter()
                                .any(|cmd| matches!(cmd, AudioCmd::PlayCue { .. }))
                        {
                            return Err(format!(
                                "step {step_idx}: minigame_start emitted PlayCue while Speak muted"
                            ));
                        }
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} minigame_start ledger"),
                            before_rows,
                            read_buddy_ledger_count(&db_path)?,
                        )?;
                    }
                    1 => {
                        let mut args = Map::new();
                        args.insert("input".into(), json!("jump"));
                        if let Ok(out) = svc.dispatch_action("minigame_input", &args) {
                            if speak_muted
                                && out
                                    .effects
                                    .audio_cmds
                                    .iter()
                                    .any(|cmd| matches!(cmd, AudioCmd::PlayCue { .. }))
                            {
                                return Err(format!(
                                    "step {step_idx}: minigame_input emitted PlayCue while Speak muted"
                                ));
                            }
                        }
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} minigame_input ledger"),
                            before_rows,
                            read_buddy_ledger_count(&db_path)?,
                        )?;
                    }
                    _ => {
                        let was_active = svc.minigame_state().active;
                        let _ = svc.dispatch_action("minigame_stop", &Map::new());
                        let after_rows = read_buddy_ledger_count(&db_path)?;
                        let delta = after_rows.saturating_sub(before_rows);
                        if !was_active && delta != 0 {
                            return Err(format!(
                                "step {step_idx}: minigame_stop while inactive wrote {delta} ledger rows"
                            ));
                        }
                        if delta > 1 {
                            return Err(format!(
                                "step {step_idx}: minigame_stop wrote {delta} > 1 ledger rows"
                            ));
                        }
                        if delta == 1 {
                            ledger_oracle.record_committed(1);
                        }
                    }
                }
            }
            BuddyFuzzOp::AdvanceClockAndTick { delta_ms } => {
                clock.advance_ms(*delta_ms);
                let _ = svc.tick().map_err(|e| format!("step {step_idx} tick: {e}"))?;
            }
        }

        // Assert non-punishing soft-floor Tamagotchi invariants at EVERY step!
        let amb = svc.ambient_state();
        if !(HAPPINESS_MIN..=HAPPINESS_MAX).contains(&amb.stats.happiness) {
            return Err(format!(
                "step {step_idx}: happiness {} outside soft-floor {HAPPINESS_MIN}..={HAPPINESS_MAX}",
                amb.stats.happiness
            ));
        }
        if !(ENERGY_MIN..=ENERGY_MAX).contains(&amb.stats.energy) {
            return Err(format!(
                "step {step_idx}: energy {} outside soft-floor {ENERGY_MIN}..={ENERGY_MAX}",
                amb.stats.energy
            ));
        }
    }

    ledger_oracle.verify_owner_effects("final buddy.db ledger", read_buddy_ledger_count(&db_path)?)?;
    Ok(())
}

#[test]
fn layer4_owo_buddyd_stateful_packs_brain_care_and_ledger_fuzzer() -> TestResult {
    let budget = FuzzBudget::from_env(0x0628_0005_0001, 28, 10, 18);
    let report = run_stateful_fuzzer(
        "owo-buddyd",
        "pack_reload_llm_json_guardrails_care_minigame_and_ledger",
        budget,
        7,
        generate_buddy_sequence,
        bucket_buddy_op,
        |ops| run_buddy_sequence(ops, BuddyFaultMode::None),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_owo_buddyd_fault_injected_oracle_catches_duplicate_care_ledger_and_shrinks() -> TestResult
{
    let mut rng = SplitMix64::new(0x0628_DEAD_0005);
    let mut noisy = generate_buddy_sequence(&mut rng, 10);
    // Repeated `pet` clamps happiness at 100 so final ambient snapshot looks identical, yet
    // the independent `buddy.db` `ledger` oracle catches the duplicate row!
    noisy.push(BuddyFuzzOp::CareIdempotent {
        action_idx: 0,
        replay_same_key: true,
        conflict_retry: false,
    });
    let err = run_buddy_sequence(&noisy, BuddyFaultMode::DuplicateCareLedgerOnReplay)
        .err()
        .ok_or("independent buddy.db ledger oracle MUST catch duplicate care mutation on replay")?;
    assert!(
        err.contains("forbidden mutation on denied/replayed call"),
        "expected duplicate-ledger diagnostic, got: {err}"
    );
    let shrunk = shrink_failing_sequence(&noisy, |cand| {
        run_buddy_sequence(cand, BuddyFaultMode::DuplicateCareLedgerOnReplay).is_err()
    });
    assert_eq!(
        shrunk.len(),
        1,
        "shrinker must reduce 11-op duplicate-ledger fault to 1 op; got {shrunk:?}"
    );
    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owo-buddyd",
            "self_test": "duplicate_care_ledger_caught_and_shrunk",
            "original_len": noisy.len(),
            "shrunk_len": shrunk.len(),
            "status": "verified"
        })
    );
    Ok(())
}
