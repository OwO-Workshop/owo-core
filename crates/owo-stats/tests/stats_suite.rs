//! Unit, state-machine, real `kqueue` zero-wakeup, COBS packet, schema, and live
//! `owod` + `owo-hw-broker` + `owo-stats` end-to-end integration tests.

use std::collections::VecDeque;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    encode_frame, read_frame, write_frame, ClientIdentity, Clock, CtlClient, CtlError,
    CtlServerSession, CtlUnixListener, DrawCmd, Envelope, HelloParams, HelloSnapshot, PeerRole,
    RegisterParams, ServerConfig, ServiceCallParams, StateDeltaParams, StateEntry, StateGetParams,
    SummaryState, ThemePreset, UptimeClock, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_hw_broker::{
    encode_draw_batch_cobs, run_owod_service_loop, HwBroker, HwBrokerConfig, PsramAssetCache,
    Rgb565Framebuffer, MAX_COBS_PACKET_BYTES,
};
use owo_stats::{
    build_ability_manifest, build_boring_card_draw_cmds, compute_cpu_pct_from_ticks,
    compute_ram_pct, create_wake_pair, current_memory_footprint, validate_cadence_ms, CardSink,
    DisplayGateState, HostMetrics, MacosMetricsSampler, MetricsSampler, Reactor, SessionsSummary,
    SetUsageParams, StatsCardFrame, StatsConfig, StatsDaemon, StatsEngine, StatsError,
    StatsSnapshot, UsageMetrics, WaitTimeout, CARD_HEIGHT, CARD_WIDTH, FALLBACK_TIER,
    FALLBACK_TIER_NAME, HW_SERVICE_ID, MAX_CADENCE_MS, MIN_CADENCE_MS, PTYD_SERVICE_ID, SERVICE_ID,
    STATE_KEY_HW_DISPLAY_ACTIVE, STATE_KEY_PTYD_OVERVIEW, STATE_KEY_STATS_CARD,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct SimClock {
    now_ms: AtomicU64,
}

impl SimClock {
    fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, dur: Duration) {
        self.advance_ms(dur.as_millis() as u64);
    }
}

struct CountingSampler {
    samples: VecDeque<HostMetrics>,
    default_sample: HostMetrics,
    calls: Arc<AtomicU64>,
}

