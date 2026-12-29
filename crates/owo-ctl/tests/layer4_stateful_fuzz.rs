//! Layer 4 stateful sequence fuzzer for `owo-ctl` (`CHARTER.md` Pillar 4, Almanac Ch 1 & Ch 3):
//! exercises stateful sequences across `IdempotencyTable` (`SimClock`), `ShmRegion` + `OWOR` RGBA8
//! seqlock framing, `SyncCursor` transition-gap/epoch rollover resync, and `FrameDecoder` wire
//! framing against an independent effect-counting oracle with automatic `ddmin` shrinking and
//! fault-injected checker self-tests.

use std::collections::HashMap;
use std::path::Path;

use owo_ctl::fuzz::{
    EffectCounter, FuzzBudget, FuzzTempDir, SplitMix64, run_stateful_fuzzer,
    shrink_failing_sequence,
};
use owo_ctl::{
    CallerIdentity, Clock, ErrorCode, ErrorObject, FrameDecoder, IdempotencyDecision,
    IdempotencyReservation, IdempotencyTable, MAX_FRAME_BYTES, MAX_JSON_DEPTH, OWOR_MAGIC,
    PeerRole, ShmRegion, SimClock, SyncCursor, SyncStep, check_json_depth,
    decode_owor_rgba8_frame, encode_owor_rgba8_frame,
};
use serde_json::{Map, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum CtlFuzzOp {
    /// Start or replay an idempotent mutation for `(caller, key, val)` and settle it:
    /// `outcome_mode`: `0` = commit ok, `1` = retryable `ApprovalRequired` (aborts),
    /// `2` = deterministic terminal `InvalidParams` (cached & replayed via `ReplayErr`).
    IdemCommitOrReplay {
        caller_slot: u8,
        key_slot: u8,
        val: u8,
        outcome_mode: u8,
    },
    /// Leave a reservation `InFlight`, probe duplicate arrival, then settle or abort.
    IdemInFlightRace {
        caller_slot: u8,
        key_slot: u8,
        val: u8,
        abort_instead: bool,
    },
    /// Advance `SimClock` (testing TTL boundary on both sides `ttl-1` vs `ttl`).
    AdvanceClock { delta_ms: u64 },
    /// Write a valid `OWOR` RGBA8 frame into `ShmRegion` seqlock slot and verify reader parity.
    WriteValidOworShm { width: u8, height: u8, fill: u8 },
    /// Write an adversarial/corrupted `OWOR` frame into `ShmRegion` and verify LKG stays intact.
    WriteCorruptOworShm { kind: u8, noise: u64 },
    /// Drive `SyncCursor` through normal monotonic seq, `event.lagged`, `resync_required`,
    /// `hub_epoch` rollover, and `complete_resync`.
    DriveSyncCursor { mode: u8, seq_delta: u8 },
    /// Feed fragmented valid or adversarial wire frames (oversized / deep nesting / bad UTF-8).
    FeedWireDecoder { variant: u8, seed: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtlFaultMode {
    None,
    /// Deliberate fault for checker self-test: executes a duplicate owner effect on an exact
    /// idempotency replay while leaving final logical value identical!
    DuplicateEffectOnIdemReplay,
    /// Deliberate fault for checker self-test: overwrites LKG RGBA snapshot with garbage when a
    /// corrupt `OWOR` frame is decoded.
    CorruptLkgOnBadOwor,
}

fn generate_ctl_sequence(rng: &mut SplitMix64, len: usize) -> Vec<CtlFuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(7) {
            0 => CtlFuzzOp::IdemCommitOrReplay {
                caller_slot: (rng.next_u64() % 3) as u8,
                key_slot: (rng.next_u64() % 5) as u8,
                val: (rng.next_u64() % 4) as u8,
                outcome_mode: match rng.next_u64() % 6 {
                    0 => 1, // retryable ApprovalRequired (aborts reservation)
                    1 => 2, // deterministic terminal InvalidParams (cached as ReplayErr)
                    _ => 0, // committed Ok
                },
            },
            1 => CtlFuzzOp::IdemInFlightRace {
                caller_slot: (rng.next_u64() % 3) as u8,
                key_slot: (rng.next_u64() % 5) as u8,
                val: (rng.next_u64() % 4) as u8,
                abort_instead: rng.next_bool(),
            },
            2 => CtlFuzzOp::AdvanceClock {
                delta_ms: [1, 49, 50, 51, 99, 100, 101][rng.next_usize(7)],
            },
            3 => CtlFuzzOp::WriteValidOworShm {
                width: (rng.next_u64() % 4) as u8 + 1,
                height: (rng.next_u64() % 4) as u8 + 1,
                fill: rng.next_u8(),
            },
            4 => CtlFuzzOp::WriteCorruptOworShm {
                kind: (rng.next_u64() % 6) as u8,
                noise: rng.next_u64(),
            },
            5 => CtlFuzzOp::DriveSyncCursor {
                mode: (rng.next_u64() % 5) as u8,
                seq_delta: (rng.next_u64() % 5) as u8 + 1,
            },
            _ => CtlFuzzOp::FeedWireDecoder {
                variant: (rng.next_u64() % 5) as u8,
                seed: rng.next_u64(),
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_ctl_op(op: &CtlFuzzOp) -> usize {
    match op {
        CtlFuzzOp::IdemCommitOrReplay { .. } => 0,
        CtlFuzzOp::IdemInFlightRace { .. } => 1,
        CtlFuzzOp::AdvanceClock { .. } => 2,
        CtlFuzzOp::WriteValidOworShm { .. } => 3,
        CtlFuzzOp::WriteCorruptOworShm { .. } => 4,
        CtlFuzzOp::DriveSyncCursor { .. } => 5,
        CtlFuzzOp::FeedWireDecoder { .. } => 6,
    }
}

fn caller_for(slot: u8) -> CallerIdentity {
    match slot % 3 {
        0 => CallerIdentity {
            pid: Some(1001),
            service_id: None,
            role: Some(PeerRole::Client),
        },
        1 => CallerIdentity {
            pid: Some(2002),
            service_id: Some("macros".into()),
            role: Some(PeerRole::Product),
        },
        _ => CallerIdentity {
            pid: Some(3003),
            service_id: Some("buddy".into()),
            role: Some(PeerRole::Product),
        },
    }
}

#[derive(Clone, Debug)]
struct ExpectedIdemRecord {
    val: u8,
    committed_at_ms: u64,
    terminal_err: bool,
}

fn run_ctl_sequence(
    shm_root: &Path,
    ops: &[CtlFuzzOp],
    fault_mode: CtlFaultMode,
) -> Result<(), String> {
    const TABLE_CAP: usize = 6;
    const TABLE_TTL_MS: u64 = 100;

    let clock = SimClock::new(1_000);
    let mut table = IdempotencyTable::new(TABLE_CAP, TABLE_TTL_MS);

    // Independent owner effect counter (never derived from IdempotencyTable replies!).
    let mut owner_ledger_effects: u64 = 0;
    let mut oracle = EffectCounter::new(0);

    // Reference model for live non-evicted IdempotencyTable entries.
    let mut model_entries: HashMap<(String, String), ExpectedIdemRecord> = HashMap::new();
    let mut model_order: Vec<(String, String)> = Vec::new();

    // Real SHM seqlock pair for OWOR RGBA8 fuzzing + LKG frame tracking.
    let (shm_writer, shm_fd) =
        ShmRegion::create_unlinked(shm_root, 16 * 1024).map_err(|e| format!("create shm: {e}"))?;
    let shm_reader =
        ShmRegion::map_from_fd(&shm_fd, false).map_err(|e| format!("attach shm: {e}"))?;
    let mut lkg_valid_owor: Option<(u32, u32, Vec<u8>)> = None;
    let mut observed_lkg_rgba: Option<Vec<u8>> = None;
    let mut shm_seq: u64 = 0;

    // SyncCursor state machine + independent model.
    let mut cursor = SyncCursor::from_hello(Some(1));
    let mut model_epoch: u64 = 1;
    let mut model_last_seq: Option<u64> = None;
    let mut model_needs_resync = false;

    for (step_idx, op) in ops.iter().enumerate() {
        // Prune reference model identically to TTL semantics before each op.
        let now = clock.now_ms();
        model_entries.retain(|_, rec| now.saturating_sub(rec.committed_at_ms) < TABLE_TTL_MS);
        model_order.retain(|k| model_entries.contains_key(k));

        match op {
            CtlFuzzOp::IdemCommitOrReplay {
                caller_slot,
                key_slot,
                val,
                outcome_mode,
            } => {
                let caller = caller_for(*caller_slot);
                let ik = format!("ik_{key_slot}");
                let mut args = Map::new();
                args.insert("v".into(), json!(*val));
                let composite = (caller.canonical_key(), ik.clone());

                let before_effects = owner_ledger_effects;
                let expected_existing = model_entries.get(&composite).cloned();
                let decision = table.begin(&caller, "mutate", &ik, &args, now);

                match (decision, expected_existing) {
                    (IdempotencyDecision::Execute(res), None) => match *outcome_mode % 3 {
                        1 => {
                            // Retryable/ApprovalRequired errors MUST abort reservation with 0 effects.
                            table.complete_err(
                                res,
                                ErrorObject::new(ErrorCode::ApprovalRequired, "needs approval"),
                                clock.now_ms(),
                            );
                            oracle.record_denied();
                            EffectCounter::verify_zero_mutation(
                                &format!("step {step_idx} retryable err"),
                                before_effects,
                                owner_ledger_effects,
                            )?;
                        }
                        2 => {
                            // Deterministic terminal InvalidParams caches CompletedErr -> ReplayErr with 0 effects.
                            let done_ms = clock.now_ms();
                            table.complete_err(
                                res,
                                ErrorObject::new(ErrorCode::InvalidParams, "bad terminal input"),
                                done_ms,
                            );
                            if model_entries.len() >= TABLE_CAP && !model_order.is_empty() {
                                let victim = model_order.remove(0);
                                model_entries.remove(&victim);
                            }
                            model_entries.insert(
                                composite.clone(),
                                ExpectedIdemRecord {
                                    val: *val,
                                    committed_at_ms: done_ms,
                                    terminal_err: true,
                                },
                            );
                            model_order.push(composite);
                            oracle.record_denied();
                            EffectCounter::verify_zero_mutation(
                                &format!("step {step_idx} terminal err"),
                                before_effects,
                                owner_ledger_effects,
                            )?;
                        }
                        _ => {
                            owner_ledger_effects += 1;
                            oracle.record_committed(1);
                            let mut out = Map::new();
                            out.insert("v".into(), json!(*val));
                            out.insert("effect_id".into(), json!(owner_ledger_effects));
                            let done_ms = clock.now_ms();
                            table.complete_ok(res, out, done_ms);
                            if model_entries.len() >= TABLE_CAP && !model_order.is_empty() {
                                let victim = model_order.remove(0);
                                model_entries.remove(&victim);
                            }
                            model_entries.insert(
                                composite.clone(),
                                ExpectedIdemRecord {
                                    val: *val,
                                    committed_at_ms: done_ms,
                                    terminal_err: false,
                                },
                            );
                            model_order.push(composite);
                        }
                    },
                    (IdempotencyDecision::ReplayOk(cached), Some(rec))
                        if !rec.terminal_err && rec.val == *val =>
                    {
                        if cached.get("v") != Some(&json!(*val)) {
                            return Err(format!(
                                "step {step_idx}: replay payload mismatch {cached:?}"
                            ));
                        }
                        if fault_mode == CtlFaultMode::DuplicateEffectOnIdemReplay {
                            // Deliberate fault: writes an extra owner effect on exact replay!
                            owner_ledger_effects += 1;
                        }
                        oracle.record_replayed();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} exact replay"),
                            before_effects,
                            owner_ledger_effects,
                        )?;
                    }
                    (IdempotencyDecision::ReplayErr(err), Some(rec))
                        if rec.terminal_err && rec.val == *val =>
                    {
                        if err.code != ErrorCode::InvalidParams {
                            return Err(format!(
                                "step {step_idx}: ReplayErr returned wrong code {err:?}"
                            ));
                        }
                        oracle.record_replayed();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} terminal err replay"),
                            before_effects,
                            owner_ledger_effects,
                        )?;
                    }
                    (IdempotencyDecision::Conflict(err), Some(rec)) if rec.val != *val => {
                        if err.code != ErrorCode::Conflict {
                            return Err(format!("step {step_idx}: wrong conflict code {err:?}"));
                        }
                        oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} arg mismatch conflict"),
                            before_effects,
                            owner_ledger_effects,
                        )?;
                    }
                    (got, expected) => {
                        return Err(format!(
                            "step {step_idx}: IdempotencyTable decision mismatch: got={got:?}, model={expected:?}, table_len={}, now={now}",
                            table.len()
                        ));
                    }
                }
                oracle.verify_owner_effects(
                    &format!("step {step_idx} idem ledger"),
                    owner_ledger_effects,
                )?;
            }
            CtlFuzzOp::IdemInFlightRace {
                caller_slot,
                key_slot,
                val,
                abort_instead,
            } => {
                let caller = caller_for(*caller_slot);
                let ik = format!("ik_race_{key_slot}");
                let mut args = Map::new();
                args.insert("v".into(), json!(*val));
                let composite = (caller.canonical_key(), ik.clone());
                if model_entries.contains_key(&composite) {
                    continue;
                }
                let before = owner_ledger_effects;
                let res: IdempotencyReservation =
                    match table.begin(&caller, "mutate", &ik, &args, now) {
                        IdempotencyDecision::Execute(r) => r,
                        other => {
                            return Err(format!(
                                "step {step_idx}: expected fresh InFlight reservation, got {other:?}"
                            ));
                        }
                    };
                // Concurrent duplicate while InFlight MUST return InFlight (0 effects).
                match table.begin(&caller, "mutate", &ik, &args, now) {
                    IdempotencyDecision::InFlight(err) if err.retryable => {
                        oracle.record_denied();
                    }
                    other => {
                        return Err(format!(
                            "step {step_idx}: concurrent duplicate while InFlight must return InFlight, got {other:?}"
                        ));
                    }
                }
                // Even if clock advances past TTL while InFlight, prune_expired MUST NOT evict it
                // (while legitimately expiring prior Completed entries in both table and model).
                let far_future = now.saturating_add(TABLE_TTL_MS * 2);
                table.prune_expired(far_future);
                model_entries
                    .retain(|_, rec| far_future.saturating_sub(rec.committed_at_ms) < TABLE_TTL_MS);
                model_order.retain(|k| model_entries.contains_key(k));
                match table.begin(&caller, "mutate", &ik, &args, now) {
                    IdempotencyDecision::InFlight(_) => {}
                    other => {
                        return Err(format!(
                            "step {step_idx}: prune_expired evicted active InFlight entry: {other:?}"
                        ));
                    }
                }
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} inflight race"),
                    before,
                    owner_ledger_effects,
                )?;
                if *abort_instead {
                    table.abort(res);
                } else {
                    owner_ledger_effects += 1;
                    oracle.record_committed(1);
                    let mut out = Map::new();
                    out.insert("v".into(), json!(*val));
                    table.complete_ok(res, out, now);
                    if model_entries.len() >= TABLE_CAP && !model_order.is_empty() {
                        let victim = model_order.remove(0);
                        model_entries.remove(&victim);
                    }
                    model_entries.insert(
                        composite.clone(),
                        ExpectedIdemRecord {
                            val: *val,
                            committed_at_ms: now,
                            terminal_err: false,
                        },
                    );
                    model_order.push(composite);
                }
            }
            CtlFuzzOp::AdvanceClock { delta_ms } => {
                clock.advance_ms(*delta_ms);
            }
            CtlFuzzOp::WriteValidOworShm {
                width,
                height,
                fill,
            } => {
                let w = u32::from(*width);
                let h = u32::from(*height);
                let rgba = vec![*fill; (w as usize) * (h as usize) * 4];
                shm_seq += 1;
                let encoded = encode_owor_rgba8_frame(w, h, shm_seq, &rgba)
                    .map_err(|e| format!("step {step_idx} encode owor: {e}"))?;
                let _ = shm_writer
                    .write_slot(&encoded, 1)
                    .map_err(|e| format!("step {step_idx} write valid shm: {e}"))?;
                let mut buf = Vec::new();
                let _ = shm_reader
                    .read_slot(&mut buf, 4)
                    .map_err(|e| format!("step {step_idx} read shm: {e}"))?;
                let decoded = decode_owor_rgba8_frame(&buf)
                    .map_err(|e| format!("step {step_idx} decode valid owor: {e}"))?;
                if decoded.width != w || decoded.height != h || decoded.rgba != rgba.as_slice() {
                    return Err(format!("step {step_idx}: OWOR SHM roundtrip mismatch"));
                }
                lkg_valid_owor = Some((w, h, rgba.clone()));
                observed_lkg_rgba = Some(rgba);
            }
            CtlFuzzOp::WriteCorruptOworShm { kind, noise } => {
                let payload: Vec<u8> = match kind % 6 {
                    0 => b"OWOR\x01\x00\x00\x00".to_vec(),
                    1 => {
                        // 16-byte big-endian PTY OWOR header MUST fail closed on RGBA8 decoder.
                        let mut p = Vec::new();
                        p.extend_from_slice(OWOR_MAGIC);
                        p.extend_from_slice(&1u32.to_be_bytes());
                        p.extend_from_slice(&16u64.to_be_bytes());
                        p.extend_from_slice(&[0u8; 16]);
                        p
                    }
                    2 => {
                        // Integer overflow dims u32::MAX x u32::MAX.
                        let mut p = vec![0u8; 28];
                        p[0..4].copy_from_slice(OWOR_MAGIC);
                        p[4..8].copy_from_slice(&1u32.to_le_bytes());
                        p[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
                        p[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
                        p[16..20].copy_from_slice(&1u32.to_le_bytes());
                        p
                    }
                    3 => {
                        // Unsupported pixel format 99.
                        let mut p = vec![0u8; 32];
                        p[0..4].copy_from_slice(OWOR_MAGIC);
                        p[4..8].copy_from_slice(&1u32.to_le_bytes());
                        p[8..12].copy_from_slice(&1u32.to_le_bytes());
                        p[12..16].copy_from_slice(&1u32.to_le_bytes());
                        p[16..20].copy_from_slice(&99u32.to_le_bytes());
                        p
                    }
                    4 => {
                        // Trailing garbage byte after valid 1x1 frame.
                        let mut p = encode_owor_rgba8_frame(1, 1, 7, &[1, 2, 3, 4])
                            .map_err(|e| format!("encode 1x1: {e}"))?;
                        p.push(0xFF);
                        p
                    }
                    _ => noise.to_le_bytes().to_vec(),
                };
                let _ = shm_writer
                    .write_slot(&payload, 1)
                    .map_err(|e| format!("step {step_idx} write corrupt shm: {e}"))?;
                let mut buf = Vec::new();
                let _ = shm_reader
                    .read_slot(&mut buf, 4)
                    .map_err(|e| format!("step {step_idx} read corrupt shm: {e}"))?;
                if decode_owor_rgba8_frame(&buf).is_ok() {
                    return Err(format!(
                        "step {step_idx}: corrupt OWOR kind={kind} failed OPEN"
                    ));
                }
                if fault_mode == CtlFaultMode::CorruptLkgOnBadOwor {
                    observed_lkg_rgba = Some(vec![0xDE, 0xAD]);
                }
                // LKG preserved when corrupt frame rejected!
                let expected_lkg = lkg_valid_owor.as_ref().map(|(_, _, px)| px);
                if observed_lkg_rgba.as_ref() != expected_lkg {
                    return Err(format!(
                        "step {step_idx}: corrupt OWOR mutated LKG snapshot"
                    ));
                }
            }
            CtlFuzzOp::DriveSyncCursor { mode, seq_delta } => match mode % 5 {
                0 => {
                    // Normal monotonic notify advances last_seen_seq (if not resyncing).
                    let next = model_last_seq.unwrap_or(0) + u64::from(*seq_delta);
                    let step = cursor.observe_notify("state.delta", Some(next), &Map::new());
                    if !model_needs_resync {
                        if step != SyncStep::Accepted {
                            return Err(format!(
                                "step {step_idx}: expected SyncStep::Accepted, got {step:?}"
                            ));
                        }
                        model_last_seq = Some(next);
                    }
                }
                1 => {
                    // `event.lagged` MUST require resync and NOT advance `last_seen_seq`.
                    let before_seq = cursor.last_seen_seq();
                    let step = cursor.observe_notify("event.lagged", Some(999_999), &Map::new());
                    if step != SyncStep::ResyncRequired || !cursor.needs_resync() {
                        return Err(format!(
                            "step {step_idx}: event.lagged failed to flag ResyncRequired"
                        ));
                    }
                    if cursor.last_seen_seq() != before_seq {
                        return Err(format!(
                            "step {step_idx}: event.lagged corrupted last_seen_seq"
                        ));
                    }
                    model_needs_resync = true;
                }
                2 => {
                    // Hub epoch rollover MUST flag ResyncRequired and clear `since_seq_for_epoch`.
                    model_epoch += 1;
                    let step = cursor.on_reconnect(Some(model_epoch));
                    if step != SyncStep::ResyncRequired || !cursor.needs_resync() {
                        return Err(format!(
                            "step {step_idx}: epoch rollover {model_epoch} failed to flag ResyncRequired"
                        ));
                    }
                    if cursor.since_seq_for_epoch(Some(model_epoch)).is_some() {
                        return Err(format!(
                            "step {step_idx}: stale since_seq leaked across epoch rollover"
                        ));
                    }
                    model_last_seq = None;
                    model_needs_resync = true;
                }
                3 => {
                    // `log.record` is isolated from StateTable/EventBus seq tracking (`#592`).
                    let before_seq = cursor.last_seen_seq();
                    let _ = cursor.observe_notify("log.record", Some(888_888), &Map::new());
                    if cursor.last_seen_seq() != before_seq {
                        return Err(format!(
                            "step {step_idx}: log.record polluted SyncCursor last_seen_seq"
                        ));
                    }
                }
                _ => {
                    // Complete resync restores clean cursor state at current snapshot seq.
                    let snap_seq = model_last_seq.unwrap_or(0) + u64::from(*seq_delta);
                    cursor.observe_snapshot(Some(model_epoch), Some(snap_seq));
                    model_last_seq = Some(snap_seq);
                    model_needs_resync = false;
                    if cursor.needs_resync() || cursor.last_seen_seq() != Some(snap_seq) {
                        return Err(format!(
                            "step {step_idx}: observe_snapshot failed to converge cursor"
                        ));
                    }
                }
            },
            CtlFuzzOp::FeedWireDecoder { variant, seed } => match variant % 5 {
                0 => {
                    // Deep JSON nesting exceeding MAX_JSON_DEPTH MUST fail closed.
                    let mut deep = String::with_capacity((MAX_JSON_DEPTH + 4) * 2);
                    for _ in 0..=MAX_JSON_DEPTH + 2 {
                        deep.push('[');
                    }
                    for _ in 0..=MAX_JSON_DEPTH + 2 {
                        deep.push(']');
                    }
                    if check_json_depth(deep.as_bytes(), MAX_JSON_DEPTH).is_ok() {
                        return Err(format!(
                            "step {step_idx}: JSON nesting depth > {MAX_JSON_DEPTH} failed OPEN"
                        ));
                    }
                }
                1 => {
                    // Oversized length header (> MAX_FRAME_BYTES) MUST fail closed without OOM.
                    let mut dec = FrameDecoder::new(MAX_FRAME_BYTES);
                    let huge_len = (MAX_FRAME_BYTES as u32) + 1;
                    if dec.push(&huge_len.to_be_bytes()).is_ok() {
                        return Err(format!(
                            "step {step_idx}: oversized FrameDecoder length failed OPEN"
                        ));
                    }
                }
                2 => {
                    // Zero-length frame MUST fail closed.
                    let mut dec = FrameDecoder::new(MAX_FRAME_BYTES);
                    if dec.push(&0u32.to_be_bytes()).is_ok() {
                        return Err(format!(
                            "step {step_idx}: zero-length FrameDecoder frame failed OPEN"
                        ));
                    }
                }
                3 => {
                    // Arbitrary random bytes inside declared length MUST never panic.
                    let mut dec = FrameDecoder::new(MAX_FRAME_BYTES);
                    let mut r = SplitMix64::new(*seed);
                    let plen = r.gen_range_usize(1, 32);
                    let mut body = vec![0u8; plen];
                    r.fill_bytes(&mut body);
                    let mut wire = Vec::with_capacity(4 + plen);
                    wire.extend_from_slice(&(plen as u32).to_be_bytes());
                    wire.extend_from_slice(&body);
                    if dec.push(&wire).is_ok() {
                        let _ = dec.next_frame();
                    }
                }
                _ => {
                    // Fragmented valid Ping envelope byte-by-byte decodes cleanly once.
                    let mut dec = FrameDecoder::new(MAX_FRAME_BYTES);
                    let payload = br#"{"type":"ping","ts_ms":42}"#;
                    let mut wire = Vec::with_capacity(4 + payload.len());
                    wire.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                    wire.extend_from_slice(payload);
                    let mut decoded = Vec::new();
                    for chunk in wire.chunks(3) {
                        dec.push(chunk)
                            .map_err(|e| format!("step {step_idx} valid fragmented ping: {e}"))?;
                        while let Some(frame) = dec
                            .next_frame()
                            .map_err(|e| format!("step {step_idx} next_frame ping: {e}"))?
                        {
                            decoded.push(frame);
                        }
                    }
                    if decoded.len() != 1 {
                        return Err(format!(
                            "step {step_idx}: fragmented valid ping yielded {} frames != 1",
                            decoded.len()
                        ));
                    }
                }
            },
        }
    }

    oracle.verify_owner_effects("final owo-ctl check", owner_ledger_effects)?;
    Ok(())
}

