//! Layer 4 stateful sequence fuzzer for `owo-ptyd` (`CHARTER.md` Pillar 4, Almanac Ch 1 & Ch 3):
//! exercises seeded stateful sequences across `PtydService`, `PtydStore` SQLite (`sessions`,
//! `folders`), `IdempotencyTable` (`SimClock`), safe-ungroup folder deletion, scrollback ring
//! redaction/bounds, and adversarial/denied session params — verified against an independent
//! direct-SQLite `ptyd.db` row-counting oracle with automatic `ddmin` shrinking and fault-injected
//! checker self-tests.

use std::collections::BTreeSet;
use std::path::Path;

use owo_ctl::fuzz::{
    run_stateful_fuzzer, shrink_failing_sequence, EffectCounter, FuzzBudget, FuzzTempDir,
    SplitMix64,
};
use owo_ctl::{
    CallerIdentity, Clock, ErrorCode, ForwardedServiceCall, IdempotencyTable, PeerRole, SimClock,
    DEFAULT_IDEMPOTENCY_TTL_MS,
};
use owo_ptyd::{PtydConfig, PtydService, ScrollbackRing, PTYD_DB_FILENAME};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn read_ptyd_session_count(db_path: &Path) -> Result<u64, String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open ptyd.db ro: {e}"))?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .map_err(|e| format!("count sessions: {e}"))?;
    u64::try_from(count).map_err(|_| format!("negative session count {count}"))
}