impl CountingSampler {
    fn new(default_sample: HostMetrics) -> (Self, Arc<AtomicU64>) {
        let calls = Arc::new(AtomicU64::new(0));
        (
            Self {
                samples: VecDeque::new(),
                default_sample,
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }

    fn push(&mut self, metrics: HostMetrics) {
        self.samples.push_back(metrics);
    }
}

impl MetricsSampler for CountingSampler {
    fn sample(&mut self) -> Result<HostMetrics, StatsError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(self.samples.pop_front().unwrap_or(self.default_sample))
    }
}

#[derive(Default)]
struct RecordingSink {
    frames: Vec<StatsCardFrame>,
}

impl CardSink for RecordingSink {
    fn show_card(
        &mut self,
        frame: &StatsCardFrame,
        _gate: &DisplayGateState,
    ) -> Result<(), StatsError> {
        self.frames.push(frame.clone());
        Ok(())
    }
}

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_test_dir(prefix: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("owo-st-{prefix}-{}-{seq}", std::process::id(),));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn connect_test_client(
    sock_path: &Path,
    pid: u32,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    // Pre-build `HelloParams` before connecting and retry transient handshake EOF/BrokenPipe
    // (defense against Darwin `accept()` inheriting `O_NONBLOCK` on `HubServer`'s listener).
    let hello = HelloParams {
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
            instance_id: format!("stats-e2e-cli-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    };

    let mut last_err: Option<CtlError> = None;
    for attempt in 0..5 {
        let mut client = CtlClient::connect(sock_path, Duration::from_secs(5))?;
        match client.handshake(&hello) {
            Ok(_) => return Ok(client),
            Err(err) if attempt < 4 => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(last_err
        .map_or_else(|| "handshake failed".to_owned(), |e| e.to_string())
        .into())
}

fn call_service(
    client: &mut CtlClient<UnixStream>,
    service_id: &str,
    action: &str,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let params = ServiceCallParams {
        service_id: service_id.to_owned(),
        action: action.to_owned(),
        arguments,
        timeout_ms: Some(5_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let map: Map<String, Value> = serde_json::from_value(serde_json::to_value(params)?)?;
    Ok(client.call("service.call", map)?)
}

fn wait_service_online(
    client: &mut CtlClient<UnixStream>,
    service_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    for _ in 0..80 {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String(service_id.to_owned()));
        let res = client.call("service.discover", params)?;
        if res
            .get("products")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|p| {
                    p.get("service_id").and_then(Value::as_str) == Some(service_id)
                        && p.get("online").and_then(Value::as_bool) == Some(true)
                })
            })
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(format!("service '{service_id}' did not come online in time").into())
}

// ---------------------------------------------------------------------------
// 1. Strict `hw.display_active` Zero-Wakeup Gate & Tier 0 Visibility Tests
// ---------------------------------------------------------------------------

#[test]
fn parked_when_display_inactive_guarantees_zero_wakeups_samples_and_cards() -> TestResult {
    let clock = SimClock::new(1_000);
    let mut engine = StatsEngine::new(StatsConfig::new(500)?);
    let (mut sampler, sample_calls) = CountingSampler::new(HostMetrics {
        cpu_pct: 25.0,
        p_cpu_pct: None,
        e_cpu_pct: None,
        ram_pct: 50.0,
        ram_used_bytes: 8 * 1024 * 1024 * 1024,
        ram_total_bytes: 16 * 1024 * 1024 * 1024,
    });
    let mut sink = RecordingSink::default();

    // Starts fail-closed parked.
    assert!(engine.is_parked());
    assert_eq!(
        engine.next_wait_timeout(clock.now_ms()),
        WaitTimeout::Indefinite
    );

    // Explicitly apply `hw.display_active == false` while a virtual terminal stays connected.
    let mut payload = Map::new();
    payload.insert("active".into(), Value::Bool(false));
    payload.insert("terminal_connected".into(), Value::Bool(true));
    let delta = StateDeltaParams {
        service_id: HW_SERVICE_ID.to_owned(),
        key: STATE_KEY_HW_DISPLAY_ACTIVE.to_owned(),
        removed: false,
        summary_state: Some(SummaryState::Idle),
        payload: Some(payload),
        updated_at_unix_ms: 1_000,
        host_id: None,
        hub_epoch: Some(1),
        seq: Some(1),
        origin_client_id: None,
        origin_host: None,
        hop_count: None,
    };
    let _ = engine.apply_state_delta(&delta);
    assert!(engine.is_parked());

    // Advance 60 full seconds in 250 ms steps: MUST stay parked with 0 wakeups, 0 samples, 0 cards!
    for _ in 0..240 {
        clock.advance_ms(250);
        assert_eq!(
            engine.next_wait_timeout(clock.now_ms()),
            WaitTimeout::Indefinite
        );
        let pushed = engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?;
        assert!(!pushed);
    }

    assert_eq!(engine.timer_wakeups(), 0);
    assert_eq!(engine.samples_taken(), 0);
    assert_eq!(engine.cards_pushed(), 0);
    assert_eq!(sample_calls.load(Ordering::Acquire), 0);
    assert!(sink.frames.is_empty());
    Ok(())
}

#[test]
fn higher_tier_preemption_hides_tier0_and_parks_with_zero_wakeups() -> TestResult {
    let clock = SimClock::new(10_000);
    let mut engine = StatsEngine::new(StatsConfig::new(500)?);
    let (mut sampler, sample_calls) = CountingSampler::new(HostMetrics {
        cpu_pct: 33.0,
        p_cpu_pct: None,
        e_cpu_pct: None,
        ram_pct: 61.0,
        ram_used_bytes: 10,
        ram_total_bytes: 16,
    });
    let mut sink = RecordingSink::default();

    // Activate Tier 0 (`fallback`).
    engine.apply_display_gate(DisplayGateState {
        active: true,
        raw_active: true,
        active_tier: Some(FALLBACK_TIER),
        active_tier_name: Some(FALLBACK_TIER_NAME.to_owned()),
        active_lease_id: Some("lease_t0_000001".to_owned()),
        active_owner_id: Some(SERVICE_ID.to_owned()),
        ..DisplayGateState::default()
    });
    assert!(!engine.is_parked());
    assert_eq!(
        engine.next_wait_timeout(clock.now_ms()),
        WaitTimeout::After(Duration::ZERO)
    );
    assert!(engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?);
    assert_eq!(engine.cards_pushed(), 1);
    assert_eq!(engine.samples_taken(), 1);
    assert_eq!(engine.timer_wakeups(), 0);

    // Preempt with Tier 1 (ambient), Tier 2 (interactive), and Tier 3 (overlay).
    for tier in [1u8, 2, 3] {
        engine.apply_display_gate(DisplayGateState {
            active: true,
            raw_active: true,
            active_tier: Some(tier),
            active_tier_name: Some(format!("tier_{tier}")),
            active_lease_id: Some(format!("lease_t{tier}_000002")),
            active_owner_id: Some("other".to_owned()),
            ..DisplayGateState::default()
        });
        assert!(
            engine.is_parked(),
            "tier {tier} must hide tier 0 and park owo-stats"
        );
        assert_eq!(
            engine.next_wait_timeout(clock.now_ms()),
            WaitTimeout::Indefinite
        );

        clock.advance_ms(2_000);
        assert!(!engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?);
    }

    assert_eq!(engine.timer_wakeups(), 0);
    assert_eq!(engine.samples_taken(), 1);
    assert_eq!(engine.cards_pushed(), 1);
    assert_eq!(sample_calls.load(Ordering::Acquire), 1);

    // Release higher tier back to Tier 0 -> immediate resume without delay!
    engine.apply_display_gate(DisplayGateState {
        active: true,
        raw_active: true,
        active_tier: Some(FALLBACK_TIER),
        active_tier_name: Some(FALLBACK_TIER_NAME.to_owned()),
        active_lease_id: Some("lease_t0_000001".to_owned()),
        active_owner_id: Some(SERVICE_ID.to_owned()),
        ..DisplayGateState::default()
    });
    assert!(!engine.is_parked());
    assert_eq!(
        engine.next_wait_timeout(clock.now_ms()),
        WaitTimeout::After(Duration::ZERO)
    );
    assert!(engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?);
    assert_eq!(engine.cards_pushed(), 2);
    assert_eq!(engine.samples_taken(), 2);
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. 1-2 Hz Cadence Validation & Pacing Tests
// ---------------------------------------------------------------------------

#[test]
fn cadence_enforces_strict_1_to_2_hz_bounds_and_paces_ticks() -> TestResult {
    assert!(validate_cadence_ms(0).is_err());
    assert!(validate_cadence_ms(MIN_CADENCE_MS - 1).is_err());
    assert!(validate_cadence_ms(MAX_CADENCE_MS + 1).is_err());
    assert!(validate_cadence_ms(MIN_CADENCE_MS).is_ok());
    assert!(validate_cadence_ms(750).is_ok());
    assert!(validate_cadence_ms(MAX_CADENCE_MS).is_ok());

    // 2 Hz (500 ms) pacing test over 2_000 ms.
    let clock = SimClock::new(5_000);
    let mut engine = StatsEngine::new(StatsConfig::new(500)?);
    let (mut sampler, _) = CountingSampler::new(HostMetrics {
        cpu_pct: 40.0,
        p_cpu_pct: None,
        e_cpu_pct: None,
        ram_pct: 55.0,
        ram_used_bytes: 8,
        ram_total_bytes: 16,
    });
    let mut sink = RecordingSink::default();

    engine.apply_display_gate(DisplayGateState {
        active: true,
        raw_active: true,
        active_tier: Some(0),
        active_tier_name: Some("fallback".into()),
        active_lease_id: Some("lease_t0_1".into()),
        active_owner_id: Some(SERVICE_ID.into()),
        ..DisplayGateState::default()
    });

    // t = 5_000 (initial immediate render)
    assert!(engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?);
    assert_eq!(
        engine.next_wait_timeout(clock.now_ms()),
        WaitTimeout::After(Duration::from_millis(500))
    );

    // t = 5_499 (1 ms early -> must not fire)
    clock.advance_ms(499);
    assert_eq!(
        engine.next_wait_timeout(clock.now_ms()),
        WaitTimeout::After(Duration::from_millis(1))
    );
    assert!(!engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?);

    // t = 5_500, 6_000, 6_500, 7_000 -> 4 scheduled wakeups at exact 2 Hz
    clock.advance_ms(1);
    assert!(engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?);
    for _ in 0..3 {
        clock.advance_ms(500);
        assert!(engine.tick_if_due(clock.now_ms(), &mut sampler, &mut sink)?);
    }

    assert_eq!(engine.timer_wakeups(), 4);
    assert_eq!(engine.samples_taken(), 5);
    assert_eq!(engine.cards_pushed(), 5);
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. Metrics, Boring Card Rendering & `< 2 KB` COBS Budget Tests
// ---------------------------------------------------------------------------

#[test]
fn boring_card_renders_all_six_metrics_and_fits_single_cobs_packet() -> TestResult {
    let mut sampler_host = HostMetrics {
        cpu_pct: 24.4,
        p_cpu_pct: None,
        e_cpu_pct: None,
        ram_pct: 61.2,
        ram_used_bytes: 10 * 1024 * 1024 * 1024,
        ram_total_bytes: 16 * 1024 * 1024 * 1024,
    };
    let (mut sampler, _) = CountingSampler::new(sampler_host);
    sampler_host.cpu_pct = 24.4;
    sampler.push(sampler_host);

    let mut engine = StatsEngine::new(StatsConfig::default());
    let mut ptyd_payload = Map::new();
    ptyd_payload.insert("live_pty_count".into(), json!(3));
    ptyd_payload.insert("session_count".into(), json!(5));
    ptyd_payload.insert(
        "sessions".into(),
        json!([
            { "id": "s1", "title": "api-srv", "live": true },
            { "id": "s2", "title": "web-dev", "live": true },
            { "id": "s3", "title": "db-mig", "live": true },
            { "id": "s4", "title": "old", "live": false }
        ]),
    );
    let entries = vec![
        StateEntry {
            service_id: HW_SERVICE_ID.to_owned(),
            key: STATE_KEY_HW_DISPLAY_ACTIVE.to_owned(),
            summary_state: Some(SummaryState::Working),
            payload: serde_json::from_value(json!({
                "active": true,
                "active_tier": 0,
                "active_tier_name": "fallback",
                "active_lease_id": "lease_t0_000001",
                "active_owner_id": "stats"
            }))?,
            updated_at_unix_ms: 1_000,
            host_id: None,
        },
        StateEntry {
            service_id: PTYD_SERVICE_ID.to_owned(),
            key: STATE_KEY_PTYD_OVERVIEW.to_owned(),
            summary_state: Some(SummaryState::Working),
            payload: ptyd_payload,
            updated_at_unix_ms: 1_000,
            host_id: None,
        },
    ];
    let _ = engine.apply_state_snapshot(&entries);
    engine.set_usage(SetUsageParams {
        ctx_pct: Some(42.0),
        window_5h_pct: Some(38.0),
        window_7d_pct: Some(64.0),
        active_sessions: None,
        total_sessions: None,
        active_titles: None,
    });

    let mut sink = RecordingSink::default();
    assert!(engine.tick_if_due(1_000, &mut sampler, &mut sink)?);
    assert_eq!(sink.frames.len(), 1);

    let frame = &sink.frames[0];
    assert_eq!(frame.tier, FALLBACK_TIER);
    assert_eq!(frame.tier_name, FALLBACK_TIER_NAME);

    let texts: Vec<&str> = frame
        .draw_commands
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::DrawText { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let joined = texts.join(" | ");
    for expected in [
        "CPU%", "24%", "RAM%", "61%", "CTX%", "42%", "5H", "38%", "7D", "64%", "3 LIVE", "5 TOTAL",
        "API-SRV",
    ] {
        assert!(
            joined.contains(expected),
            "rendered card text missing '{expected}': {joined}"
        );
    }

    // Validate against real `owo-hw-broker` framebuffer validator + `< 2 KB` COBS encoder!
    let psram = PsramAssetCache::new(1024 * 1024);
    Rgb565Framebuffer::validate_cmds(&frame.draw_commands, &psram)?;
    let packets = encode_draw_batch_cobs(&frame.draw_commands)?;
    assert_eq!(
        packets.len(),
        1,
        "Boring stats card should fit in a single <2 KB COBS packet, got {}",
        packets.len()
    );
    assert!(
        packets[0].len() < MAX_COBS_PACKET_BYTES,
        "COBS packet {} bytes must be < {MAX_COBS_PACKET_BYTES}",
        packets[0].len()
    );

    // Verify `stats.card` StateTable publication stays well under 4 KiB and `hw.draw` RPC frame
    // stays safely under Darwin's 8 KiB `net.local.stream.sendspace` limit.
    let pub_params = engine.build_state_publication()?;
    assert_eq!(pub_params.service_id, SERVICE_ID);
    assert_eq!(pub_params.key, STATE_KEY_STATS_CARD);
    pub_params.validate()?;
    let pub_map: Map<String, Value> = serde_json::from_value(serde_json::to_value(&pub_params)?)?;
    let pub_frame = encode_frame(
        &Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params: pub_map,
        },
        MAX_FRAME_BYTES,
    )?;
    assert!(
        pub_frame.len() < 8_192,
        "state.publish frame {} B must stay < 8192 B",
        pub_frame.len()
    );

    let mut draw_args = Map::new();
    draw_args.insert("lease_id".into(), json!("lease_t0_000001"));
    draw_args.insert(
        "commands".into(),
        serde_json::to_value(&frame.draw_commands)?,
    );
    let draw_call = ServiceCallParams {
        service_id: HW_SERVICE_ID.to_owned(),
        action: "draw".to_owned(),
        arguments: draw_args,
        timeout_ms: Some(2_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let draw_map: Map<String, Value> = serde_json::from_value(serde_json::to_value(&draw_call)?)?;
    let draw_frame = encode_frame(
        &Envelope::Req {
            id: 1,
            method: "service.call".to_owned(),
            params: draw_map,
        },
        MAX_FRAME_BYTES,
    )?;
    assert!(
        draw_frame.len() < 8_192,
        "hw.draw RPC frame {} B must stay < 8192 B",
        draw_frame.len()
    );
    Ok(())
}

#[test]
fn cpu_tick_wraparound_ram_calc_and_real_macos_sampler_work() -> TestResult {
    // Wraparound across u32::MAX: user +25, sys +25, idle +50, nice 0 -> 50.0%
    let prev = [u32::MAX - 10, u32::MAX - 5, 100, 0];
    let curr = [14, 19, 150, 0];
    let pct = compute_cpu_pct_from_ticks(Some(prev), curr);
    assert!((pct - 50.0).abs() < 0.01, "expected ~50%, got {pct}");

    assert_eq!(
        compute_cpu_pct_from_ticks(Some([10, 10, 10, 0]), [10, 10, 10, 0]),
        0.0
    );
    assert_eq!(compute_ram_pct(0, 0), 0.0);
    assert!((compute_ram_pct(8, 16) - 50.0).abs() < 0.01);
    assert!((compute_ram_pct(20, 16) - 100.0).abs() < 0.01);

    // Real macOS Mach/sysctl sampling check.
    let mut sampler = MacosMetricsSampler::new();
    let s1 = sampler.sample()?;
    let s2 = sampler.sample()?;
    assert!((0.0..=100.0).contains(&s1.cpu_pct));
    assert!((0.0..=100.0).contains(&s1.ram_pct));
    assert!((0.0..=100.0).contains(&s2.cpu_pct));
    assert!((0.0..=100.0).contains(&s2.ram_pct));
    #[cfg(target_os = "macos")]
    {
        assert!(s1.ram_total_bytes > 0, "expected real macOS HW_MEMSIZE > 0");
        assert!(s1.ram_used_bytes > 0, "expected real macOS used RAM > 0");
        let mem = current_memory_footprint();
        assert!(mem.max_rss_bytes > 0 || mem.phys_footprint_bytes > 0);

        // Regression check: repeated sampling must not leak Mach host port send-right `urefs`.
        unsafe extern "C" {
            static mach_task_self_: u32;
            fn mach_host_self() -> u32;
            fn mach_port_deallocate(task: u32, name: u32) -> libc::c_int;
            fn mach_port_get_refs(
                task: u32,
                name: u32,
                right: libc::c_int,
                refs: *mut u32,
            ) -> libc::c_int;
        }
        const MACH_PORT_RIGHT_SEND: libc::c_int = 0;
        let read_host_urefs = || -> Result<u32, Box<dyn std::error::Error>> {
            let mut refs: u32 = 0;
            // SAFETY: queries and immediately releases a host send right on `mach_task_self_`.
            let rc = unsafe {
                let task = mach_task_self_;
                let host = mach_host_self();
                let rc = mach_port_get_refs(task, host, MACH_PORT_RIGHT_SEND, &raw mut refs);
                let _ = mach_port_deallocate(task, host);
                rc
            };
            if rc != 0 {
                return Err(format!("mach_port_get_refs failed: {rc}").into());
            }
            Ok(refs)
        };
        let refs_before = read_host_urefs()?;
        for _ in 0..200 {
            let _ = sampler.sample()?;
        }
        let refs_after = read_host_urefs()?;
        assert!(
            refs_after <= refs_before + 1,
            "Mach host port urefs leaked across 200 samples: before={refs_before}, after={refs_after}"
        );
    }

    // Smoke-check standalone card builder with missing optional usage fields (`--%`).
    let snap = StatsSnapshot::compose(42, s2, UsageMetrics::default(), &SessionsSummary::default());
    let cmds = build_boring_card_draw_cmds(&snap);
    assert!(cmds
        .iter()
        .any(|c| matches!(c, DrawCmd::DrawText { text, .. } if text.contains("--%"))));
    assert!(cmds
        .iter()
        .any(|c| matches!(c, DrawCmd::DrawText { text, .. } if text.contains("0 IDLE"))));
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. Component Manifest (`owo-component.json`) & AbilityManifest Validation
// ---------------------------------------------------------------------------

#[test]
fn component_manifest_and_ability_manifest_satisfy_v2_schema_and_charter() -> TestResult {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
    let raw = fs::read_to_string(&manifest_path)?;
    let parsed: Value = serde_json::from_str(&raw)?;
    let obj = parsed.as_object().ok_or("manifest must be a JSON object")?;

    assert_eq!(obj.get("schema_version").and_then(Value::as_u64), Some(2));
    assert_eq!(obj.get("service_id").and_then(Value::as_str), Some("stats"));
    assert_eq!(obj.get("version").and_then(Value::as_str), Some("2.0.0"));
    assert_eq!(obj.get("transport").and_then(Value::as_str), Some("owod"));
    assert!(!obj.contains_key("direct_socket_path"));
    assert!(!obj.contains_key("unix_path"));

    let bin_rel = obj
        .get("launch")
        .and_then(|l| l.get("bin_rel"))
        .and_then(Value::as_str)
        .ok_or("missing launch.bin_rel")?;
    assert_eq!(bin_rel, "libexec/owo-stats");
    assert!(!bin_rel.starts_with('/') && !bin_rel.contains(".."));

    // Verify ADR-0002 cleanliness on manifest without embedding literal path prefixes.
    for forbidden in [
        concat!("/", "Users", "/"),
        concat!("/", "Volumes", "/"),
        concat!("/", "opt", "/", "homebrew"),
    ] {
        assert!(
            !raw.contains(forbidden),
            "manifest leaked forbidden path {forbidden}"
        );
    }

    // Verify AbilityManifest command names (`stats.*`) and zero `_` in `service_id`.
    let abilities = build_ability_manifest();
    assert!(!SERVICE_ID.contains('_'));
    let names: Vec<&str> = abilities.commands.iter().map(|c| c.name.as_str()).collect();
    for required in [
        "stats.status",
        "stats.snapshot",
        "stats.set_usage",
        "stats.set_cadence",
        "stats.sync_state",
    ] {
        assert!(names.contains(&required), "missing command {required}");
    }

    // Keep `service.register` wire frame < 8 KiB Darwin AF_UNIX sendspace while `accept_verified`
    // inherits `O_NONBLOCK` from `HubServer`'s listener.
    let reg = RegisterParams {
        service_id: SERVICE_ID.to_owned(),
        version: "2.0.0".to_owned(),
        pid: 1,
        host_id: None,
        capabilities: vec!["commands".into(), "state.publish".into()],
        abilities,
        extra: Map::new(),
    };
    let reg_map: Map<String, Value> = serde_json::from_value(serde_json::to_value(&reg)?)?;
    let reg_frame = encode_frame(
        &Envelope::Req {
            id: 3,
            method: "service.register".to_owned(),
            params: reg_map,
        },
        MAX_FRAME_BYTES,
    )?;
    assert!(
        reg_frame.len() < 8_192,
        "service.register frame {} B must stay < 8192 B",
        reg_frame.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. Real OS `kqueue` Indefinite Wait Zero-Wakeup Proof
// ---------------------------------------------------------------------------

#[test]
fn os_reactor_indefinite_wait_blocks_with_zero_spurious_wakeups_until_woken() -> TestResult {
    let (sock_a, _sock_b) = UnixStream::pair()?;
    let wake_pair = create_wake_pair()?;
    let mut reactor = Reactor::new(sock_a.as_raw_fd(), wake_pair.read_fd)?;
    let wake_handle = wake_pair.handle;

    let woke_at = Arc::new(AtomicU64::new(0));
    let woke_at_clone = Arc::clone(&woke_at);
    let started = Instant::now();

    let waiter = thread::spawn(move || -> Result<(), String> {
        let ready = reactor
            .wait(WaitTimeout::Indefinite)
            .map_err(|e| e.to_string())?;
        if ready.timed_out {
            return Err("Indefinite reactor wait MUST NEVER time out".into());
        }
        if !ready.woken {
            return Err(format!("expected woken=true, got {ready:?}"));
        }
        woke_at_clone.store(started.elapsed().as_millis() as u64, Ordering::Release);
        Ok(())
    });

    // Wait 120 ms with zero traffic -> thread MUST still be parked (0 spurious wakeups).
    thread::sleep(Duration::from_millis(120));
    assert_eq!(woke_at.load(Ordering::Acquire), 0);

    // Signal self-pipe -> thread wakes promptly.
    wake_handle.wake();
    waiter
        .join()
        .map_err(|_| "waiter panicked")?
        .map_err(std::io::Error::other)?;
    let elapsed_ms = woke_at.load(Ordering::Acquire);
    assert!(
        elapsed_ms >= 110,
        "reactor must remain parked until wake (elapsed={elapsed_ms}ms)"
    );
    Ok(())
}

#[test]
fn stats_daemon_zero_idle_wakeups_when_parked_and_wakes_immediately_on_shutdown() -> TestResult {
    let tmp = temp_test_dir("zero-wake-524")?;
    let sock_path = tmp.join("owod.sock");

    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut hub_server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(UptimeClock::new());
    let (mut daemon, wake_handle) = StatsDaemon::connect(
        &sock_path,
        Duration::from_secs(2),
        StatsConfig::default(),
        MacosMetricsSampler::new(),
        clock,
    )?;

    let wakeups = Arc::new(AtomicU64::new(u64::MAX));
    let wakeups_out = Arc::clone(&wakeups);
    let started = Instant::now();
    let worker = thread::spawn(move || -> Result<u64, String> {
        daemon.run().map_err(|err| err.to_string())?;
        let count = daemon.reactor_wakeups();
        wakeups_out.store(count, Ordering::Release);
        Ok(count)
    });

    // Park 320 ms with `hw.display_active == false` -> EventReactor must arm zero timers.
    thread::sleep(Duration::from_millis(320));
    assert_eq!(
        wakeups.load(Ordering::Acquire),
        u64::MAX,
        "parked StatsDaemon must remain blocked until woken"
    );

    let wake_issued = Instant::now();
    wake_handle.wake();
    let observed_wakeups = worker
        .join()
        .map_err(|_| "stats worker panicked")?
        .map_err(std::io::Error::other)?;
    let shutdown_latency = wake_issued.elapsed();
    let total_elapsed = started.elapsed();

    // Expect at most 3 reactor wait returns over 320 ms:
    // (1) `owod` echoing the initial `stats.card` `state.delta`,
    // (2) `owod` echoing the initial `stats.applied_config` `state.delta`, and
    // (3) our explicit `wake_handle.wake()` — proving 0 idle timer wakeups while parked.
    assert!(
        total_elapsed >= Duration::from_millis(300),
        "daemon exited prematurely: {total_elapsed:?}"
    );
    assert!(
        observed_wakeups <= 3,
        "expected <= 3 EventReactor wakeups (initial state.delta echoes + explicit wake), got {observed_wakeups}"
    );
    assert!(
        shutdown_latency < Duration::from_millis(200),
        "StatsDaemon wake latency too high: {shutdown_latency:?}"
    );

    hub_server.stop();
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

// ---------------------------------------------------------------------------
// 6. Full Live `owod` + `owo-hw-broker` + `owo-stats` End-to-End Integration
// ---------------------------------------------------------------------------

#[test]
fn live_owod_hw_broker_and_owo_stats_strict_gate_and_capture_e2e() -> TestResult {
    let tmp = temp_test_dir("live-e2e")?;
    let sock_path = tmp.join("owod.sock");

    // 1. Start real `owod` HubServer.
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut hub_server = HubServer::bind(&sock_path, hub)?;

    // 2. Start real `owo-hw-broker` (`service_id = "hw"`, virtual pad + virtual terminal).
    let hw_shutdown = Arc::new(AtomicBool::new(false));
    let hw_clock = Arc::new(UptimeClock::new());
    let hw_broker = Arc::new(std::sync::Mutex::new(HwBroker::new(
        HwBrokerConfig::headless_virtual(tmp.clone()),
        hw_clock,
    )?));
    let hw_sock = sock_path.clone();
    let hw_broker_ref = Arc::clone(&hw_broker);
    let hw_shutdown_ref = Arc::clone(&hw_shutdown);
    let hw_thread = thread::spawn(move || {
        for attempt in 0..5 {
            if hw_shutdown_ref.load(Ordering::Acquire) {
                break;
            }
            match run_owod_service_loop(
                &hw_sock,
                Arc::clone(&hw_broker_ref),
                Arc::clone(&hw_shutdown_ref),
            ) {
                Ok(()) => break,
                Err(_) if attempt < 4 && !hw_shutdown_ref.load(Ordering::Acquire) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    });

    // 3. Connect control client and wait for `hw` to register and publish `hw.display_active=false`.
    let pid = std::process::id().max(1);
    let mut client = connect_test_client(&sock_path, pid)?;
    wait_service_online(&mut client, HW_SERVICE_ID)?;

    // 4. Start real `owo-stats` (`service_id = "stats"`) at 2 Hz (`500 ms`) with CountingSampler.
    let (sampler, sample_calls) = CountingSampler::new(HostMetrics {
        cpu_pct: 28.0,
        p_cpu_pct: None,
        e_cpu_pct: None,
        ram_pct: 58.0,
        ram_used_bytes: 9 * 1024 * 1024 * 1024,
        ram_total_bytes: 16 * 1024 * 1024 * 1024,
    });
    let (mut stats_daemon, stats_wake) = StatsDaemon::connect(
        &sock_path,
        Duration::from_secs(5),
        StatsConfig::new(500)?,
        sampler,
        Arc::new(UptimeClock::new()),
    )?;
    let stats_thread = thread::spawn(move || stats_daemon.run());
    wait_service_online(&mut client, SERVICE_ID)?;

    // PHASE 1: `hw.display_active == false` -> MUST stay parked for > 1 full cadence (`650 ms`)
    // with ZERO timer wakeups, ZERO samples, ZERO `hw.draw` calls!
    thread::sleep(Duration::from_millis(650));
    let parked_status = call_service(&mut client, SERVICE_ID, "status", Map::new())?;
    assert_eq!(
        parked_status.get("parked").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        parked_status.get("display_active").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        parked_status.get("timer_wakeups").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        parked_status.get("samples_taken").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        parked_status.get("cards_pushed").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(sample_calls.load(Ordering::Acquire), 0);

    // Populate CTX%, 5H, 7D, and active sessions via `stats.set_usage`.
    let mut usage_args = Map::new();
    usage_args.insert("ctx_pct".into(), json!(42.0));
    usage_args.insert("window_5h_pct".into(), json!(38.0));
    usage_args.insert("window_7d_pct".into(), json!(64.0));
    usage_args.insert("active_sessions".into(), json!(3));
    usage_args.insert("total_sessions".into(), json!(5));
    usage_args.insert(
        "active_titles".into(),
        json!(["api-srv", "web-dev", "db-mig"]),
    );
    let _ = call_service(&mut client, SERVICE_ID, "set_usage", usage_args)?;

    // PHASE 2: Activate Tier 0 (`fallback`) on `hw`, sync `owo-stats`, and verify `2 Hz` rendering!
    let mut acq_t0 = Map::new();
    acq_t0.insert("tier".into(), json!(0));
    acq_t0.insert("owner_id".into(), json!(SERVICE_ID));
    acq_t0.insert("owner_pid".into(), json!(pid));
    acq_t0.insert("pidversion".into(), json!(1));
    acq_t0.insert("ttl_ms".into(), json!(30_000));
    let t0_lease = call_service(&mut client, HW_SERVICE_ID, "lease_acquire", acq_t0)?;
    assert_eq!(t0_lease.get("tier").and_then(Value::as_u64), Some(0));

    let synced_active = call_service(&mut client, SERVICE_ID, "sync_state", Map::new())?;
    assert_eq!(
        synced_active.get("parked").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        synced_active.get("tier0_visible").and_then(Value::as_bool),
        Some(true)
    );

    // Wait 650 ms (> 1 `500 ms` tick) so initial render + at least 1 scheduled `2 Hz` tick fire.
    thread::sleep(Duration::from_millis(650));
    let active_status = call_service(&mut client, SERVICE_ID, "status", Map::new())?;
    let pushed_active = active_status
        .get("cards_pushed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let wakeups_active = active_status
        .get("timer_wakeups")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    assert!(
        pushed_active >= 2,
        "expected >= 2 pushed cards at 2 Hz over 650ms, got {pushed_active}"
    );
    assert!(
        wakeups_active >= 1,
        "expected >= 1 timer wakeup at 2 Hz over 650ms, got {wakeups_active}"
    );

    // Verify `stats.snapshot` returns the active card snapshot and invalid `stats.set_cadence` fails closed.
    let snap_res = call_service(&mut client, SERVICE_ID, "snapshot", Map::new())?;
    assert_eq!(snap_res.get("parked").and_then(Value::as_bool), Some(false));
    assert!(snap_res.get("snapshot").is_some_and(Value::is_object));
    let mut bad_cadence = Map::new();
    bad_cadence.insert("cadence_ms".into(), json!(499));
    assert!(
        call_service(&mut client, SERVICE_ID, "set_cadence", bad_cadence).is_err(),
        "out-of-range cadence 499 ms must fail closed over live RPC"
    );

    // Verify `stats.card` projection is published on `owod` `StateTable`.
    let get_card_params: Map<String, Value> =
        serde_json::from_value(serde_json::to_value(StateGetParams {
            service_id: Some(SERVICE_ID.to_owned()),
            key: Some(STATE_KEY_STATS_CARD.to_owned()),
            host_id: None,
        })?)?;
    let card_state = client.call("state.get", get_card_params)?;
    let card_entries = card_state
        .get("entries")
        .and_then(Value::as_array)
        .ok_or("expected stats.card state entry")?;
    assert_eq!(card_entries.len(), 1);
    assert_eq!(
        card_entries[0]
            .get("payload")
            .and_then(|p| p.get("active"))
            .and_then(Value::as_bool),
        Some(true)
    );

    // Verify `hw.capture` renders a real 600x450 non-blank PNG of our Boring stats card!
    let capture_out = tmp.join("stats-card.png");
    let mut cap_args = Map::new();
    cap_args.insert("surface".into(), json!("hw"));
    cap_args.insert("out_path".into(), json!(capture_out.to_string_lossy()));
    let cap_res = call_service(&mut client, HW_SERVICE_ID, "capture", cap_args)?;
    assert_eq!(
        cap_res.get("width").and_then(Value::as_u64),
        Some(u64::from(CARD_WIDTH))
    );
    assert_eq!(
        cap_res.get("height").and_then(Value::as_u64),
        Some(u64::from(CARD_HEIGHT))
    );
    assert!(capture_out.exists() && fs::metadata(&capture_out)?.len() > 100);
    if let Some(proof_png) = std::env::var_os("OWO_STATS_PROOF_PNG") {
        let _ = fs::copy(&capture_out, proof_png);
    }

    // PHASE 3: Preempt Tier 0 with Tier 1 (`ambient`) -> `owo-stats` MUST immediately re-park
    // with ZERO further wakeups, ZERO further samples, ZERO further `hw.draw` pushes!
    let mut acq_t1 = Map::new();
    acq_t1.insert("tier".into(), json!(1));
    acq_t1.insert("owner_id".into(), json!("buddy"));
    acq_t1.insert("owner_pid".into(), json!(pid));
    acq_t1.insert("pidversion".into(), json!(1));
    acq_t1.insert("ttl_ms".into(), json!(30_000));
    let _ = call_service(&mut client, HW_SERVICE_ID, "lease_acquire", acq_t1)?;

    let reparked = call_service(&mut client, SERVICE_ID, "sync_state", Map::new())?;
    assert_eq!(reparked.get("parked").and_then(Value::as_bool), Some(true));
    assert_eq!(
        reparked.get("tier0_visible").and_then(Value::as_bool),
        Some(false)
    );
    let wakeups_at_park = reparked
        .get("timer_wakeups")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let samples_at_park = reparked
        .get("samples_taken")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cards_at_park = reparked
        .get("cards_pushed")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    thread::sleep(Duration::from_millis(650));
    let still_parked = call_service(&mut client, SERVICE_ID, "status", Map::new())?;
    assert_eq!(
        still_parked.get("parked").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        still_parked.get("timer_wakeups").and_then(Value::as_u64),
        Some(wakeups_at_park),
        "0 timer wakeups permitted while Tier 0 is preempted"
    );
    assert_eq!(
        still_parked.get("samples_taken").and_then(Value::as_u64),
        Some(samples_at_park),
        "0 samples permitted while Tier 0 is preempted"
    );
    assert_eq!(
        still_parked.get("cards_pushed").and_then(Value::as_u64),
        Some(cards_at_park),
        "0 hw.draw card pushes permitted while Tier 0 is preempted"
    );

    // Clean teardown.
    stats_wake.wake();
    stats_thread.join().map_err(|_| "stats_thread panicked")??;
    hw_shutdown.store(true, Ordering::Release);
    hw_thread.join().map_err(|_| "hw_thread panicked")??;
    hub_server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn state_snapshot_clears_stale_ptyd_sessions_and_set_usage_updates_card_while_parked() -> TestResult
{
    let mut engine = StatsEngine::new(StatsConfig::default());

    // 1. `ptyd.overview` populates sessions, and a later snapshot without `ptyd.overview` clears them.
    let ptyd_entry = StateEntry {
        service_id: PTYD_SERVICE_ID.to_owned(),
        key: STATE_KEY_PTYD_OVERVIEW.to_owned(),
        summary_state: Some(SummaryState::Working),
        payload: serde_json::from_value(json!({
            "live_pty_count": 2,
            "session_count": 3,
            "sessions": [{ "id": "s1", "title": "api", "live": true }]
        }))?,
        updated_at_unix_ms: 100,
        host_id: None,
    };
    assert!(engine.apply_state_snapshot(&[ptyd_entry]));
    let pub1 = engine.build_state_publication()?;
    assert_eq!(
        pub1.payload.get("active_sessions").and_then(Value::as_u64),
        Some(2)
    );
    assert!(engine.apply_state_snapshot(&[]));
    let pub2 = engine.build_state_publication()?;
    assert_eq!(
        pub2.payload.get("active_sessions").and_then(Value::as_u64),
        Some(0)
    );

    // 2. Manual `stats.set_usage` updates `stats.card` usage fields immediately even while parked
    //    (and survives an empty `apply_state_snapshot`).
    engine.set_usage(SetUsageParams {
        ctx_pct: Some(51.0),
        window_5h_pct: Some(22.0),
        window_7d_pct: Some(77.0),
        active_sessions: Some(1),
        total_sessions: Some(2),
        active_titles: Some(vec!["ops".to_owned()]),
    });
    assert!(!engine.apply_state_snapshot(&[]));
    let pub3 = engine.build_state_publication()?;
    assert_eq!(
        pub3.payload.get("ctx_pct").and_then(Value::as_f64),
        Some(51.0)
    );
    assert_eq!(
        pub3.payload.get("window_5h_pct").and_then(Value::as_f64),
        Some(22.0)
    );
    assert_eq!(
        pub3.payload.get("window_7d_pct").and_then(Value::as_f64),
        Some(77.0)
    );
    assert_eq!(
        pub3.payload.get("active_sessions").and_then(Value::as_u64),
        Some(1)
    );
    Ok(())
}

#[test]
fn ptyd_usage_updates_and_clears_stale_ctx_pct_across_null_clear_remove_and_snapshot() -> TestResult
{
    let mut engine = StatsEngine::new(StatsConfig::default());
    let mk_delta = |service_id: &str,
                    key: &str,
                    removed: bool,
                    summary_state: Option<SummaryState>,
                    payload: Option<Value>,
                    seq: u64|
     -> Result<StateDeltaParams, serde_json::Error> {
        let payload = match payload {
            Some(v) => Some(serde_json::from_value(v)?),
            None => None,
        };
        Ok(StateDeltaParams {
            service_id: service_id.to_owned(),
            key: key.to_owned(),
            removed,
            summary_state,
            payload,
            updated_at_unix_ms: 1_000 + seq,
            host_id: None,
            hub_epoch: Some(1),
            seq: Some(seq),
            origin_client_id: None,
            origin_host: None,
            hop_count: None,
        })
    };

    // 1. `auth.quota` provides 5H quota; `ptyd.usage` provides explicit CTX%.
    let auth_delta = mk_delta(
        "auth",
        "quota",
        false,
        Some(SummaryState::Working),
        Some(json!({ "window_5h_pct": 31.0 })),
        1,
    )?;
    assert!(engine.apply_state_delta(&auth_delta));

    let ptyd_usage_set = mk_delta(
        PTYD_SERVICE_ID,
        owo_stats::STATE_KEY_PTYD_USAGE,
        false,
        Some(SummaryState::Working),
        Some(json!({ "ctx_pct": 64, "window_7d_pct": 19 })),
        2,
    )?;
    assert!(engine.apply_state_delta(&ptyd_usage_set));
    let card1 = engine.build_state_publication()?;
    assert_eq!(
        card1.payload.get("ctx_pct").and_then(Value::as_f64),
        Some(64.0)
    );
    assert_eq!(
        card1.payload.get("window_5h_pct").and_then(Value::as_f64),
        Some(31.0)
    );
    assert_eq!(
        card1.payload.get("window_7d_pct").and_then(Value::as_f64),
        Some(19.0)
    );

    // 2. Explicit `ctx_pct: null` clears stale `ctx_pct` without wiping `auth.quota` 5H.
    let ptyd_usage_null = mk_delta(
        PTYD_SERVICE_ID,
        owo_stats::STATE_KEY_PTYD_USAGE,
        false,
        Some(SummaryState::Working),
        Some(json!({ "ctx_pct": null })),
        3,
    )?;
    assert!(engine.apply_state_delta(&ptyd_usage_null));
    let card2 = engine.build_state_publication()?;
    assert!(
        card2.payload.get("ctx_pct").is_none(),
        "ctx_pct must be cleared"
    );
    assert_eq!(
        card2.payload.get("window_5h_pct").and_then(Value::as_f64),
        Some(31.0),
        "auth.quota 5H must remain intact"
    );
    assert!(
        card2.payload.get("window_7d_pct").is_none(),
        "ptyd-owned 7D must clear when omitted from ptyd.usage"
    );

    // 3. Re-populate via `ptyd.usage`, then clear via the exact `build_usage_projection()` clear
    //    payload (`clear: true` + `ctx_pct: null`) and verify `auth.quota` 5H survives intact.
    assert!(engine.apply_state_delta(&ptyd_usage_set));
    let ptyd_usage_clear = mk_delta(
        PTYD_SERVICE_ID,
        owo_stats::STATE_KEY_PTYD_USAGE,
        false,
        Some(SummaryState::Idle),
        Some(json!({
            "service_id": "ptyd",
            "source": "explicit",
            "clear": true,
            "session_id": null,
            "ctx_pct": null,
            "window_5h_pct": null,
            "window_7d_pct": null
        })),
        4,
    )?;
    assert!(engine.apply_state_delta(&ptyd_usage_clear));
    let card3 = engine.build_state_publication()?;
    assert!(card3.payload.get("ctx_pct").is_none());
    assert_eq!(
        card3.payload.get("window_5h_pct").and_then(Value::as_f64),
        Some(31.0)
    );
    assert!(card3.payload.get("window_7d_pct").is_none());

    // 4. BTreeMap-ordered `apply_state_snapshot` (`auth.quota` before cleared `ptyd.usage`)
    //    must preserve `auth.quota` 5H and manual `stats.set_usage`.
    engine.set_usage(SetUsageParams {
        ctx_pct: Some(44.0),
        ..SetUsageParams::default()
    });
    let auth_entry = StateEntry {
        service_id: "auth".to_owned(),
        key: "quota".to_owned(),
        summary_state: Some(SummaryState::Working),
        payload: serde_json::from_value(json!({ "window_5h_pct": 31.0 }))?,
        updated_at_unix_ms: 100,
        host_id: None,
    };
    let cleared_ptyd_entry = StateEntry {
        service_id: PTYD_SERVICE_ID.to_owned(),
        key: owo_stats::STATE_KEY_PTYD_USAGE.to_owned(),
        summary_state: Some(SummaryState::Idle),
        payload: serde_json::from_value(json!({
            "clear": true,
            "ctx_pct": null,
            "window_5h_pct": null,
            "window_7d_pct": null
        }))?,
        updated_at_unix_ms: 101,
        host_id: None,
    };
    let _ = engine.apply_state_snapshot(&[auth_entry, cleared_ptyd_entry]);
    let card_snap = engine.build_state_publication()?;
    assert_eq!(
        card_snap
            .payload
            .get("window_5h_pct")
            .and_then(Value::as_f64),
        Some(31.0),
        "cleared ptyd.usage in snapshot must not wipe auth.quota 5H"
    );
    assert_eq!(
        card_snap.payload.get("ctx_pct").and_then(Value::as_f64),
        Some(44.0),
        "cleared ptyd.usage must not wipe manual stats.set_usage"
    );

    // 5. Re-populate via `ptyd.usage`, then clear via `delta.removed = true`.
    assert!(engine.apply_state_delta(&ptyd_usage_set));
    let ptyd_usage_removed = mk_delta(
        PTYD_SERVICE_ID,
        owo_stats::STATE_KEY_PTYD_USAGE,
        true,
        None,
        None,
        5,
    )?;
    assert!(engine.apply_state_delta(&ptyd_usage_removed));
    let card4 = engine.build_state_publication()?;
    assert!(card4.payload.get("ctx_pct").is_none());

    // 6. Snapshot absence clears ptyd-owned `ctx_pct`, while manual `stats.set_usage` survives.
    assert!(engine.apply_state_delta(&ptyd_usage_set));
    assert!(engine.apply_state_snapshot(&[]));
    assert!(engine
        .build_state_publication()?
        .payload
        .get("ctx_pct")
        .is_none());

    engine.set_usage(SetUsageParams {
        ctx_pct: Some(52.0),
        ..SetUsageParams::default()
    });
    assert!(!engine.apply_state_snapshot(&[]));
    assert_eq!(
        engine
            .build_state_publication()?
            .payload
            .get("ctx_pct")
            .and_then(Value::as_f64),
        Some(52.0)
    );
    Ok(())
}

#[test]
fn daemon_handles_state_deltas_external_lease_recovery_hub_draining_and_clean_eof() -> TestResult {
    let tmp = temp_test_dir("wire")?;
    let sock_path = tmp.join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let server_thread = thread::spawn(move || -> Result<(), String> {
        let srv_cfg = ServerConfig::default();

        // Connection 1: tests `state.delta`, failing external lease -> own `hw.lease_acquire` recovery,
        // `service.call` validation, and `hub.draining` clean exit.
        let (stream1, peer1) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut sess1 = CtlServerSession::new(stream1, peer1);
        let snap = HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 0,
        };
        let _ = sess1
            .accept_hello(&srv_cfg, "ses_0000000000000001".to_owned(), snap.clone())
            .map_err(|e| e.to_string())?;
        let mut s1 = sess1.into_inner();
        s1.set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        s1.set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;

        // Answer `state.watch`, `events.subscribe`, `config.get("stats.cadence_ms")`, and `service.register`.
        for _ in 0..4 {
            let env = read_frame(&mut s1, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
            let Envelope::Req { id, method, .. } = env else {
                return Err(format!("expected startup req, got {env:?}"));
            };
            let result: Map<String, Value> = match method.as_str() {
                "state.watch" => serde_json::from_value(json!({
                    "subscribed": true,
                    "snapshot": [],
                    "hub_epoch": 1,
                    "seq": 1
                }))
                .map_err(|e| e.to_string())?,
                "events.subscribe" => serde_json::from_value(json!({
                    "subscribed": ["config.changed"],
                    "hub_epoch": 1,
                    "seq": 1
                }))
                .map_err(|e| e.to_string())?,
                "config.get" => serde_json::from_value(json!({
                    "found": true,
                    "value": 500,
                    "config_rev": 1
                }))
                .map_err(|e| e.to_string())?,
                "service.register" => serde_json::from_value(json!({
                    "service_id": SERVICE_ID,
                    "registered": true,
                    "registry_rev": 1
                }))
                .map_err(|e| e.to_string())?,
                other => return Err(format!("unexpected startup method {other}")),
            };
            write_frame(&mut s1, &Envelope::ResOk { id, result }, MAX_FRAME_BYTES)
                .map_err(|e| e.to_string())?;
        }
        // Read initial parked `state.publish` (`stats.card` + `stats.applied_config`).
        let _ = read_frame(&mut s1, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        let _ = read_frame(&mut s1, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;

        // Verify invalid `service.call` target service_id and non-object `sync_state` arguments fail closed.
        let mut bad_svc = Map::new();
        bad_svc.insert("service_id".into(), json!("other"));
        bad_svc.insert("action".into(), json!("status"));
        write_frame(
            &mut s1,
            &Envelope::Req {
                id: 2,
                method: "service.call".to_owned(),
                params: bad_svc,
            },
            MAX_FRAME_BYTES,
        )
        .map_err(|e| e.to_string())?;
        let bad_svc_res = read_frame(&mut s1, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        if !matches!(bad_svc_res, Envelope::ResErr { id: 2, .. }) {
            return Err(format!(
                "expected ResErr for mismatched service_id, got {bad_svc_res:?}"
            ));
        }

        let mut bad_sync = Map::new();
        bad_sync.insert("service_id".into(), json!(SERVICE_ID));
        bad_sync.insert("action".into(), json!("sync_state"));
        bad_sync.insert("arguments".into(), json!(123));
        write_frame(
            &mut s1,
            &Envelope::Req {
                id: 4,
                method: "service.call".to_owned(),
                params: bad_sync,
            },
            MAX_FRAME_BYTES,
        )
        .map_err(|e| e.to_string())?;
        let bad_sync_res = read_frame(&mut s1, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        if !matches!(bad_sync_res, Envelope::ResErr { id: 4, .. }) {
            return Err(format!(
                "expected ResErr for invalid sync_state args, got {bad_sync_res:?}"
            ));
        }

        // Send `state.delta` activating Tier 0 with external `lease_ext_1`.
        let delta = serde_json::from_value::<Map<String, Value>>(json!({
            "service_id": HW_SERVICE_ID,
            "key": STATE_KEY_HW_DISPLAY_ACTIVE,
            "removed": false,
            "summary_state": "working",
            "payload": {
                "active": true,
                "active_tier": 0,
                "active_tier_name": "fallback",
                "active_lease_id": "lease_ext_1",
                "active_owner_id": "other"
            },
            "updated_at_unix_ms": 2000
        }))
        .map_err(|e| e.to_string())?;
        write_frame(
            &mut s1,
            &Envelope::Notify {
                method: "state.delta".to_owned(),
                seq: Some(2),
                ts_ms: Some(2000),
                params: delta,
            },
            MAX_FRAME_BYTES,
        )
        .map_err(|e| e.to_string())?;

        // Expect `state.publish`, then `hw.draw` onto `lease_ext_1`. Fail it with `InvalidParams`.
        let mut saw_own_draw = false;
        let mut rejected_ext = false;
        for _ in 0..10 {
            let env = read_frame(&mut s1, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
            if let Envelope::Req { id, method, params } = env {
                if method != "service.call" {
                    continue;
                }
                let action = params.get("action").and_then(Value::as_str).unwrap_or("");
                if action == "draw" {
                    let lid = params
                        .get("arguments")
                        .and_then(|a| a.get("lease_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if lid == "lease_ext_1" && !rejected_ext {
                        rejected_ext = true;
                        write_frame(
                            &mut s1,
                            &Envelope::ResErr {
                                id,
                                error: owo_ctl::ErrorObject::new(
                                    owo_ctl::ErrorCode::InvalidParams,
                                    "expired external lease",
                                ),
                            },
                            MAX_FRAME_BYTES,
                        )
                        .map_err(|e| e.to_string())?;
                    } else if lid == "lease_own_2" {
                        saw_own_draw = true;
                        write_frame(
                            &mut s1,
                            &Envelope::ResOk {
                                id,
                                result: Map::new(),
                            },
                            MAX_FRAME_BYTES,
                        )
                        .map_err(|e| e.to_string())?;
                        break;
                    } else {
                        return Err(format!("unexpected draw onto '{lid}'"));
                    }
                } else if action == "lease_acquire" {
                    let res: Map<String, Value> = serde_json::from_value(json!({
                        "lease_id": "lease_own_2",
                        "ttl_ms": 60_000
                    }))
                    .map_err(|e| e.to_string())?;
                    write_frame(
                        &mut s1,
                        &Envelope::ResOk { id, result: res },
                        MAX_FRAME_BYTES,
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
        if !rejected_ext || !saw_own_draw {
            return Err(
                "daemon did not recover from failed external lease to own lease_acquire".into(),
            );
        }

        // Send `hub.draining` -> daemon must exit cleanly with `Ok(())`.
        write_frame(
            &mut s1,
            &Envelope::Notify {
                method: "hub.draining".to_owned(),
                seq: Some(3),
                ts_ms: Some(2500),
                params: Map::new(),
            },
            MAX_FRAME_BYTES,
        )
        .map_err(|e| e.to_string())?;

        // Connection 2: clean EOF at frame boundary must also return `Ok(())` without error.
        let (stream2, peer2) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut sess2 = CtlServerSession::new(stream2, peer2);
        let _ = sess2
            .accept_hello(&srv_cfg, "ses_0000000000000002".to_owned(), snap)
            .map_err(|e| e.to_string())?;
        let mut s2 = sess2.into_inner();
        for _ in 0..3 {
            let env = read_frame(&mut s2, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
            let Envelope::Req { id, method, .. } = env else {
                return Err("expected startup req on conn 2".into());
            };
            let result: Map<String, Value> = match method.as_str() {
                "state.watch" => serde_json::from_value(json!({
                    "subscribed": true,
                    "snapshot": [],
                    "hub_epoch": 1,
                    "seq": 1
                }))
                .map_err(|e| e.to_string())?,
                "events.subscribe" => serde_json::from_value(json!({
                    "subscribed": ["config.changed"],
                    "hub_epoch": 1,
                    "seq": 1
                }))
                .map_err(|e| e.to_string())?,
                _ => serde_json::from_value(json!({
                    "service_id": SERVICE_ID,
                    "registered": true,
                    "registry_rev": 2
                }))
                .map_err(|e| e.to_string())?,
            };
            write_frame(&mut s2, &Envelope::ResOk { id, result }, MAX_FRAME_BYTES)
                .map_err(|e| e.to_string())?;
        }
        let _ = read_frame(&mut s2, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        let _ = read_frame(&mut s2, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        drop(s2);
        Ok(())
    });

    let (sampler1, _) = CountingSampler::new(HostMetrics {
        cpu_pct: 12.0,
        p_cpu_pct: None,
        e_cpu_pct: None,
        ram_pct: 40.0,
        ram_used_bytes: 4,
        ram_total_bytes: 10,
    });
    let (mut daemon1, _wake1) = StatsDaemon::connect_with_cadence_sync(
        &sock_path,
        Duration::from_secs(2),
        StatsConfig::default(),
        true,
        sampler1,
        Arc::new(UptimeClock::new()),
    )?;
    assert_eq!(daemon1.engine().cadence_ms(), 500);
    daemon1.run()?;

    let (sampler2, _) = CountingSampler::new(HostMetrics {
        cpu_pct: 10.0,
        p_cpu_pct: None,
        e_cpu_pct: None,
        ram_pct: 30.0,
        ram_used_bytes: 3,
        ram_total_bytes: 10,
    });
    let (mut daemon2, _wake2) = StatsDaemon::connect(
        &sock_path,
        Duration::from_secs(2),
        StatsConfig::default(),
        sampler2,
        Arc::new(UptimeClock::new()),
    )?;
    daemon2.run()?;

    server_thread
        .join()
        .map_err(|_| "server_thread panicked")?
        .map_err(std::io::Error::other)?;
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn cli_once_snapshot_and_invalid_cadence_fail_closed() -> TestResult {
    let bin = env!("CARGO_BIN_EXE_owo-stats");
    let ok_out = Command::new(bin).arg("--once-snapshot").output()?;
    assert!(
        ok_out.status.success(),
        "expected --once-snapshot success: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&ok_out.stdout)?;
    assert_eq!(
        parsed.get("service_id").and_then(Value::as_str),
        Some(SERVICE_ID)
    );
    assert!(parsed.get("memory").is_some_and(Value::is_object));

    let bad_out = Command::new(bin).args(["--cadence-ms", "499"]).output()?;
    assert!(
        !bad_out.status.success(),
        "--cadence-ms 499 must fail closed"
    );
    Ok(())
}

#[test]
fn cluster_aware_pe_cpu_activity_monitor_ram_and_cobs_card_budget() -> TestResult {
    // 1. 4 pegged E-cores (indices 0..4) + 8 idle P-cores (indices 4..12) on Apple Silicon:
    //    must report P:0% E:100% instead of masking into flat 33%.
    let prev = [[100u32, 0, 100, 0]; 12];
    let mut curr = prev;
    for core in &mut curr[0..4] {
        core[0] += 100; // E-cores 100% busy
    }
    for core in &mut curr[4..12] {
        core[2] += 100; // P-cores 100% idle
    }
    let (overall, p_pct, e_pct) = owo_stats::compute_cluster_cpu_pcts(Some(&prev), &curr, 8, 4);
    assert!(
        (overall - 33.33).abs() < 0.5,
        "overall expected ~33.3%, got {overall}"
    );
    assert_eq!(p_pct, Some(0.0));
    assert_eq!(e_pct, Some(100.0));
    assert_eq!(
        owo_stats::format_cpu_cluster_text(overall, p_pct, e_pct),
        "P:0% E:100%"
    );

    // 2. Activity Monitor RAM math: app = (internal - purgeable) * page, used = app + wired + compressed.
    let (app, wired, compressed, used) =
        owo_stats::compute_activity_monitor_ram_bytes(1_000, 200, 300, 100, 16_384);
    assert_eq!(app, 800 * 16_384);
    assert_eq!(wired, 300 * 16_384);
    assert_eq!(compressed, 100 * 16_384);
    assert_eq!(used, 1_200 * 16_384);

    // Edge cases: purgeable > internal saturates to 0; cluster math handles wraparound, empty,
    // mismatched lengths, and mismatched topology counts; HostMetrics::sanitized clamps NaN/Inf;
    // StatsSnapshot serde remains backward-compatible when p_cpu_pct/e_cpu_pct are omitted.
    let (app_sat, _, _, used_sat) =
        owo_stats::compute_activity_monitor_ram_bytes(100, 500, 50, 25, 16_384);
    assert_eq!(app_sat, 0);
    assert_eq!(used_sat, 75 * 16_384);

    let wrap_prev = [[u32::MAX - 5, 0, 10, 0], [10, 0, u32::MAX - 5, 0]];
    let wrap_curr = [[4, 0, 10, 0], [10, 0, 4, 0]];
    let (wrap_all, wrap_p, wrap_e) =
        owo_stats::compute_cluster_cpu_pcts(Some(&wrap_prev), &wrap_curr, 1, 1);
    assert!((wrap_all - 50.0).abs() < 0.5);
    assert_eq!(wrap_e, Some(100.0));
    assert_eq!(wrap_p, Some(0.0));
    assert_eq!(
        owo_stats::compute_cluster_cpu_pcts(None, &[], 4, 4),
        (0.0, None, None)
    );
    let (mm_all, mm_p, mm_e) =
        owo_stats::compute_cluster_cpu_pcts(Some(&wrap_prev[..1]), &wrap_curr, 1, 1);
    assert!((mm_all - 50.0).abs() < 0.5);
    assert!(mm_p.is_some() && mm_e.is_some());
    let (_, bad_p, bad_e) = owo_stats::compute_cluster_cpu_pcts(Some(&wrap_prev), &wrap_curr, 2, 2);
    assert_eq!((bad_p, bad_e), (None, None));

    let dirty = HostMetrics {
        cpu_pct: f32::NAN,
        p_cpu_pct: Some(f32::INFINITY),
        e_cpu_pct: Some(-12.5),
        ram_pct: 180.0,
        ram_used_bytes: 10,
        ram_total_bytes: 20,
    }
    .sanitized();
    assert_eq!(dirty.cpu_pct, 0.0);
    assert_eq!(dirty.p_cpu_pct, Some(0.0));
    assert_eq!(dirty.e_cpu_pct, Some(0.0));
    assert_eq!(dirty.ram_pct, 100.0);

    let legacy_snap_json = json!({
        "sampled_at_mono_ms": 123,
        "cpu_pct": 11.0,
        "ram_pct": 44.0,
        "ram_used_bytes": 1024,
        "ram_total_bytes": 2048,
        "active_sessions": 0,
        "total_sessions": 0,
        "session_summary": "SESSIONS: 0 IDLE"
    });
    let legacy_snap: StatsSnapshot = serde_json::from_value(legacy_snap_json)?;
    assert_eq!(legacy_snap.p_cpu_pct, None);
    assert_eq!(legacy_snap.e_cpu_pct, None);

    // 3. Boring card renders P:0% E:100% cleanly within the strict < 2 KB COBS budget.
    let snap = StatsSnapshot::compose(
        1_000,
        HostMetrics {
            cpu_pct: overall,
            p_cpu_pct: p_pct,
            e_cpu_pct: e_pct,
            ram_pct: 52.0,
            ram_used_bytes: used,
            ram_total_bytes: 2_400 * 16_384,
        },
        UsageMetrics::default(),
        &SessionsSummary::default(),
    );
    let cmds = build_boring_card_draw_cmds(&snap);
    assert!(cmds
        .iter()
        .any(|c| matches!(c, DrawCmd::DrawText { text, .. } if text == "P:0% E:100%")));
    let packets = encode_draw_batch_cobs(&cmds)?;
    assert!(!packets.is_empty());
    assert!(packets
        .iter()
        .all(|p| p.len() < owo_hw_broker::MAX_COBS_PACKET_BYTES));

    // 4. Homogeneous single-perf-level VM fallback (`hw.nperflevels == 1`, `e_cores == 0` or `(0, 0)`):
    //    must cleanly omit P/E cluster split and format flat aggregate CPU%.
    let (vm_overall, vm_p, vm_e) =
        owo_stats::compute_cluster_cpu_pcts(Some(&prev[..4]), &curr[..4], 4, 0);
    assert!((vm_overall - 100.0).abs() < 0.5);
    assert_eq!((vm_p, vm_e), (None, None));
    assert_eq!(
        owo_stats::format_cpu_cluster_text(vm_overall, vm_p, vm_e),
        "100%"
    );

    // 5. On live macOS, `MacosMetricsSampler` populates P/E cluster percentages iff the host
    //    exposes >= 2 perf levels (both P and E logical CPUs > 0); single-perf-level VMs
    //    (e.g. Apple Virtualization.framework CI runners) cleanly report `None` and aggregate CPU%.
    #[cfg(target_os = "macos")]
    {
        let (host_p, host_e) = owo_stats::host_cluster_topology();
        let mut sampler = MacosMetricsSampler::new();
        let _ = sampler.sample()?;
        let s2 = sampler.sample()?;
        assert!((0.0..=100.0).contains(&s2.cpu_pct));
        if host_p > 0 && host_e > 0 {
            assert!(
                s2.p_cpu_pct.is_some(),
                "heterogeneous Apple Silicon host ({host_p}P+{host_e}E) must report P-core CPU%"
            );
            assert!(
                s2.e_cpu_pct.is_some(),
                "heterogeneous Apple Silicon host ({host_p}P+{host_e}E) must report E-core CPU%"
            );
        } else {
            assert_eq!(
                (s2.p_cpu_pct, s2.e_cpu_pct),
                (None, None),
                "homogeneous single-cluster host/VM must omit P/E split"
            );
        }
    }
    Ok(())
}

#[test]
fn ticket_596_stats_card_resolves_biome1_presets_and_custom_palette() -> Result<(), Box<dyn std::error::Error>> {
    let snap = StatsSnapshot::compose(
        2_000,
        HostMetrics {
            cpu_pct: 22.0,
            p_cpu_pct: Some(28.0),
            e_cpu_pct: Some(12.0),
            ram_pct: 48.0,
            ram_used_bytes: 16 * 1024 * 1024 * 1024,
            ram_total_bytes: 32 * 1024 * 1024 * 1024,
        },
        UsageMetrics::default(),
        &SessionsSummary::default(),
    );

    let slate = owo_stats::StatsCardPalette::resolve("minimal", Some("slate-dark"), None);
    let paper = owo_stats::StatsCardPalette::resolve("minimal", Some("paper-light"), None);
    let custom_val = json!({
        "bg": "#10141c",
        "surface": "#161c28",
        "chrome": "#1c2434",
        "text": "#f8fafc",
        "accent": "#10b981"
    });
    let custom = owo_stats::StatsCardPalette::resolve("minimal", Some("custom"), Some(&custom_val));
    assert_ne!(slate.bg, paper.bg);
    assert_eq!(custom.accent, owo_stats::rgb8_to_rgb565(0x10, 0xb9, 0x81));

    let frame = StatsCardFrame::from_snapshot_with_palette(7, snap, custom);
    assert!(frame.draw_commands.iter().any(|c| matches!(
        c,
        DrawCmd::DrawText { text, .. } if text == "OWO STATS | SYSTEM METRICS"
    )));
    assert!(frame.draw_commands.iter().all(|c| !matches!(
        c,
        DrawCmd::DrawText { text, .. } if text.contains("BORING")
    )));
    let packets = encode_draw_batch_cobs(&frame.draw_commands)?;
    assert!(!packets.is_empty());
    assert!(packets
        .iter()
        .all(|p| p.len() < owo_hw_broker::MAX_COBS_PACKET_BYTES));
    Ok(())
}
