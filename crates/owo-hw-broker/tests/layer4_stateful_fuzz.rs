//! Layer 4 stateful sequence fuzzer for `owo-hw-broker` (`CHARTER.md` Pillar 4, Almanac Ch 1 & Ch 3):
//! exercises seeded stateful sequences across COBS/DrawCmd/Raw-HID binary codecs, 4-tier priority
//! `SurfaceLeaseStack` preemption/TTL/wrong-owner/Tier-3-mute boundaries, `250 ms` USB settle &
//! Pad heartbeat timeout via `SimClock`, PSRAM BLAKE3 asset cache, and `IdempotencyTable`
//! deduplication — verified against an independent lease & `VirtualTerminalTransport` effect-counting
//! oracle with automatic `ddmin` shrinking and fault-injected checker self-tests.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::fuzz::{
    run_stateful_fuzzer, shrink_failing_sequence, EffectCounter, FuzzBudget, FuzzTempDir,
    SplitMix64,
};
use owo_ctl::{
    CallerIdentity, Clock, DrawCmd, ErrorCode, ForwardedServiceCall, IdempotencyTable, PeerRole,
    SimClock,
};
use owo_hw_broker::{
    cobs_decode, cobs_encode, compute_asset_blake3, decode_draw_packet_cobs,
    decode_pad_key_report, decode_pad_led_report, encode_draw_batch_cobs, encode_pad_key_report,
    encode_pad_led_report, validate_terminal_packet_cobs, AssetUploadParams, AudioPolicy,
    DrawRequestParams, HwBroker, HwBrokerConfig, LeaseAcquireParams, LeaseReleaseParams,
    LedCommand, LedMode, PadKey, ToneRequestParams, MAX_COBS_PACKET_BYTES, MAX_OVERLAY_TTL_MS,
    PAD_HEARTBEAT_INTERVAL_MS, PAD_HEARTBEAT_TIMEOUT_MS, USB_SETTLE_DELAY_MS,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FUZZ_PSRAM_BUDGET_BYTES: usize = 4_096;

#[derive(Clone, Debug, PartialEq, Eq)]
enum HwFuzzOp {
    /// Acquire or renew a valid tier `0..=3` lease through `IdempotencyTable` with optional replay/conflict.
    AcquireLeaseIdempotent {
        tier: u8,
        owner_slot: u8,
        mute: bool,
        ttl_ms: u64,
        replay_same_key: bool,
        conflict_retry: bool,
    },
    /// Attempt a denied lease acquire (tier >= 4, tier 3 ttl > 60s, or tier < 3 requesting Mute).
    DeniedLeaseAcquire { kind: u8 },
    /// Release a lease (either rightful owner or unauthorized wrong owner).
    ReleaseLease { tier: u8, wrong_owner: bool },
    /// Submit `hw.draw` (valid active lease vs unauthorized/forged lease_id).
    DrawFrame { forged_lease: bool, color: u16 },
    /// Submit `hw.tone` (verifying 0 terminal tone packets emitted while Tier 3 Mute is active!).
    PlayTone { freq_hz: u16, duration_ms: u16 },
    /// Fuzz COBS & `DrawCmd` binary packet codecs with valid roundtrips and adversarial byte mutations.
    FuzzCobsAndDrawCodec { valid: bool, seed: u64 },
    /// Fuzz Raw-HID `0xFF60` Pad key & LED report codecs with valid & corrupted 64-byte reports.
    FuzzRawHidReports { valid: bool, seed: u64 },
    /// Advance `SimClock` across `250 ms` USB settle, lease TTL expiry, and Pad heartbeat windows.
    AdvanceClockAndTick { delta_ms: u64 },
    /// Upload an RGB565 sprite into the 4 KiB PSRAM BLAKE3 cache (checking dedup + LRU budget)
    /// and optionally blit either the cached sprite or an uncached digest (which must fail closed).
    AssetUploadAndBlit { sprite_slot: u8, blit_uncached: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HwFaultMode {
    None,
    /// Deliberate fault for checker self-test: allocates a SECOND distinct lease on an exact
    /// idempotent replay while leaving `active_tier` identical!
    DuplicateLeaseAcquireOnReplay,
    /// Deliberate fault for checker self-test: emits a real `hw.tone` packet while Tier 3 Mute is
    /// active (leaving `display_active.audio_muted == true` unchanged!).
    EmitToneWhileMuted,
}

fn generate_hw_sequence(rng: &mut SplitMix64, len: usize) -> Vec<HwFuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(9) {
            0 => {
                let tier = (rng.next_u64() % 4) as u8;
                let ttl_ms = if tier == 3 {
                    [500, 5_000, MAX_OVERLAY_TTL_MS][rng.next_usize(3)]
                } else {
                    [500, 5_000, 30_000][rng.next_usize(3)]
                };
                HwFuzzOp::AcquireLeaseIdempotent {
                    tier,
                    owner_slot: (rng.next_u64() % 3) as u8,
                    mute: tier == 3 && rng.next_bool(),
                    ttl_ms,
                    replay_same_key: rng.next_bool(),
                    conflict_retry: rng.next_bool(),
                }
            }
            1 => HwFuzzOp::DeniedLeaseAcquire {
                kind: (rng.next_u64() % 4) as u8,
            },
            2 => HwFuzzOp::ReleaseLease {
                tier: (rng.next_u64() % 4) as u8,
                wrong_owner: rng.next_bool(),
            },
            3 => HwFuzzOp::DrawFrame {
                forged_lease: rng.next_bool(),
                color: (rng.next_u64() & 0xFFFF) as u16,
            },
            4 => HwFuzzOp::PlayTone {
                freq_hz: [440, 880, 1_760][rng.next_usize(3)],
                duration_ms: [20, 60, 120][rng.next_usize(3)],
            },
            5 => HwFuzzOp::FuzzCobsAndDrawCodec {
                valid: rng.next_bool(),
                seed: rng.next_u64(),
            },
            6 => HwFuzzOp::FuzzRawHidReports {
                valid: rng.next_bool(),
                seed: rng.next_u64(),
            },
            7 => HwFuzzOp::AdvanceClockAndTick {
                delta_ms: [
                    USB_SETTLE_DELAY_MS + 10,
                    600,
                    PAD_HEARTBEAT_TIMEOUT_MS + 50,
                    65_000,
                ][rng.next_usize(4)],
            },
            _ => HwFuzzOp::AssetUploadAndBlit {
                sprite_slot: (rng.next_u64() % 6) as u8,
                blit_uncached: rng.next_bool(),
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_hw_op(op: &HwFuzzOp) -> usize {
    match op {
        HwFuzzOp::AcquireLeaseIdempotent { .. } => 0,
        HwFuzzOp::DeniedLeaseAcquire { .. } => 1,
        HwFuzzOp::ReleaseLease { .. } => 2,
        HwFuzzOp::DrawFrame { .. } => 3,
        HwFuzzOp::PlayTone { .. } => 4,
        HwFuzzOp::FuzzCobsAndDrawCodec { .. } => 5,
        HwFuzzOp::FuzzRawHidReports { .. } => 6,
        HwFuzzOp::AdvanceClockAndTick { .. } => 7,
        HwFuzzOp::AssetUploadAndBlit { .. } => 8,
    }
}

fn owner_name(slot: u8) -> &'static str {
    match slot % 3 {
        0 => "stats",
        1 => "buddy",
        _ => "speak",
    }
}

#[derive(Clone, Debug)]
struct ExpectedLease {
    lease_id: String,
    owner_id: String,
    expires_at_ms: u64,
    mute: bool,
}

fn run_hw_sequence(ops: &[HwFuzzOp], fault_mode: HwFaultMode) -> Result<(), String> {
    let tmp = FuzzTempDir::new("owohw-l4-seq")?;
    let clock = Arc::new(SimClock::new(10_000));
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&clock) as _;
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.path().to_path_buf()),
            socket_path: None,
            psram_budget_bytes: FUZZ_PSRAM_BUDGET_BYTES,
            live_os_proc_watch: false,
        },
        clock_dyn,
    )
    .map_err(|e| format!("new HwBroker: {e}"))?;

    // Verify the mandatory 250ms USB settle gate is active at t=0 before settling.
    let pre_settle = broker.status();
    if pre_settle.terminal_settled || pre_settle.terminal_settle_remaining_ms == 0 {
        return Err(format!(
            "terminal must start unsettled during {USB_SETTLE_DELAY_MS}ms USB settle window; got {pre_settle:?}"
        ));
    }

    // Advance past USB 250ms settle so terminal packets flush deterministically.
    clock.advance_ms(USB_SETTLE_DELAY_MS + 10);
    let _ = broker
        .tick(Duration::ZERO)
        .map_err(|e| format!("boot tick: {e}"))?;
    let post_settle = broker.status();
    if !post_settle.terminal_settled || post_settle.terminal_settle_remaining_ms != 0 {
        return Err(format!(
            "terminal must settle after {USB_SETTLE_DELAY_MS}ms; got settled={} rem={}",
            post_settle.terminal_settled, post_settle.terminal_settle_remaining_ms
        ));
    }

    let mut idempotency = IdempotencyTable::default();
    let caller = CallerIdentity {
        pid: Some(6060),
        service_id: Some("buddy".into()),
        role: Some(PeerRole::Product),
    };

    // Independent model tracking live leases per tier (`0..=3`) and committed lease allocations
    // read directly from `broker.lease_acquire_count()`.
    let mut model_leases: BTreeMap<u8, ExpectedLease> = BTreeMap::new();
    let mut lease_alloc_oracle = EffectCounter::new(broker.lease_acquire_count());
    let mut key_seq: u64 = 1;

    for (step_idx, op) in ops.iter().enumerate() {
        let now = clock.now_ms();
        model_leases.retain(|_, l| l.expires_at_ms > now);

        match op {
            HwFuzzOp::AcquireLeaseIdempotent {
                tier,
                owner_slot,
                mute,
                ttl_ms,
                replay_same_key,
                conflict_retry,
            } => {
                let owner_id = owner_name(*owner_slot);
                let audio_policy = if *mute { "mute" } else { "allow" };
                let ik = format!("ik_hw_lease_{key_seq}");
                key_seq += 1;
                let mut args = Map::new();
                args.insert("tier".into(), json!(*tier));
                args.insert("owner_id".into(), json!(owner_id));
                args.insert("owner_pid".into(), json!(1000 + u32::from(*owner_slot)));
                args.insert("pidversion".into(), json!(1));
                args.insert("ttl_ms".into(), json!(*ttl_ms));
                args.insert("audio_policy".into(), json!(audio_policy));

                let call = ForwardedServiceCall {
                    service_id: "hw".into(),
                    action: "lease_acquire".into(),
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

                let held_by_other = model_leases
                    .get(tier)
                    .is_some_and(|existing| existing.owner_id != owner_id);
                let before_allocs = broker.lease_acquire_count();
                let first_res = idempotency.run_call_with_clock(&call, clock.as_ref(), |c| {
                    let out = broker
                        .dispatch_action(&c.action, &c.arguments)
                        .map_err(|e| e.to_error_object())?;
                    Ok(out.result)
                });
                if held_by_other {
                    match first_res {
                        Err(err) if err.code == ErrorCode::Conflict => {}
                        other => {
                            return Err(format!(
                                "step {step_idx}: cross-owner steal of tier {tier} must fail closed with Conflict, got {other:?}"
                            ));
                        }
                    }
                    lease_alloc_oracle.record_denied();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} tier steal denied"),
                        before_allocs,
                        broker.lease_acquire_count(),
                    )?;
                    continue;
                }
                let first =
                    first_res.map_err(|e| format!("step {step_idx} lease_acquire failed: {e:?}"))?;
                let lease_id = first
                    .get("lease_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("step {step_idx}: missing lease_id"))?
                    .to_owned();
                lease_alloc_oracle.record_committed(1);
                model_leases.insert(
                    *tier,
                    ExpectedLease {
                        lease_id: lease_id.clone(),
                        owner_id: owner_id.to_owned(),
                        expires_at_ms: now.saturating_add(*ttl_ms),
                        mute: *mute,
                    },
                );
                lease_alloc_oracle.verify_owner_effects(
                    &format!("step {step_idx} lease_acquire"),
                    broker.lease_acquire_count(),
                )?;

                if *replay_same_key {
                    let before_replay = broker.lease_acquire_count();
                    if fault_mode == HwFaultMode::DuplicateLeaseAcquireOnReplay {
                        // Deliberate fault: bypasses IdempotencyTable and executes a real second
                        // `lease_acquire` on the broker (leaving `active_tier` IDENTICAL while
                        // incrementing the owner's real `broker.lease_acquire_count()`!).
                        let _ = broker.dispatch_action("lease_acquire", &call.arguments);
                    } else {
                        let replay = idempotency
                            .run_call_with_clock(&call, clock.as_ref(), |c| {
                                let out = broker
                                    .dispatch_action(&c.action, &c.arguments)
                                    .map_err(|e| e.to_error_object())?;
                                Ok(out.result)
                            })
                            .map_err(|e| format!("step {step_idx} lease replay failed: {e:?}"))?;
                        if replay != first {
                            return Err(format!(
                                "step {step_idx}: lease_acquire replay returned divergent payload"
                            ));
                        }
                    }
                    lease_alloc_oracle.record_replayed();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} lease replay"),
                        before_replay,
                        broker.lease_acquire_count(),
                    )?;
                }

                if *conflict_retry {
                    let mut bad_args = call.arguments.clone();
                    bad_args.insert("ttl_ms".into(), json!(ttl_ms.saturating_sub(100).max(1)));
                    let conflict_call = ForwardedServiceCall {
                        arguments: bad_args,
                        ..call
                    };
                    let before_conflict = broker.lease_acquire_count();
                    match idempotency.run_call_with_clock(&conflict_call, clock.as_ref(), |c| {
                        let out = broker
                            .dispatch_action(&c.action, &c.arguments)
                            .map_err(|e| e.to_error_object())?;
                        Ok(out.result)
                    }) {
                        Err(err) if err.code == ErrorCode::Conflict => {}
                        other => {
                            return Err(format!(
                                "step {step_idx}: conflicting lease_acquire key must return Conflict, got {other:?}"
                            ));
                        }
                    }
                    lease_alloc_oracle.record_denied();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} lease conflict"),
                        before_conflict,
                        broker.lease_acquire_count(),
                    )?;
                }
            }
            HwFuzzOp::DeniedLeaseAcquire { kind } => {
                let before_state = broker.display_active_state();
                let before_allocs = broker.lease_acquire_count();
                let bad_params = match kind % 4 {
                    0 => LeaseAcquireParams {
                        tier: 4, // out of range 0..=3
                        owner_id: "bad".into(),
                        owner_pid: 10,
                        pidversion: 1,
                        ttl_ms: 5_000,
                        audio_policy: AudioPolicy::Allow,
                    },
                    1 => LeaseAcquireParams {
                        tier: 3, // overlay TTL > 60s
                        owner_id: "bad".into(),
                        owner_pid: 10,
                        pidversion: 1,
                        ttl_ms: MAX_OVERLAY_TTL_MS + 1,
                        audio_policy: AudioPolicy::Mute,
                    },
                    2 => LeaseAcquireParams {
                        tier: 1, // non-overlay requesting AudioPolicy::Mute MUST fail closed
                        owner_id: "bad".into(),
                        owner_pid: 10,
                        pidversion: 1,
                        ttl_ms: 5_000,
                        audio_policy: AudioPolicy::Mute,
                    },
                    _ => LeaseAcquireParams {
                        tier: 2, // ttl_ms == 0 MUST fail closed
                        owner_id: "bad".into(),
                        owner_pid: 10,
                        pidversion: 1,
                        ttl_ms: 0,
                        audio_policy: AudioPolicy::Allow,
                    },
                };
                if broker.lease_acquire(&bad_params).is_ok() {
                    return Err(format!(
                        "step {step_idx}: invalid lease_acquire kind={kind} failed OPEN"
                    ));
                }
                lease_alloc_oracle.record_denied();
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} denied lease_acquire"),
                    before_allocs,
                    broker.lease_acquire_count(),
                )?;
                let after_state = broker.display_active_state();
                if !after_state.semantic_eq(&before_state) {
                    return Err(format!(
                        "step {step_idx}: denied lease_acquire mutated display_active_state"
                    ));
                }
            }
            HwFuzzOp::ReleaseLease { tier, wrong_owner } => {
                let t = *tier % 4;
                if let Some(held) = model_leases.get(&t).cloned() {
                    let owner = if *wrong_owner {
                        "unauthorized-impostor".to_owned()
                    } else {
                        held.owner_id.clone()
                    };
                    let res = broker.lease_release(&LeaseReleaseParams {
                        lease_id: held.lease_id.clone(),
                        owner_id: owner,
                    });
                    if *wrong_owner {
                        if res.is_ok() {
                            return Err(format!(
                                "step {step_idx}: wrong-owner lease_release failed OPEN"
                            ));
                        }
                        lease_alloc_oracle.record_denied();
                    } else {
                        let _ = res.map_err(|e| format!("step {step_idx} valid release: {e}"))?;
                        model_leases.remove(&t);
                    }
                } else {
                    if broker
                        .lease_release(&LeaseReleaseParams {
                            lease_id: "lease-nonexistent".into(),
                            owner_id: "stats".into(),
                        })
                        .is_ok()
                    {
                        return Err(format!(
                            "step {step_idx}: releasing missing lease failed OPEN"
                        ));
                    }
                    lease_alloc_oracle.record_denied();
                }
            }
            HwFuzzOp::DrawFrame {
                forged_lease,
                color,
            } => {
                let pkts_before = broker.status().terminal_packets_sent;
                if *forged_lease {
                    if broker
                        .draw(&DrawRequestParams {
                            lease_id: "forged-lease-id".into(),
                            commands: vec![DrawCmd::Clear {
                                color_rgb565: *color,
                            }],
                        })
                        .is_ok()
                    {
                        return Err(format!("step {step_idx}: forged hw.draw failed OPEN"));
                    }
                    lease_alloc_oracle.record_denied();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} forged draw packets"),
                        pkts_before,
                        broker.status().terminal_packets_sent,
                    )?;
                } else if let Some((_, top)) = model_leases.iter().next_back() {
                    let _ = broker
                        .draw(&DrawRequestParams {
                            lease_id: top.lease_id.clone(),
                            commands: vec![
                                DrawCmd::Clear {
                                    color_rgb565: *color,
                                },
                                DrawCmd::Present,
                            ],
                        })
                        .map_err(|e| format!("step {step_idx} valid draw: {e}"))?;
                }
            }
            HwFuzzOp::PlayTone {
                freq_hz,
                duration_ms,
            } => {
                let expected_muted = model_leases.get(&3).is_some_and(|l| l.mute);
                let pkts_before = broker.status().terminal_packets_sent;
                let outcome = broker
                    .tone(&ToneRequestParams {
                        freq_hz: *freq_hz,
                        duration_ms: *duration_ms,
                        duty: Some(50),
                        volume: Some(80),
                    })
                    .map_err(|e| format!("step {step_idx} hw.tone: {e}"))?;
                if fault_mode == HwFaultMode::EmitToneWhileMuted && expected_muted {
                    // Deliberate fault: inject a real COBS tone packet directly into the terminal
                    // transport while Tier 3 Mute stays active!
                    let tone_pkt = owo_hw_broker::TonePacket {
                        freq_hz: *freq_hz,
                        duration_ms: *duration_ms,
                        duty: 50,
                        volume: 80,
                    };
                    let _ = broker.terminal_mut().submit_tone(&tone_pkt, clock.now_ms());
                }
                let pkts_after = broker.status().terminal_packets_sent;
                if outcome.muted != expected_muted {
                    return Err(format!(
                        "step {step_idx}: tone muted={} != expected {expected_muted}",
                        outcome.muted
                    ));
                }
                if expected_muted && pkts_after > pkts_before {
                    return Err(format!(
                        "step {step_idx}: terminal emitted tone packet while Tier 3 muted ({pkts_before} -> {pkts_after})"
                    ));
                }
            }
            HwFuzzOp::FuzzCobsAndDrawCodec { valid, seed } => {
                let mut r = SplitMix64::new(*seed);
                if *valid {
                    let cmds = vec![
                        DrawCmd::Clear {
                            color_rgb565: (r.next_u64() & 0xFFFF) as u16,
                        },
                        DrawCmd::FillRect {
                            x: (r.next_u64() % 100) as i16,
                            y: (r.next_u64() % 100) as i16,
                            width: 12,
                            height: 12,
                            color_rgb565: 0xF800,
                        },
                        DrawCmd::Present,
                    ];
                    let pkts = encode_draw_batch_cobs(&cmds)
                        .map_err(|e| format!("step {step_idx} encode draw cobs: {e}"))?;
                    let mut decoded = Vec::new();
                    for pkt in &pkts {
                        if pkt.len() >= MAX_COBS_PACKET_BYTES {
                            return Err(format!(
                                "step {step_idx}: COBS packet {} >= {MAX_COBS_PACKET_BYTES}",
                                pkt.len()
                            ));
                        }
                        validate_terminal_packet_cobs(pkt)
                            .map_err(|e| format!("step {step_idx} validate cobs: {e}"))?;
                        let mut batch = decode_draw_packet_cobs(pkt)
                            .map_err(|e| format!("step {step_idx} decode draw cobs: {e}"))?;
                        decoded.append(&mut batch);
                    }
                    if decoded != cmds {
                        return Err(format!("step {step_idx}: COBS DrawCmd roundtrip mismatch"));
                    }
                    // Arbitrary raw COBS roundtrip on random bytes.
                    let raw_len = r.gen_range_usize(1, 64);
                    let mut raw = vec![0u8; raw_len];
                    r.fill_bytes(&mut raw);
                    let enc = cobs_encode(&raw);
                    if enc[..enc.len() - 1].contains(&0) || *enc.last().unwrap_or(&1) != 0 {
                        return Err(format!("step {step_idx}: COBS framing violated zero invariant"));
                    }
                    let dec = cobs_decode(&enc)
                        .map_err(|e| format!("step {step_idx} cobs_decode: {e}"))?;
                    if dec != raw {
                        return Err(format!("step {step_idx}: COBS raw roundtrip mismatch"));
                    }
                } else {
                    // Arbitrary corrupted bytes MUST never panic in COBS or DrawCmd decoders.
                    let len = r.gen_range_usize(0, 96);
                    let mut junk = vec![0u8; len];
                    r.fill_bytes(&mut junk);
                    let _ = cobs_decode(&junk);
                    let _ = decode_draw_packet_cobs(&junk);
                    let _ = validate_terminal_packet_cobs(&junk);
                }
            }
            HwFuzzOp::FuzzRawHidReports { valid, seed } => {
                let mut r = SplitMix64::new(*seed);
                if *valid {
                    let key = [PadKey::K1, PadKey::K2, PadKey::K3][r.next_usize(3)];
                    let pressed = r.next_bool();
                    let mask = (r.next_u64() & 0b111) as u8;
                    let rep = encode_pad_key_report(key, pressed, mask, false);
                    let decoded = decode_pad_key_report(&rep)
                        .map_err(|e| format!("step {step_idx} decode_pad_key_report: {e}"))?;
                    if decoded.key != key || decoded.pressed != pressed {
                        return Err(format!("step {step_idx}: Raw-HID key report mismatch"));
                    }
                    let led_cmd = LedCommand {
                        mask: 0b111,
                        r: r.next_u8(),
                        g: r.next_u8(),
                        b: r.next_u8(),
                        brightness: 128,
                        mode: LedMode::Solid,
                    };
                    let led_rep = encode_pad_led_report(&led_cmd)
                        .map_err(|e| format!("step {step_idx} encode_pad_led_report: {e}"))?;
                    let dec_led = decode_pad_led_report(&led_rep)
                        .map_err(|e| format!("step {step_idx} decode_pad_led_report: {e}"))?;
                    if dec_led.r != led_cmd.r || dec_led.g != led_cmd.g || dec_led.b != led_cmd.b {
                        return Err(format!("step {step_idx}: Raw-HID LED report mismatch"));
                    }
                } else {
                    let mut junk = [0u8; 64];
                    r.fill_bytes(&mut junk);
                    if junk[0] == b'O' && junk[1] == b'W' {
                        junk[0] = b'X';
                    }
                    if decode_pad_key_report(&junk).is_ok() {
                        return Err(format!(
                            "step {step_idx}: bad-magic Raw-HID key report failed OPEN"
                        ));
                    }
                    if decode_pad_led_report(&junk).is_ok() {
                        return Err(format!(
                            "step {step_idx}: bad-magic Raw-HID LED report failed OPEN"
                        ));
                    }
                }
            }
            HwFuzzOp::AdvanceClockAndTick { delta_ms } => {
                let hb_before = broker.status().pad_heartbeat_seq;
                clock.advance_ms(*delta_ms);
                if *delta_ms >= PAD_HEARTBEAT_TIMEOUT_MS
                    && !broker.pad().is_heartbeat_timed_out(clock.now_ms())
                {
                    return Err(format!(
                        "step {step_idx}: pad heartbeat must report timed-out after {delta_ms}ms stall before tick"
                    ));
                }
                let _ = broker
                    .tick(Duration::ZERO)
                    .map_err(|e| format!("step {step_idx} tick: {e}"))?;
                let st = broker.status();
                if st.pad_firmware_fallback_expected {
                    return Err(format!(
                        "step {step_idx}: connected virtual pad unexpectedly expects firmware fallback after tick"
                    ));
                }
                if *delta_ms >= PAD_HEARTBEAT_INTERVAL_MS && st.pad_heartbeat_seq == hb_before {
                    return Err(format!(
                        "step {step_idx}: pad heartbeat did not advance after {delta_ms}ms tick"
                    ));
                }
            }
            HwFuzzOp::AssetUploadAndBlit {
                sprite_slot,
                blit_uncached,
            } => {
                let color = 0x1001u16.wrapping_mul(u16::from(*sprite_slot % 6) + 1);
                let pixels = vec![color; 16 * 32]; // 1,024 bytes per sprite -> 4 KiB budget forces LRU eviction
                let expected_blake3 = compute_asset_blake3(16, 32, &pixels);
                let first = broker
                    .asset_upload(AssetUploadParams {
                        width: 16,
                        height: 32,
                        pixels_rgb565: pixels.clone(),
                    })
                    .map_err(|e| format!("step {step_idx} asset_upload: {e}"))?;
                if first.asset_blake3 != expected_blake3 {
                    return Err(format!(
                        "step {step_idx}: asset_upload BLAKE3 mismatch ({} != {expected_blake3})",
                        first.asset_blake3
                    ));
                }
                if first.used_bytes > FUZZ_PSRAM_BUDGET_BYTES {
                    return Err(format!(
                        "step {step_idx}: PSRAM budget exceeded ({} > {FUZZ_PSRAM_BUDGET_BYTES})",
                        first.used_bytes
                    ));
                }
                // Immediate duplicate upload MUST dedup via BLAKE3 with 0 evictions.
                let dup = broker
                    .asset_upload(AssetUploadParams {
                        width: 16,
                        height: 32,
                        pixels_rgb565: pixels,
                    })
                    .map_err(|e| format!("step {step_idx} asset_upload dedup: {e}"))?;
                if !dup.cache_hit || dup.asset_blake3 != expected_blake3 || dup.evicted_count != 0 {
                    return Err(format!(
                        "step {step_idx}: duplicate asset_upload failed to dedup (hit={} evicted={})",
                        dup.cache_hit, dup.evicted_count
                    ));
                }
                let status = broker.status();
                if status.psram_used_bytes > FUZZ_PSRAM_BUDGET_BYTES {
                    return Err(format!(
                        "step {step_idx}: status psram_used_bytes {} > {FUZZ_PSRAM_BUDGET_BYTES}",
                        status.psram_used_bytes
                    ));
                }

                if let Some((_, top)) = model_leases.iter().next_back() {
                    if *blit_uncached {
                        let pkts_before = broker.status().terminal_packets_sent;
                        if broker
                            .draw(&DrawRequestParams {
                                lease_id: top.lease_id.clone(),
                                commands: vec![DrawCmd::BlitAsset {
                                    asset_blake3: "f".repeat(64),
                                    x: 0,
                                    y: 0,
                                    src_x: None,
                                    src_y: None,
                                    width: Some(16),
                                    height: Some(32),
                                }],
                            })
                            .is_ok()
                        {
                            return Err(format!(
                                "step {step_idx}: uncached BlitAsset failed OPEN"
                            ));
                        }
                        lease_alloc_oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} uncached blit packets"),
                            pkts_before,
                            broker.status().terminal_packets_sent,
                        )?;
                    } else {
                        let _ = broker
                            .draw(&DrawRequestParams {
                                lease_id: top.lease_id.clone(),
                                commands: vec![
                                    DrawCmd::BlitAsset {
                                        asset_blake3: first.asset_blake3,
                                        x: 0,
                                        y: 0,
                                        src_x: None,
                                        src_y: None,
                                        width: Some(16),
                                        height: Some(32),
                                    },
                                    DrawCmd::Present,
                                ],
                            })
                            .map_err(|e| format!("step {step_idx} cached BlitAsset: {e}"))?;
                    }
                }
            }
        }

        // Independent display_active_state invariant check at EVERY step!
        let now_after = clock.now_ms();
        model_leases.retain(|_, l| l.expires_at_ms > now_after);
        let expected_top_tier = model_leases.keys().next_back().copied();
        let expected_muted = model_leases.get(&3).is_some_and(|l| l.mute);
        let disp = broker.display_active_state();
        if disp.active_tier != expected_top_tier {
            return Err(format!(
                "step {step_idx}: active_tier mismatch (observed={:?}, expected={expected_top_tier:?})",
                disp.active_tier
            ));
        }
        if disp.audio_muted != expected_muted {
            return Err(format!(
                "step {step_idx}: audio_muted mismatch (observed={}, expected={expected_muted})",
                disp.audio_muted
            ));
        }
    }

    lease_alloc_oracle.verify_owner_effects("final hw lease count", broker.lease_acquire_count())?;
    Ok(())
}