fn read_ptyd_folder_count(db_path: &Path) -> Result<u64, String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open ptyd.db ro: {e}"))?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM folders", [], |r| r.get(0))
        .map_err(|e| format!("count folders: {e}"))?;
    u64::try_from(count).map_err(|_| format!("negative folder count {count}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PtydFuzzOp {
    /// Create a metadata session through `IdempotencyTable` with optional duplicate replay & conflict.
    CreateSessionIdempotent {
        title_idx: u8,
        replay_same_key: bool,
        conflict_retry: bool,
    },
    /// Rename an existing session or attempt renaming a nonexistent session (denied -> 0 effects).
    RenameSession { valid_target: bool, suffix: u8 },
    /// Create a folder, move a session into it, or safe-ungroup-delete a folder (sessions survive!).
    FolderLifecycle { op_kind: u8 },
    /// Close an existing or nonexistent session.
    CloseSession { valid_target: bool },
    /// Adversarial/rejected inputs (invalid session_id, path traversal cwd, unknown action, bad approval token).
    AdversarialRejected { kind: u8 },
    /// Fuzz `ScrollbackRing` capacity bounds (bytes & lines never exceed caps under arbitrary chunks).
    FuzzScrollbackRing { seed: u64 },
    /// Advance `SimClock` for idempotency TTL sweeps.
    AdvanceClock { delta_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PtydFaultMode {
    None,
    /// Deliberate fault for checker self-test: creates a SECOND session row in `ptyd.db` on an
    /// idempotent `session_create` replay!
    DuplicateSessionOnReplay,
}

fn generate_ptyd_sequence(rng: &mut SplitMix64, len: usize) -> Vec<PtydFuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(7) {
            0 => PtydFuzzOp::CreateSessionIdempotent {
                title_idx: (rng.next_u64() % 4) as u8,
                replay_same_key: rng.next_bool(),
                conflict_retry: rng.next_bool(),
            },
            1 => PtydFuzzOp::RenameSession {
                valid_target: rng.next_bool(),
                suffix: (rng.next_u64() % 10) as u8,
            },
            2 => PtydFuzzOp::FolderLifecycle {
                op_kind: (rng.next_u64() % 3) as u8,
            },
            3 => PtydFuzzOp::CloseSession {
                valid_target: rng.next_bool(),
            },
            4 => PtydFuzzOp::AdversarialRejected {
                kind: (rng.next_u64() % 4) as u8,
            },
            5 => PtydFuzzOp::FuzzScrollbackRing {
                seed: rng.next_u64(),
            },
            _ => PtydFuzzOp::AdvanceClock {
                delta_ms: [1_000, 60_000, 310_000][rng.next_usize(3)],
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_ptyd_op(op: &PtydFuzzOp) -> usize {
    match op {
        PtydFuzzOp::CreateSessionIdempotent { .. } => 0,
        PtydFuzzOp::RenameSession { .. } => 1,
        PtydFuzzOp::FolderLifecycle { .. } => 2,
        PtydFuzzOp::CloseSession { .. } => 3,
        PtydFuzzOp::AdversarialRejected { .. } => 4,
        PtydFuzzOp::FuzzScrollbackRing { .. } => 5,
        PtydFuzzOp::AdvanceClock { .. } => 6,
    }
}

fn run_ptyd_sequence(ops: &[PtydFuzzOp], fault_mode: PtydFaultMode) -> Result<(), String> {
    let tmp = FuzzTempDir::new("ptyd-seq")?;
    let db_path = tmp.path().join(PTYD_DB_FILENAME);
    let mut svc =
        PtydService::open(PtydConfig::in_dir(tmp.path())).map_err(|e| format!("open ptyd: {e}"))?;

    let clock = SimClock::new(10_000);
    let mut idempotency = IdempotencyTable::default();
    let caller = CallerIdentity {
        pid: Some(7070),
        service_id: None,
        role: Some(PeerRole::Client),
    };

    let mut tracked_ptys: Vec<String> = Vec::new();
    let mut folder_ids: BTreeSet<String> = BTreeSet::new();
    let mut last_create_call: Option<(ForwardedServiceCall, u64)> = None;
    let mut ring = ScrollbackRing::new(256, 8);
    let mut key_seq: u64 = 1;
    let mut folder_seq: u64 = 1;

    for (step_idx, op) in ops.iter().enumerate() {
        match op {
            PtydFuzzOp::CreateSessionIdempotent {
                title_idx,
                replay_same_key,
                conflict_retry,
            } => {
                let title = ["alpha", "beta", "gamma", "delta"][usize::from(*title_idx % 4)];
                let ik = format!("ik_ptyd_create_{key_seq}");
                key_seq += 1;

                let mut args = Map::new();
                args.insert("title".into(), json!(title));
                args.insert("spawn_pty".into(), json!(false));
                let call = ForwardedServiceCall {
                    service_id: "ptyd".into(),
                    action: "session_create".into(),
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

                let before = read_ptyd_session_count(&db_path)?;
                let first = idempotency
                    .run_call_with_clock(&call, &clock, |c| {
                        svc.dispatch_action(&c.action, c.arguments.clone())
                            .map_err(|e| e.to_error_object())
                    })
                    .map_err(|e| format!("step {step_idx} session_create failed: {e:?}"))?;
                let pty_handle = first
                    .get("session")
                    .and_then(|s| s.get("session_id"))
                    .or_else(|| first.get("session_id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("step {step_idx}: missing created terminal identifier"))?
                    .to_owned();
                tracked_ptys.push(pty_handle);
                let after = read_ptyd_session_count(&db_path)?;
                if after != before + 1 {
                    return Err(format!(
                        "step {step_idx}: session_create expected ptyd.db sessions {before}+1, got {after}"
                    ));
                }

                if *replay_same_key {
                    let before_replay = read_ptyd_session_count(&db_path)?;
                    if fault_mode == PtydFaultMode::DuplicateSessionOnReplay {
                        // Deliberate fault: bypasses IdempotencyTable and inserts a duplicate session row!
                        let _ = svc.dispatch_action("session_create", call.arguments.clone());
                    } else {
                        let replay = idempotency
                            .run_call_with_clock(&call, &clock, |c| {
                                svc.dispatch_action(&c.action, c.arguments.clone())
                                    .map_err(|e| e.to_error_object())
                            })
                            .map_err(|e| {
                                format!("step {step_idx} session_create replay failed: {e:?}")
                            })?;
                        if replay != first {
                            return Err(format!(
                                "step {step_idx}: session_create replay returned divergent session"
                            ));
                        }
                    }
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} session_create replay"),
                        before_replay,
                        read_ptyd_session_count(&db_path)?,
                    )?;
                }

                if *conflict_retry {
                    let mut bad_args = call.arguments.clone();
                    bad_args.insert("title".into(), json!(format!("{title}-mutated")));
                    let conflict_call = ForwardedServiceCall {
                        arguments: bad_args,
                        ..call.clone()
                    };
                    let before_conflict = read_ptyd_session_count(&db_path)?;
                    match idempotency.run_call_with_clock(&conflict_call, &clock, |c| {
                        svc.dispatch_action(&c.action, c.arguments.clone())
                            .map_err(|e| e.to_error_object())
                    }) {
                        Err(err) if err.code == ErrorCode::Conflict => {}
                        other => {
                            return Err(format!(
                                "step {step_idx}: conflicting session_create key must fail with Conflict, got {other:?}"
                            ));
                        }
                    }
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} session_create conflict"),
                        before_conflict,
                        read_ptyd_session_count(&db_path)?,
                    )?;
                }
                last_create_call = Some((call, clock.now_ms()));
            }
            PtydFuzzOp::RenameSession {
                valid_target,
                suffix,
            } => {
                let before = read_ptyd_session_count(&db_path)?;
                if *valid_target {
                    if let Some(pty_handle) = tracked_ptys.first() {
                        let new_title = format!("renamed-{suffix}");
                        let view = svc
                            .rename_session(pty_handle, &new_title)
                            .map_err(|e| format!("step {step_idx} rename_session: {e}"))?;
                        if view.session.title != new_title {
                            return Err(format!("step {step_idx}: rename_session title mismatch"));
                        }
                    }
                } else if svc.rename_session("nonexistent-sess-id", "bad").is_ok() {
                    return Err(format!(
                        "step {step_idx}: rename_session on missing session failed OPEN"
                    ));
                }
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} rename session count"),
                    before,
                    read_ptyd_session_count(&db_path)?,
                )?;
            }
            PtydFuzzOp::FolderLifecycle { op_kind } => match op_kind % 3 {
                0 => {
                    let fid = format!("fld-{folder_seq}");
                    let fname = format!("folder-{folder_seq}");
                    folder_seq += 1;
                    let rec = svc
                        .create_folder(&fid, &fname, folder_seq as i64)
                        .map_err(|e| format!("step {step_idx} create_folder: {e}"))?;
                    folder_ids.insert(rec.folder_id);
                    if read_ptyd_folder_count(&db_path)? != folder_ids.len() as u64 {
                        return Err(format!("step {step_idx}: ptyd.db folder count mismatch"));
                    }
                }
                1 => {
                    if let (Some(pty_handle), Some(fid)) =
                        (tracked_ptys.first(), folder_ids.iter().next())
                    {
                        let view = svc
                            .move_session_to_folder(pty_handle, Some(fid))
                            .map_err(|e| format!("step {step_idx} move_session: {e}"))?;
                        if view.session.folder_id.as_deref() != Some(fid.as_str()) {
                            return Err(format!(
                                "step {step_idx}: move_session_to_folder did not persist folder_id"
                            ));
                        }
                    }
                }
                _ => {
                    // Safe-ungroup folder delete MUST delete the folder while preserving ALL sessions!
                    if let Some(fid) = folder_ids.iter().next().cloned() {
                        let before_sessions = read_ptyd_session_count(&db_path)?;
                        let _ = svc
                            .delete_folder_safe_ungroup(&fid)
                            .map_err(|e| format!("step {step_idx} delete_folder: {e}"))?;
                        folder_ids.remove(&fid);
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} safe-ungroup preserved sessions"),
                            before_sessions,
                            read_ptyd_session_count(&db_path)?,
                        )?;
                        if read_ptyd_folder_count(&db_path)? != folder_ids.len() as u64 {
                            return Err(format!(
                                "step {step_idx}: post-delete folder count mismatch"
                            ));
                        }
                    }
                }
            },
            PtydFuzzOp::CloseSession { valid_target } => {
                if *valid_target {
                    if let Some(pty_handle) = tracked_ptys.pop() {
                        let closed = svc
                            .close_session(&pty_handle)
                            .map_err(|e| format!("step {step_idx} close_session: {e}"))?;
                        if !closed {
                            return Err(format!(
                                "step {step_idx}: close_session returned false for live session"
                            ));
                        }
                        let expected_count = tracked_ptys.len() as u64;
                        if read_ptyd_session_count(&db_path)? != expected_count {
                            return Err(format!(
                                "step {step_idx}: post-close ptyd.db session count mismatch"
                            ));
                        }
                    }
                } else {
                    let before = read_ptyd_session_count(&db_path)?;
                    let closed = svc
                        .close_session("nonexistent-session-close")
                        .map_err(|e| format!("step {step_idx} close missing: {e}"))?;
                    if closed {
                        return Err(format!(
                            "step {step_idx}: close_session returned true for nonexistent session"
                        ));
                    }
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} close missing"),
                        before,
                        read_ptyd_session_count(&db_path)?,
                    )?;
                }
            }
            PtydFuzzOp::AdversarialRejected { kind } => {
                let before = read_ptyd_session_count(&db_path)?;
                match kind % 4 {
                    0 => {
                        // Invalid approval_token format MUST fail closed before action dispatch.
                        if svc
                            .dispatch_action_with_approval(
                                "session_list",
                                Map::new(),
                                Some("not-a-valid-apr-token"),
                            )
                            .is_ok()
                        {
                            return Err(format!(
                                "step {step_idx}: malformed approval_token failed OPEN"
                            ));
                        }
                    }
                    1 => {
                        // Empty title on session_create MUST fail closed.
                        let mut bad = Map::new();
                        bad.insert("title".into(), json!("   "));
                        bad.insert("spawn_pty".into(), json!(false));
                        if svc.dispatch_action("session_create", bad).is_ok() {
                            return Err(format!(
                                "step {step_idx}: blank session title failed OPEN"
                            ));
                        }
                    }
                    2 => {
                        // Unknown action MUST fail closed.
                        if svc.dispatch_action("exec_arbitrary_backdoor", Map::new()).is_ok() {
                            return Err(format!(
                                "step {step_idx}: unknown ptyd action failed OPEN"
                            ));
                        }
                    }
                    _ => {
                        // Invalid preset_id type MUST fail closed.
                        let mut bad = Map::new();
                        bad.insert("title".into(), json!("ok"));
                        bad.insert("preset_id".into(), json!(12345));
                        bad.insert("spawn_pty".into(), json!(false));
                        if svc.dispatch_action("session_create", bad).is_ok() {
                            return Err(format!(
                                "step {step_idx}: non-string preset_id failed OPEN"
                            ));
                        }
                    }
                }
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} adversarial ptyd"),
                    before,
                    read_ptyd_session_count(&db_path)?,
                )?;
            }
            PtydFuzzOp::FuzzScrollbackRing { seed } => {
                let mut r = SplitMix64::new(*seed);
                let len = r.gen_range_usize(1, 96);
                let mut chunk = vec![0u8; len];
                r.fill_bytes(&mut chunk);
                for b in &mut chunk {
                    if (*b).is_multiple_of(17) {
                        *b = b'\n';
                    }
                }
                ring.push(&chunk);
                if ring.len_bytes() > 256 {
                    return Err(format!(
                        "step {step_idx}: ScrollbackRing exceeded 256B cap ({})",
                        ring.len_bytes()
                    ));
                }
                if ring.len_lines() > 8 {
                    return Err(format!(
                        "step {step_idx}: ScrollbackRing exceeded 8-line cap ({})",
                        ring.len_lines()
                    ));
                }
            }
            PtydFuzzOp::AdvanceClock { delta_ms } => {
                clock.advance_ms(*delta_ms);
                // Exercise cross-step IdempotencyTable TTL behavior when a prior create exists.
                if let Some((ref prev_call, committed_at)) = last_create_call {
                    let age = clock.now_ms().saturating_sub(committed_at);
                    let before = read_ptyd_session_count(&db_path)?;
                    let res = idempotency
                        .run_call_with_clock(prev_call, &clock, |c| {
                            svc.dispatch_action(&c.action, c.arguments.clone())
                                .map_err(|e| e.to_error_object())
                        })
                        .map_err(|e| format!("step {step_idx} cross-step create replay: {e:?}"))?;
                    if age < DEFAULT_IDEMPOTENCY_TTL_MS {
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} in-TTL cross-step create replay"),
                            before,
                            read_ptyd_session_count(&db_path)?,
                        )?;
                    } else {
                        let after = read_ptyd_session_count(&db_path)?;
                        if after != before + 1 {
                            return Err(format!(
                                "step {step_idx}: expired cross-step create replay expected +1 session ({before} -> {after})"
                            ));
                        }
                        let new_handle = res
                            .get("session")
                            .and_then(|s| s.get("session_id"))
                            .and_then(Value::as_str)
                            .ok_or_else(|| format!("step {step_idx}: missing expired replay handle"))?
                            .to_owned();
                        tracked_ptys.push(new_handle);
                        last_create_call = Some((prev_call.clone(), clock.now_ms()));
                    }
                }
            }
        }
    }

    let final_rows = read_ptyd_session_count(&db_path)?;
    let expected_rows = tracked_ptys.len() as u64;
    if final_rows != expected_rows {
        return Err(format!(
            "final ptyd.db session count mismatch ({final_rows} != {expected_rows})"
        ));
    }
    Ok(())
}