#[test]
fn layer4_owo_ctl_stateful_protocol_shm_and_idempotency_fuzzer() -> TestResult {
    let tmp = FuzzTempDir::new("ctl-fuzz")?;
    let budget = FuzzBudget::from_env(0x0628_0002_0001, 120, 16, 28);
    let report = run_stateful_fuzzer(
        "owo-ctl",
        "idempotency_shm_owor_sync_cursor_and_wire",
        budget,
        7,
        generate_ctl_sequence,
        bucket_ctl_op,
        |ops| run_ctl_sequence(tmp.path(), ops, CtlFaultMode::None),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_owo_ctl_fault_injected_oracle_catches_duplicate_replay_and_lkg_corruption() -> TestResult {
    let tmp = FuzzTempDir::new("ctl-self")?;
    let mut rng = SplitMix64::new(0x0628_DEAD_0002);

    // 1. Duplicate owner effect on idempotent replay.
    let mut noisy_dup = generate_ctl_sequence(&mut rng, 14);
    noisy_dup.push(CtlFuzzOp::IdemCommitOrReplay {
        caller_slot: 0,
        key_slot: 1,
        val: 2,
        outcome_mode: 0,
    });
    noisy_dup.push(CtlFuzzOp::IdemCommitOrReplay {
        caller_slot: 0,
        key_slot: 1,
        val: 2,
        outcome_mode: 0,
    });
    let dup_err = run_ctl_sequence(
        tmp.path(),
        &noisy_dup,
        CtlFaultMode::DuplicateEffectOnIdemReplay,
    )
    .err()
    .ok_or("independent effect-counting oracle MUST catch duplicate mutation on idempotent replay")?;
    assert!(
        dup_err.contains("forbidden mutation on denied/replayed call"),
        "expected replay mutation diagnostic, got: {dup_err}"
    );
    let shrunk_dup = shrink_failing_sequence(&noisy_dup, |cand| {
        run_ctl_sequence(tmp.path(), cand, CtlFaultMode::DuplicateEffectOnIdemReplay).is_err()
    });
    assert_eq!(
        shrunk_dup.len(),
        2,
        "shrinker must reduce 16-op replay fault to exact 2-op pair; got {shrunk_dup:?}"
    );

    // 2. Corrupt OWOR overwriting LKG buffer.
    let mut noisy_owor = generate_ctl_sequence(&mut rng, 12);
    noisy_owor.push(CtlFuzzOp::WriteCorruptOworShm { kind: 1, noise: 42 });
    let owor_err = run_ctl_sequence(tmp.path(), &noisy_owor, CtlFaultMode::CorruptLkgOnBadOwor)
        .err()
        .ok_or("oracle MUST catch corrupt OWOR mutating LKG snapshot")?;
    assert!(
        owor_err.contains("corrupt OWOR mutated LKG snapshot"),
        "expected OWOR LKG diagnostic, got: {owor_err}"
    );
    let shrunk_owor = shrink_failing_sequence(&noisy_owor, |cand| {
        run_ctl_sequence(tmp.path(), cand, CtlFaultMode::CorruptLkgOnBadOwor).is_err()
    });
    assert_eq!(
        shrunk_owor.len(),
        1,
        "shrinker must reduce 13-op OWOR LKG fault to 1 op; got {shrunk_owor:?}"
    );
    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owo-ctl",
            "self_test": "duplicate_replay_and_lkg_corruption_caught_and_shrunk",
            "dup_shrunk_len": shrunk_dup.len(),
            "owor_shrunk_len": shrunk_owor.len(),
            "status": "verified"
        })
    );
    Ok(())
}

#[test]
fn config_set_params_validates_optional_idempotency_key_fail_closed() -> TestResult {
    let base_entry = owo_ctl::ConfigSetEntry {
        key: "display.biome".into(),
        value: json!("minimal"),
        extra: Map::new(),
    };
    let valid = owo_ctl::ConfigSetParams {
        entries: vec![base_entry.clone()],
        idempotency_key: Some("ik_cfg_valid-123".into()),
        ..Default::default()
    };
    valid.validate()?;

    for bad_key in [
        "",
        "bad\u{202E}bidi",
        "ctrl\nnewline",
        &"a".repeat(129),
    ] {
        let bad = owo_ctl::ConfigSetParams {
            entries: vec![base_entry.clone()],
            idempotency_key: Some(bad_key.to_owned()),
            ..Default::default()
        };
        assert!(
            bad.validate().is_err(),
            "expected invalid ConfigSetParams.idempotency_key '{bad_key:?}' to fail closed"
        );
    }
    Ok(())
}