#[test]
fn layer4_owo_hw_broker_stateful_leases_cobs_hid_and_mute_fuzzer() -> TestResult {
    let budget = FuzzBudget::from_env(0x0628_0006_0001, 64, 14, 24);
    let report = run_stateful_fuzzer(
        "owo-hw-broker",
        "leases_cobs_draw_rawhid_psram_mute_and_idempotency",
        budget,
        9,
        generate_hw_sequence,
        bucket_hw_op,
        |ops| run_hw_sequence(ops, HwFaultMode::None),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_owo_hw_broker_fault_injected_oracle_catches_dup_lease_and_muted_tone() -> TestResult {
    let mut rng = SplitMix64::new(0x0628_DEAD_0006);

    // 1. Duplicate lease allocation on idempotent replay (final active_tier looks identical!).
    let mut noisy_dup = generate_hw_sequence(&mut rng, 12);
    noisy_dup.push(HwFuzzOp::AcquireLeaseIdempotent {
        tier: 1,
        owner_slot: 1,
        mute: false,
        ttl_ms: 10_000,
        replay_same_key: true,
        conflict_retry: false,
    });
    let dup_err = run_hw_sequence(&noisy_dup, HwFaultMode::DuplicateLeaseAcquireOnReplay)
        .err()
        .ok_or("independent lease oracle MUST catch duplicate lease allocation on replay")?;
    assert!(
        dup_err.contains("lease replay")
            && dup_err.contains("forbidden mutation on denied/replayed call"),
        "expected lease-replay zero-mutation diagnostic, got: {dup_err}"
    );
    let shrunk_dup = shrink_failing_sequence(&noisy_dup, |cand| {
        run_hw_sequence(cand, HwFaultMode::DuplicateLeaseAcquireOnReplay).is_err()
    });
    assert_eq!(
        shrunk_dup.len(),
        1,
        "shrinker must reduce 13-op duplicate-lease fault to 1 op; got {shrunk_dup:?}"
    );

    // 2. Tone packet leaked into terminal transport while Tier 3 Mute is active.
    let mut noisy_mute = generate_hw_sequence(&mut rng, 12);
    noisy_mute.push(HwFuzzOp::AcquireLeaseIdempotent {
        tier: 3,
        owner_slot: 2,
        mute: true,
        ttl_ms: 30_000,
        replay_same_key: false,
        conflict_retry: false,
    });
    noisy_mute.push(HwFuzzOp::PlayTone {
        freq_hz: 880,
        duration_ms: 50,
    });
    let mute_err = run_hw_sequence(&noisy_mute, HwFaultMode::EmitToneWhileMuted)
        .err()
        .ok_or("independent terminal packet oracle MUST catch tone emitted while Tier 3 muted")?;
    assert!(
        mute_err.contains("terminal emitted tone packet while Tier 3 muted"),
        "expected muted-tone diagnostic, got: {mute_err}"
    );
    let shrunk_mute = shrink_failing_sequence(&noisy_mute, |cand| {
        run_hw_sequence(cand, HwFaultMode::EmitToneWhileMuted).is_err()
    });
    assert_eq!(
        shrunk_mute.len(),
        2,
        "shrinker must reduce 14-op muted-tone leak to exact 2-op pair; got {shrunk_mute:?}"
    );
    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owo-hw-broker",
            "self_test": "duplicate_lease_and_muted_tone_caught_and_shrunk",
            "dup_shrunk_len": shrunk_dup.len(),
            "mute_shrunk_len": shrunk_mute.len(),
            "status": "verified"
        })
    );
    Ok(())
}