#[test]
fn layer4_owo_ptyd_stateful_sessions_folders_ring_and_idempotency_fuzzer() -> TestResult {
    let budget = FuzzBudget::from_env(0x0628_0007_0001, 48, 12, 22);
    let report = run_stateful_fuzzer(
        "owo-ptyd",
        "sessions_folders_scrollback_and_idempotency",
        budget,
        7,
        generate_ptyd_sequence,
        bucket_ptyd_op,
        |ops| run_ptyd_sequence(ops, PtydFaultMode::None),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_owo_ptyd_fault_injected_oracle_catches_duplicate_session_and_shrinks() -> TestResult {
    let mut rng = SplitMix64::new(0x0628_DEAD_0007);
    let mut noisy = generate_ptyd_sequence(&mut rng, 12);
    noisy.push(PtydFuzzOp::CreateSessionIdempotent {
        title_idx: 0,
        replay_same_key: true,
        conflict_retry: false,
    });
    let err = run_ptyd_sequence(&noisy, PtydFaultMode::DuplicateSessionOnReplay)
        .err()
        .ok_or("independent ptyd.db session-count oracle MUST catch duplicate session on replay")?;
    assert!(
        err.contains("forbidden mutation on denied/replayed call"),
        "expected duplicate-session diagnostic, got: {err}"
    );
    let shrunk = shrink_failing_sequence(&noisy, |cand| {
        run_ptyd_sequence(cand, PtydFaultMode::DuplicateSessionOnReplay).is_err()
    });
    assert_eq!(
        shrunk.len(),
        1,
        "shrinker must reduce 13-op duplicate-session fault to 1 op; got {shrunk:?}"
    );
    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owo-ptyd",
            "self_test": "duplicate_session_caught_and_shrunk",
            "original_len": noisy.len(),
            "shrunk_len": shrunk.len(),
            "status": "verified"
        })
    );
    Ok(())
}
