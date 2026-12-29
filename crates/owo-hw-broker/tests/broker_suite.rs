use std::fs;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::{
    CaptureRequest, CaptureResult, ClientIdentity, Clock, CtlClient, DrawCmd, EventSubscribeParams,
    HelloParams, InjectBatchParams, InjectEvent, PeerRole, ServiceCallParams, StateGetParams,
    StreamFdKind, StreamOpenParams, StreamTransport, WakePipe, FEATURE_SCM_RIGHTS,
    MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_hw_broker::{
    build_ability_manifest, cobs_decode, cobs_encode, compute_asset_blake3, decode_pad_key_report,
    encode_asset_upload_packets, encode_audio_set_mute_cobs, encode_audio_stop_cobs,
    encode_draw_batch_cobs, encode_pad_heartbeat_report, encode_pad_key_report,
    encode_tone_packet_cobs, rgb8_to_rgb565, run_headless_self_capture, run_owod_service_loop,
    run_owod_service_loop_with_wake, run_sim_attach_client_loop,
    run_sim_attach_client_loop_with_wake, sha256_hex, AdapterMode, AssetUploadParams, AudioPolicy,
    DisplayFrameSource, DrawRequestParams, HwBroker, HwBrokerConfig, HwError,
    InMemoryDisplayFrameStream, LeaseAcquireParams, LeaseOwnerIdentity, LeaseReleaseParams,
    LeaseTier, PadActor, PadKey, PadTransport, RealUsbPadTransport, RealUsbTerminalTransport,
    SimRequestParams, SimWindowBridge, SimWindowLayout, TerminalActor, TerminalTransport,
    TonePacket, ToneRequestParams, VirtualPadTransport, VirtualTerminalTransport, BURN_IN_OFFSETS,
    DEFAULT_PSRAM_BUDGET_BYTES, DISPLAY_HEIGHT, DISPLAY_STREAM_PURPOSE, DISPLAY_WIDTH,
    EVENT_TOPIC_INPUT_KEY, HW_SERVICE_ID, MAX_COBS_PACKET_BYTES, MAX_OVERLAY_TTL_MS,
    MAX_SETTLE_QUEUE_PACKETS, OP_ASSET_BEGIN, OP_ASSET_CHUNK, OP_ASSET_COMMIT, OP_AUDIO_PLAY_CUE,
    OP_AUDIO_PLAY_TONE, OP_AUDIO_SET_MUTE, OP_AUDIO_SET_VOLUME, OP_AUDIO_STOP, OP_TONE,
    PAD_HEARTBEAT_INTERVAL_MS, PAD_HEARTBEAT_TIMEOUT_MS, RAW_HID_REPORT_LEN, RAW_HID_USAGE_PAGE,
    STATE_KEY_DISPLAY_ACTIVE, USB_SETTLE_DELAY_MS, USB_VID_OWO_PAD, USB_VID_OWO_TERMINAL,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Debug)]
struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    const fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, duration: Duration) {
        let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.now_ms.fetch_add(ms, Ordering::AcqRel);
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_tmp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!(
        "/tmp/owohw-{tag}-{}-{}-{seq}",
        std::process::id(),
        nanos % 10_000
    ));
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

struct DirCleanup(PathBuf);
impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 33 || bytes[..8] != SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((w, h))
}

#[test]
fn component_manifest_and_ability_manifest_satisfy_v2_contracts() -> TestResult {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
    let raw = fs::read_to_string(&manifest_path)?;
    let doc: Value = serde_json::from_str(&raw)?;
    let obj = doc
        .as_object()
        .ok_or("owo-component.json must be a JSON object")?;

    assert_eq!(obj.get("schema_version").and_then(Value::as_u64), Some(2));
    assert_eq!(obj.get("service_id").and_then(Value::as_str), Some("hw"));
    assert_eq!(obj.get("transport").and_then(Value::as_str), Some("owod"));
    assert!(!obj.contains_key("direct_socket_path"));
    assert!(!obj.contains_key("unix_path"));

    let bin_rel = obj
        .get("launch")
        .and_then(|l| l.get("bin_rel"))
        .and_then(Value::as_str)
        .ok_or("missing launch.bin_rel")?;
    assert!(!bin_rel.starts_with('/'));
    assert!(!bin_rel.contains(".."));
    assert_eq!(bin_rel, "libexec/owo-hw-broker");

    let abilities = build_ability_manifest();
    abilities.validate()?;
    assert!(abilities
        .surfaces
        .iter()
        .any(|s| s.surface == "hw" && s.supports_capture && s.supports_inject));
    for expected_cmd in [
        "hw.status",
        "hw.lease_acquire",
        "hw.lease_release",
        "hw.draw",
        "hw.asset_upload",
        "hw.tone",
        "hw.led",
        "hw.request_permission",
        "hw.inject",
        "hw.capture",
        "hw.sim",
    ] {
        assert!(
            abilities.commands.iter().any(|c| c.name == expected_cmd),
            "missing command {expected_cmd}"
        );
    }

    // Ratchet: service.register frame must stay below Darwin's 8,192 B AF_UNIX sendspace ceiling.
    let reg = owo_ctl::RegisterParams {
        service_id: HW_SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: 1,
        host_id: None,
        capabilities: vec![
            "commands".into(),
            "events.emit".into(),
            "state.publish".into(),
            "streams".into(),
        ],
        abilities,
        extra: Map::new(),
    };
    let reg_bytes = serde_json::to_vec(&reg)?;
    assert!(
        reg_bytes.len() < 8_192,
        "hw service.register payload ({} B) exceeds 8,192 B Darwin AF_UNIX sendspace ceiling",
        reg_bytes.len()
    );

    // Verify 100% buddy-blind and biome-blind source tree (zero buddy/biome imports or branches).
    let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in fs::read_dir(&src_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            assert!(
                !lower.contains("owo_buddyd")
                    && !lower.contains("owo-buddyd")
                    && !lower.contains("display.biome")
                    && !lower.contains("buddy.enabled")
                    && !lower.contains("pixel-biome")
                    && !lower.contains("clean-studio"),
                "domain-blindness violation in {}: {trimmed}",
                path.display()
            );
        }
    }
    Ok(())
}

#[test]
fn standalone_pad_operates_with_zero_terminals_and_tracks_heartbeat_fallback() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::with_transports(
        AdapterMode::HeadlessVirtual,
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
        Box::new(VirtualPadTransport::new("standalone-pad")),
        Box::new(RealUsbTerminalTransport::new()), // 0 Terminals attached!
        None,
        64 * 1024,
        false,
        1_000,
    )?;

    assert!(broker.pad().is_connected());
    assert!(!broker.terminal().is_connected());
    assert_eq!(USB_VID_OWO_PAD, 0x1209);
    assert_eq!(RAW_HID_USAGE_PAGE, 0xFF60);

    // Tick heartbeat on standalone Pad.
    let (_, _) = broker.tick(Duration::ZERO)?;
    assert_eq!(broker.pad().heartbeat_seq(), 1);
    assert!(!broker.pad().firmware_fallback_expected());
    assert!(!broker.pad().is_heartbeat_timed_out(1_000));

    // Inject k1 + k2 + k3 raw edges within <= 60 ms while 0 Terminals are connected.
    let inject = broker.inject(&InjectBatchParams {
        surface: Some("hw".into()),
        events: vec![
            InjectEvent::HardwareKey {
                key_id: "k1".into(),
                pressed: true,
            },
            InjectEvent::AdvanceMs { ms: 20 },
            InjectEvent::HardwareKey {
                key_id: "k2".into(),
                pressed: true,
            },
            InjectEvent::AdvanceMs { ms: 20 },
            InjectEvent::HardwareKey {
                key_id: "k3".into(),
                pressed: true,
            },
        ],
        extra: Map::new(),
    })?;
    assert_eq!(inject.events_emitted.len(), 3);
    let third = inject
        .events_emitted
        .last()
        .ok_or("expected 3rd key event")?;
    assert_eq!(third.key_id, "k3");
    assert!(third.pressed);
    assert_eq!(third.active_keys, vec!["k1", "k2", "k3"]);
    assert_eq!(third.chord, None, "broker must emit raw edges, not chords");

    // Verify firmware keyboard fallback detection when heartbeat stops for >= 1500 ms.
    let mut pad = PadActor::new(Box::new(VirtualPadTransport::new("pad-hb")));
    assert!(pad.tick_heartbeat(1_000)?);
    assert!(!pad.is_heartbeat_timed_out(1_000 + PAD_HEARTBEAT_INTERVAL_MS));
    assert!(pad.is_heartbeat_timed_out(1_000 + PAD_HEARTBEAT_TIMEOUT_MS));
    Ok(())
}

#[test]
fn terminal_enforces_250ms_usb_settle_cobs_under_2kb_and_psram_blit() -> TestResult {
    assert_eq!(USB_VID_OWO_TERMINAL, 0x303A);
    assert_eq!(USB_SETTLE_DELAY_MS, 250);

    let mut term = TerminalActor::new(
        Box::new(VirtualTerminalTransport::new("virtual-term")),
        10_000,
    );
    assert!(!term.is_settled(10_100));
    assert_eq!(term.settle_remaining_ms(10_100), 150);

    // Submit draw commands during 250 ms settle window -> deferred, 0 bytes sent prematurely.
    let cmds = vec![
        DrawCmd::Clear {
            color_rgb565: 0x001F,
        },
        DrawCmd::Present,
    ];
    let early = term.submit_draw_cmds(&cmds, 10_100)?;
    assert!(!early.settled);
    assert_eq!(early.packets_sent_now, 0);
    assert_eq!(early.packets_deferred_settling, 1);
    assert_eq!(term.packets_sent(), 0);

    // At t = 10_250 ms (exact 250 ms boundary), flush completes deterministically.
    assert!(term.is_settled(10_250));
    let flushed = term.flush_settled(10_250)?;
    assert_eq!(flushed, 1);
    assert_eq!(term.packets_sent(), 1);

    // Verify 60 fps pacing indicator when frames arrive faster than 16 ms.
    let fast = term.submit_draw_cmds(&cmds, 10_255)?;
    assert!(fast.frame_paced);
    let paced = term.submit_draw_cmds(&cmds, 10_280)?;
    assert!(!paced.frame_paced);

    // Verify BLAKE3 PSRAM upload + BlitAsset rendering into RGB565 framebuffer.
    let clock = Arc::new(ManualClock::new(0));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    let _ = broker.advance_ms(300);

    let red = rgb8_to_rgb565(255, 0, 0);
    let pixels = vec![red; 4 * 4];
    let expected_b3 = compute_asset_blake3(4, 4, &pixels);
    let up1 = broker.asset_upload(AssetUploadParams {
        width: 4,
        height: 4,
        pixels_rgb565: pixels.clone(),
    })?;
    assert_eq!(up1.asset_blake3, expected_b3);
    assert!(!up1.cache_hit);

    let up2 = broker.asset_upload(AssetUploadParams {
        width: 4,
        height: 4,
        pixels_rgb565: pixels,
    })?;
    assert!(up2.cache_hit);

    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 1,
        owner_id: "ambient-svc".into(),
        owner_pid: 4001,
        pidversion: 1,
        ttl_ms: 5_000,
        audio_policy: AudioPolicy::Allow,
    })?;

    let blit_cmds = vec![
        DrawCmd::Clear { color_rgb565: 0 },
        DrawCmd::BlitAsset {
            asset_blake3: expected_b3,
            x: 10,
            y: 12,
            src_x: None,
            src_y: None,
            width: None,
            height: None,
        },
        DrawCmd::Present,
    ];
    let pkts = encode_draw_batch_cobs(&blit_cmds)?;
    assert!(pkts.iter().all(|p| p.len() < MAX_COBS_PACKET_BYTES));

    let draw_out = broker.draw(&DrawRequestParams {
        lease_id: lease.lease_id,
        commands: blit_cmds,
    })?;
    assert!(draw_out.visible);
    assert_eq!(
        broker.leases().live_framebuffer().pixel_at(10, 12),
        Some(red)
    );
    assert_eq!(
        broker.leases().live_framebuffer().pixel_at(13, 15),
        Some(red)
    );
    assert_eq!(broker.leases().live_framebuffer().pixel_at(14, 15), Some(0));
    Ok(())
}

#[test]
fn four_tier_lease_priority_preemption_0rtt_shadow_resume_ttl_and_audio_mute() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    let _ = broker.advance_ms(300);

    // Tier 3 overlay MUST reject ttl_ms > 60_000 fail-closed.
    assert!(broker
        .lease_acquire(&LeaseAcquireParams {
            tier: 3,
            owner_id: "overlay-bad".into(),
            owner_pid: 3000,
            pidversion: 1,
            ttl_ms: MAX_OVERLAY_TTL_MS + 1,
            audio_policy: AudioPolicy::Mute,
        })
        .is_err());

    // Lower tiers MUST reject AudioPolicy::Mute fail-closed.
    assert!(broker
        .lease_acquire(&LeaseAcquireParams {
            tier: 2,
            owner_id: "interactive-bad".into(),
            owner_pid: 2000,
            pidversion: 1,
            ttl_ms: 10_000,
            audio_policy: AudioPolicy::Mute,
        })
        .is_err());

    let c0 = rgb8_to_rgb565(0, 0, 255); // Tier 0 blue
    let c1 = rgb8_to_rgb565(0, 255, 0); // Tier 1 green
    let c2 = rgb8_to_rgb565(255, 255, 0); // Tier 2 yellow
    let c3 = rgb8_to_rgb565(255, 0, 0); // Tier 3 red
    let c0_updated = rgb8_to_rgb565(0, 128, 255);

    // Acquire Tier 0 -> draw blue.
    let (l0, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 0,
        owner_id: "tier0".into(),
        owner_pid: 1000,
        pidversion: 1,
        ttl_ms: 120_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let d0 = broker.draw(&DrawRequestParams {
        lease_id: l0.lease_id.clone(),
        commands: vec![DrawCmd::Clear { color_rgb565: c0 }, DrawCmd::Present],
    })?;
    assert!(d0.visible);
    assert_eq!(broker.leases().live_framebuffer().pixel_at(5, 5), Some(c0));

    // Acquire Tier 1 -> preempts Tier 0 -> draw green.
    let (l1, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 1,
        owner_id: "tier1".into(),
        owner_pid: 1001,
        pidversion: 1,
        ttl_ms: 5_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let d1 = broker.draw(&DrawRequestParams {
        lease_id: l1.lease_id.clone(),
        commands: vec![DrawCmd::Clear { color_rgb565: c1 }, DrawCmd::Present],
    })?;
    assert!(d1.visible);
    assert_eq!(broker.leases().live_framebuffer().pixel_at(5, 5), Some(c1));

    // Tier 0 draws while preempted -> updates Tier 0 shadow buffer silently, visible stays Tier 1!
    let d0_bg = broker.draw(&DrawRequestParams {
        lease_id: l0.lease_id.clone(),
        commands: vec![
            DrawCmd::Clear {
                color_rgb565: c0_updated,
            },
            DrawCmd::Present,
        ],
    })?;
    assert!(!d0_bg.visible);
    assert_eq!(broker.leases().live_framebuffer().pixel_at(5, 5), Some(c1));

    // Acquire Tier 2 -> preempts Tier 1 -> draw yellow.
    let (l2, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 2,
        owner_id: "tier2".into(),
        owner_pid: 1002,
        pidversion: 1,
        ttl_ms: 10_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let _ = broker.draw(&DrawRequestParams {
        lease_id: l2.lease_id.clone(),
        commands: vec![DrawCmd::Clear { color_rgb565: c2 }, DrawCmd::Present],
    })?;
    assert_eq!(broker.leases().live_framebuffer().pixel_at(5, 5), Some(c2));

    // Acquire Tier 3 overlay with Mute -> preempts Tier 2 -> draw red.
    let (l3, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 3,
        owner_id: "tier3".into(),
        owner_pid: 1003,
        pidversion: 1,
        ttl_ms: 3_000,
        audio_policy: AudioPolicy::Mute,
    })?;
    assert!(broker.display_active_state().audio_muted);
    let _ = broker.draw(&DrawRequestParams {
        lease_id: l3.lease_id.clone(),
        commands: vec![DrawCmd::Clear { color_rgb565: c3 }, DrawCmd::Present],
    })?;
    assert_eq!(broker.leases().live_framebuffer().pixel_at(5, 5), Some(c3));

    // Release Tier 3 -> rejects wrong owner_id, then accepts matching owner_id -> 0-RTT resume!
    assert!(broker
        .lease_release(&LeaseReleaseParams {
            lease_id: l3.lease_id.clone(),
            owner_id: "intruder".into(),
        })
        .is_err());
    let tr3 = broker.lease_release(&LeaseReleaseParams {
        lease_id: l3.lease_id,
        owner_id: "tier3".into(),
    })?;
    assert!(tr3.shadow_resumed);
    assert_eq!(tr3.new_active_tier, Some(LeaseTier::Interactive));
    assert!(!broker.display_active_state().audio_muted);
    assert_eq!(broker.leases().live_framebuffer().pixel_at(5, 5), Some(c2));

    // Wrong `(pid, pidversion)` exit must NOT release Tier 2 (PID-reuse immunity!).
    let wrong_exit = broker.handle_owner_exit(LeaseOwnerIdentity::new(1002, 999))?;
    assert!(wrong_exit.released_lease_ids.is_empty());
    assert_eq!(broker.leases().active_tier(), Some(LeaseTier::Interactive));

    // Exact `(pid, pidversion)` exit releases Tier 2 -> 0-RTT shadow resume to Tier 1 (green)!
    let exact_exit = broker.handle_owner_exit(LeaseOwnerIdentity::new(1002, 1))?;
    assert!(exact_exit.shadow_resumed);
    assert_eq!(exact_exit.new_active_tier, Some(LeaseTier::Ambient));
    assert_eq!(broker.leases().live_framebuffer().pixel_at(5, 5), Some(c1));

    // Advance monotonic clock past Tier 1's 5000 ms TTL -> expires -> 0-RTT resume to Tier 0's updated shadow!
    let _ = broker.advance_ms(6_000);
    let (dirty, _) = broker.tick(Duration::ZERO)?;
    assert!(dirty);
    assert_eq!(broker.leases().active_tier(), Some(LeaseTier::Fallback));
    assert_eq!(
        broker.leases().live_framebuffer().pixel_at(5, 5),
        Some(c0_updated)
    );
    assert_eq!(broker.leases().shadow_resumes(), 3);
    Ok(())
}

#[test]
fn real_kqueue_evfilt_proc_auto_releases_lease_on_child_exit_with_0rtt_resume() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: true, // REAL macOS kqueue EVFILT_PROC!
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    let _ = broker.advance_ms(300);

    let self_pid = i32::try_from(std::process::id())?;
    let c0 = rgb8_to_rgb565(12, 200, 120);
    let c2 = rgb8_to_rgb565(240, 40, 40);

    let (l0, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 0,
        owner_id: "fallback-self".into(),
        owner_pid: self_pid,
        pidversion: 1,
        ttl_ms: 60_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let _ = broker.draw(&DrawRequestParams {
        lease_id: l0.lease_id,
        commands: vec![DrawCmd::Clear { color_rgb565: c0 }, DrawCmd::Present],
    })?;

    // Spawn a real short-lived child process and watch it via kqueue EVFILT_PROC.
    let mut child = Command::new("/bin/sleep").arg("0.15").spawn()?;
    let child_pid = i32::try_from(child.id())?;

    let (l2, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 2,
        owner_id: "child-interactive".into(),
        owner_pid: child_pid,
        pidversion: 77,
        ttl_ms: 30_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let _ = broker.draw(&DrawRequestParams {
        lease_id: l2.lease_id,
        commands: vec![DrawCmd::Clear { color_rgb565: c2 }, DrawCmd::Present],
    })?;
    assert_eq!(broker.leases().active_tier(), Some(LeaseTier::Interactive));
    assert_eq!(broker.leases().live_framebuffer().pixel_at(8, 8), Some(c2));

    let _ = child.wait()?;

    let mut resumed = false;
    for _ in 0..20 {
        let (dirty, _) = broker.tick(Duration::from_millis(50))?;
        if dirty && broker.leases().active_tier() == Some(LeaseTier::Fallback) {
            resumed = true;
            break;
        }
    }
    assert!(
        resumed,
        "kqueue EVFILT_PROC must auto-release child lease and resume Tier 0 in 0-RTT"
    );
    assert_eq!(broker.leases().live_framebuffer().pixel_at(8, 8), Some(c0));
    assert_eq!(broker.leases().shadow_resumes(), 1);
    Ok(())
}

#[test]
fn headless_capture_writes_atomic_0600_600x450_png_and_rejects_traversal_and_symlinks() -> TestResult
{
    let tmp = unique_tmp_dir("cap")?;
    let _cleanup = DirCleanup(tmp.clone());

    let cap = run_headless_self_capture(None, Some(tmp.clone()))?;
    assert_eq!(cap.width, DISPLAY_WIDTH);
    assert_eq!(cap.height, DISPLAY_HEIGHT);
    assert_eq!(cap.skin, "hardware-rgb565");
    assert_eq!(cap.display_mode, "hardware");
    assert!(cap.png_path.contains("/global/captures/"));

    let png_bytes = fs::read(&cap.png_path)?;
    assert_eq!(png_dimensions(&png_bytes), Some((600, 450)));
    assert_eq!(sha256_hex(&png_bytes), cap.sha256);

    let file_meta = fs::symlink_metadata(&cap.png_path)?;
    assert_eq!(file_meta.mode() & 0o777, 0o600);
    let dir_meta = fs::symlink_metadata(tmp.join("global/captures"))?;
    assert_eq!(dir_meta.mode() & 0o777, 0o700);

    let rects = cap.layout_rects.ok_or("expected layout_rects")?;
    assert!(rects.iter().any(|r| r.id == "hw.display"));
    assert!(rects.iter().any(|r| r.id == "hw.pad.k1"));
    assert!(rects.iter().any(|r| r.id == "hw.pad.k2"));
    assert!(rects.iter().any(|r| r.id == "hw.pad.k3"));

    // Verify every pad rect returned by `hw.capture` hits cleanly in `hw.inject` (single geometry truth).
    let clock = Arc::new(ManualClock::new(0));
    let mut broker = HwBroker::new(HwBrokerConfig::headless_virtual(tmp.clone()), clock)?;
    for pad_id in ["hw.pad.k1", "hw.pad.k2", "hw.pad.k3"] {
        let rect = rects
            .iter()
            .find(|r| r.id == pad_id)
            .ok_or("missing pad rect")?;
        let click = broker.inject(&InjectBatchParams {
            surface: Some("hw".into()),
            events: vec![InjectEvent::PointerClick {
                x: rect.x + rect.width * 0.5,
                y: rect.y + rect.height * 0.5,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            }],
            extra: Map::new(),
        })?;
        assert_eq!(click.events_emitted.len(), 2);
    }

    // Reject path traversal (`..`), `.` segment, non-.png path, symlink target, and symlink parent dir.
    assert!(broker
        .capture(&CaptureRequest {
            out_path: Some(format!("{}/not-a-png.txt", tmp.display())),
            ..CaptureRequest::default()
        })
        .is_err());

    assert!(broker
        .capture(&CaptureRequest {
            out_path: Some(format!("{}/../escape.png", tmp.display())),
            ..CaptureRequest::default()
        })
        .is_err());
    assert!(broker
        .capture(&CaptureRequest {
            out_path: Some(format!("{}/./dot.png", tmp.display())),
            ..CaptureRequest::default()
        })
        .is_err());

    let real_file = tmp.join("real.png");
    fs::write(&real_file, b"sentinel")?;
    let sym_dest = tmp.join("sym-dest.png");
    symlink(&real_file, &sym_dest)?;
    assert!(broker
        .capture(&CaptureRequest {
            out_path: Some(sym_dest.to_string_lossy().into_owned()),
            ..CaptureRequest::default()
        })
        .is_err());

    let real_dir = tmp.join("real-dir");
    fs::create_dir_all(&real_dir)?;
    let sym_dir = tmp.join("sym-dir");
    symlink(&real_dir, &sym_dir)?;
    assert!(broker
        .capture(&CaptureRequest {
            out_path: Some(sym_dir.join("out.png").to_string_lossy().into_owned()),
            ..CaptureRequest::default()
        })
        .is_err());
    Ok(())
}

#[test]
fn hw_draw_infinite_loop_guardrail_never_emits_input_events() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker.advance_ms(300);

    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 0,
        owner_id: "loop-guard".into(),
        owner_pid: 4242,
        pidversion: 1,
        ttl_ms: 10_000,
        audio_policy: AudioPolicy::Allow,
    })?;

    let mut draw_args = Map::new();
    draw_args.insert("lease_id".into(), Value::String(lease.lease_id));
    draw_args.insert(
        "commands".into(),
        json!([
            { "op": "clear", "color_rgb565": 1234 },
            { "op": "present" }
        ]),
    );
    let out = broker.dispatch_action("draw", &draw_args)?;
    assert!(
        out.emitted_input_events.is_empty(),
        "Infinite-Loop Guardrail #1: hw.draw must NEVER emit hw.input.* events"
    );
    Ok(())
}

#[test]
fn sim_window_layout_hit_tests_k1_k2_k3_and_bridge_is_headless_safe() -> TestResult {
    let layout = SimWindowLayout::canonical();
    assert_eq!(layout.display_rect.width, 600.0);
    assert_eq!(layout.display_rect.height, 450.0);
    assert_eq!(layout.hit_test_pad_key(50.0, 500.0), Some(PadKey::K1));
    assert_eq!(layout.hit_test_pad_key(300.0, 500.0), Some(PadKey::K2));
    assert_eq!(layout.hit_test_pad_key(500.0, 500.0), Some(PadKey::K3));
    assert_eq!(layout.hit_test_pad_key(100.0, 100.0), None);

    let bridge = Arc::new(SimWindowBridge::new());
    bridge.push_key_click(PadKey::K2);
    let actions = bridge.drain_key_actions();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].key, PadKey::K2);
    assert!(actions[0].pressed);
    assert!(!actions[1].pressed);
    Ok(())
}

#[test]
fn sim_disconnect_clears_held_keys_and_discards_pending_input() -> TestResult {
    let tmp = unique_tmp_dir("sim-disconnect")?;
    let _cleanup = DirCleanup(tmp.clone());
    let bridge = Arc::new(SimWindowBridge::new());
    assert!(bridge.push_key_event(PadKey::K1, true));
    assert!(run_sim_attach_client_loop(
        &tmp.join("missing.sock"),
        Arc::clone(&bridge),
        Arc::new(AtomicBool::new(false)),
    )
    .is_err());
    assert!(!bridge.is_available());
    assert_eq!(bridge.pressed_mask(), 0);
    bridge.push_key_click(PadKey::K2);
    assert!(bridge.drain_key_actions().is_empty());
    Ok(())
}

#[test]
fn end_to_end_live_owod_service_register_state_events_draw_capture_and_sim() -> TestResult {
    let tmp = unique_tmp_dir("e2e")?;
    let _cleanup = DirCleanup(tmp.clone());

    let sock_path = tmp.join("owod.sock");
    let hub_cfg = HubConfig::in_dir(&tmp);
    let hub = MicrokernelHub::open(hub_cfg)?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(ManualClock::new(10_000));
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    let _ = broker_inner.advance_ms(300);

    let broker_arc = Arc::new(Mutex::new(broker_inner));
    let shutdown = Arc::new(AtomicBool::new(false));

    let svc_sock = sock_path.clone();
    let svc_broker = Arc::clone(&broker_arc);
    let svc_shutdown = Arc::clone(&shutdown);
    let svc_thread = thread::spawn(move || {
        let _ = run_owod_service_loop(&svc_sock, svc_broker, svc_shutdown);
    });

    // Connect an independent control-plane client to `owod.sock`.
    let mut client = CtlClient::connect(&sock_path, Duration::from_secs(5))?;
    let pid = std::process::id().max(1);
    let hello_res = client.handshake(&HelloParams {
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
            instance_id: format!("test-cli-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    let hub_epoch = hello_res.hub_epoch;

    // Wait until `hw` registers on `owod`.
    let mut discovered_hw = false;
    for _ in 0..40 {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String(HW_SERVICE_ID.to_owned()));
        let res = client.call("service.discover", params)?;
        if res
            .get("products")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|p| {
                    p.get("service_id").and_then(Value::as_str) == Some("hw")
                        && p.get("online").and_then(Value::as_bool) == Some(true)
                })
            })
        {
            discovered_hw = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(discovered_hw, "hw service must register online on owod");

    // Verify `hw.display_active` is published in `StateTable` (asleep until leased/woken).
    let state_params: Map<String, Value> =
        serde_json::from_value(serde_json::to_value(StateGetParams {
            service_id: Some("hw".into()),
            key: Some(STATE_KEY_DISPLAY_ACTIVE.into()),
            host_id: None,
        })?)?;
    let mut published_entries = None;
    for _ in 0..40 {
        let state_res = client.call("state.get", state_params.clone())?;
        if let Some(found) = state_res.get("entries").and_then(Value::as_array) {
            if found.len() == 1 {
                published_entries = Some(found.clone());
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let entries =
        published_entries.ok_or("hw.display_active must be published after hw registers")?;
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]
            .get("payload")
            .and_then(|p| p.get("active"))
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        entries[0]
            .get("payload")
            .and_then(|p| p.get("terminal_connected"))
            .and_then(Value::as_bool),
        Some(true)
    );

    // Attach a live `--sim-attach` client over `DisplayFrameStream` (`stream.open` `shm`).
    let attach_bridge = Arc::new(SimWindowBridge::new_client());
    assert!(!attach_bridge.is_available());
    assert!(!attach_bridge.push_key_event(PadKey::K1, true));
    assert!(attach_bridge.drain_key_actions().is_empty());
    let attach_shutdown = Arc::new(AtomicBool::new(false));
    let attach_sock = sock_path.clone();
    let attach_b = Arc::clone(&attach_bridge);
    let attach_s = Arc::clone(&attach_shutdown);
    let attach_thread =
        thread::spawn(move || run_sim_attach_client_loop(&attach_sock, attach_b, attach_s));
    for _ in 0..80 {
        let count = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count();
        if attach_bridge.is_available() && count == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(attach_bridge.is_available());
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count(),
        1
    );

    // Subscribe to `hw.input.key` on `owod` EventBus.
    let sub_params: Map<String, Value> =
        serde_json::from_value(serde_json::to_value(EventSubscribeParams {
            topics: vec![EVENT_TOPIC_INPUT_KEY.to_owned()],
            hub_epoch: None,
            since_seq: None,
            extra: Map::new(),
        })?)?;
    let _ = client.call("events.subscribe", sub_params)?;

    // Helper for invoking `service.call("hw", action, args)`.
    let call_hw = |cli: &mut CtlClient<std::os::unix::net::UnixStream>,
                   action: &str,
                   arguments: Map<String, Value>|
     -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        let sc = ServiceCallParams {
            service_id: "hw".into(),
            action: action.to_owned(),
            arguments,
            timeout_ms: Some(5_000),
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        };
        let map: Map<String, Value> = serde_json::from_value(serde_json::to_value(&sc)?)?;
        Ok(cli.call("service.call", map)?)
    };

    // 1. Acquire lease via `owod` `service.call("hw", "lease_acquire")`.
    let mut acq_args = Map::new();
    acq_args.insert("tier".into(), json!(0));
    acq_args.insert("owner_id".into(), json!("e2e-caller"));
    acq_args.insert("owner_pid".into(), json!(pid));
    acq_args.insert("pidversion".into(), json!(1));
    acq_args.insert("ttl_ms".into(), json!(30_000));
    let acq_res = call_hw(&mut client, "lease_acquire", acq_args)?;
    let lease_id = acq_res
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or("missing lease_id")?
        .to_owned();

    // 2. Draw via `service.call("hw", "draw")` and verify live SHM viewer frame_seq advances!
    let seq_before = attach_bridge.frame_seq();
    let teal = rgb8_to_rgb565(45, 212, 191);
    let mut draw_args = Map::new();
    draw_args.insert("lease_id".into(), json!(lease_id));
    draw_args.insert(
        "commands".into(),
        json!([
            { "op": "clear", "color_rgb565": teal },
            { "op": "draw_text", "x": 20, "y": 20, "text": "LIVE SIM OK", "color_rgb565": 65535, "scale": 2 },
            { "op": "present" }
        ]),
    );
    let draw_res = call_hw(&mut client, "draw", draw_args)?;
    assert_eq!(draw_res.get("visible").and_then(Value::as_bool), Some(true));
    let expected_teal = owo_hw_broker::rgb565_to_rgba8(teal);
    let mut attach_frame_synced = false;
    for _ in 0..40 {
        if attach_bridge.frame_seq() > seq_before
            && attach_bridge
                .snapshot_rgba()
                .is_some_and(|rgba| rgba[0..4] == expected_teal)
        {
            attach_frame_synced = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        attach_frame_synced,
        "DisplayFrameStream SHM viewer must receive live teal framebuffer after hw.draw"
    );

    // Verify `hw.display_active` updated to active=true on `owod` StateTable.
    let active_state_params: Map<String, Value> =
        serde_json::from_value(serde_json::to_value(StateGetParams {
            service_id: Some("hw".into()),
            key: Some(STATE_KEY_DISPLAY_ACTIVE.into()),
            host_id: None,
        })?)?;
    let active_state = client.call("state.get", active_state_params)?;
    let active_entries = active_state
        .get("entries")
        .and_then(Value::as_array)
        .ok_or("expected active state entries")?;
    assert_eq!(
        active_entries[0]
            .get("payload")
            .and_then(|p| p.get("active"))
            .and_then(Value::as_bool),
        Some(true)
    );

    // Verify Infinite-Loop Guardrail #1 on live `owod`: zero `hw.input.key` events emitted by `hw.draw`!
    let replay_check_params: Map<String, Value> =
        serde_json::from_value(serde_json::to_value(EventSubscribeParams {
            topics: vec![EVENT_TOPIC_INPUT_KEY.to_owned()],
            hub_epoch,
            since_seq: Some(1),
            extra: Map::new(),
        })?)?;
    let replay_before_input = client.call("events.subscribe", replay_check_params)?;
    let events_after_draw = replay_before_input
        .get("replayed_events")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    assert_eq!(
        events_after_draw, 0,
        "hw.draw must NEVER emit hw.input.key onto owod EventBus"
    );
    let seq_before_input = replay_before_input
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or("expected seq from events.subscribe")?;

    // 3. Capture 600x450 PNG over `owod` `service.call("hw", "capture")`.
    let mut cap_args = Map::new();
    cap_args.insert("surface".into(), json!("hw"));
    cap_args.insert("include_layout_rects".into(), json!(true));
    let cap_map = call_hw(&mut client, "capture", cap_args)?;
    let cap: CaptureResult = serde_json::from_value(Value::Object(cap_map))?;
    cap.validate()?;
    assert_eq!(cap.width, 600);
    assert_eq!(cap.height, 450);
    assert!(PathBuf::from(&cap.png_path).exists());

    // 4. Inject k1..k3 press via `service.call("hw", "inject")` -> returns emitted events.
    let mut inj_args = Map::new();
    inj_args.insert("surface".into(), json!("hw"));
    inj_args.insert(
        "events".into(),
        json!([
            { "kind": "hardware_key", "key_id": "k1", "pressed": true },
            { "kind": "hardware_key", "key_id": "k1", "pressed": false }
        ]),
    );
    let inj_res = call_hw(&mut client, "inject", inj_args)?;
    let inj_events = inj_res
        .get("events_emitted")
        .and_then(Value::as_array)
        .ok_or("expected events_emitted")?;
    assert_eq!(inj_events.len(), 2);

    // 5. Simulate human clicking `K3` in the live `--sim-attach` simulator window and verify
    //    `run_sim_attach_client_loop` forwards it through `owod` `service.call("hw", "inject")`.
    let count_before_click = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .pad()
        .events_emitted();
    attach_bridge.push_key_click(PadKey::K3);
    let mut clicked_processed = false;
    for _ in 0..40 {
        let count_now = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .pad()
            .events_emitted();
        if count_now >= count_before_click + 2 {
            clicked_processed = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        clicked_processed,
        "--sim-attach K3 click must be processed and emitted through owod"
    );

    // Verify all 4 `hw.input.key` events (k1 down/up + K3 down/up) arrived on `owod`'s live EventBus!
    let mut observed_bus_events = 0usize;
    for _ in 0..20 {
        let replay_params: Map<String, Value> =
            serde_json::from_value(serde_json::to_value(EventSubscribeParams {
                topics: vec![EVENT_TOPIC_INPUT_KEY.to_owned()],
                hub_epoch,
                since_seq: Some(seq_before_input),
                extra: Map::new(),
            })?)?;
        let replay_res = client.call("events.subscribe", replay_params)?;
        observed_bus_events = replay_res
            .get("replayed_events")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if observed_bus_events >= 4 {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        observed_bus_events >= 4,
        "expected >= 4 hw.input.key events replayed from live owod EventBus, observed {observed_bus_events}"
    );

    // 6. Verify `hw.tone` and `hw.led` RPCs succeed end-to-end through `owod` `service.call`.
    let mut tone_args = Map::new();
    tone_args.insert("freq_hz".into(), json!(880));
    tone_args.insert("duration_ms".into(), json!(120));
    tone_args.insert("duty".into(), json!(50));
    tone_args.insert("volume".into(), json!(80));
    let tone_res = call_hw(&mut client, "tone", tone_args)?;
    assert_eq!(tone_res.get("freq_hz").and_then(Value::as_u64), Some(880));
    assert_eq!(tone_res.get("muted").and_then(Value::as_bool), Some(false));

    let mut led_args = Map::new();
    led_args.insert("index".into(), json!(1));
    led_args.insert("rgb8".into(), json!([0, 212, 170]));
    led_args.insert("brightness".into(), json!(200));
    led_args.insert("mode".into(), json!("pulse"));
    let led_res = call_hw(&mut client, "led", led_args)?;
    assert_eq!(led_res.get("mask").and_then(Value::as_u64), Some(2));
    assert_eq!(
        led_res.get("dispatched").and_then(Value::as_bool),
        Some(true)
    );

    // 7. Verify `owo hw sim` RPC (`service.call("hw", "sim")`) reports active simulator metadata
    //    derived from the live `DisplayFrameStream` viewer and K2 clicks forward cleanly!
    let sim_res = call_hw(&mut client, "sim", Map::new())?;
    assert_eq!(
        sim_res.get("sim_window_active").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        sim_res.get("launched").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        sim_res.get("adapter_mode").and_then(Value::as_str),
        Some("headless_virtual")
    );

    let count_before_attach = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .pad()
        .events_emitted();
    attach_bridge.push_key_click(PadKey::K2);
    let mut attach_delivered = false;
    for _ in 0..40 {
        let count_now = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .pad()
            .events_emitted();
        if count_now >= count_before_attach + 2 {
            attach_delivered = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    attach_shutdown.store(true, Ordering::Release);
    attach_bridge.request_shutdown();
    attach_thread
        .join()
        .map_err(|_| "attach worker failed")??;
    assert!(!attach_bridge.is_available());
    assert!(!attach_bridge.push_key_event(PadKey::K3, true));
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .pad()
            .events_emitted(),
        count_before_attach + 2,
        "one press and one release, with no replay of offline keys"
    );
    for _ in 0..40 {
        if broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count()
            == 0
        {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count(),
        0,
        "stream.close on sim-attach exit must detach viewer slot"
    );

    // AtomicBool-only stop must unblock sim-attach wait without request_shutdown.
    let stop_only = Arc::new(AtomicBool::new(false));
    let stop_bridge = Arc::new(SimWindowBridge::new_client());
    let stop_sock = sock_path.clone();
    let stop_b = Arc::clone(&stop_bridge);
    let stop_s = Arc::clone(&stop_only);
    let stop_thread = thread::spawn(move || run_sim_attach_client_loop(&stop_sock, stop_b, stop_s));
    let attach_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !stop_bridge.is_available() && std::time::Instant::now() < attach_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(stop_bridge.is_available());
    stop_only.store(true, Ordering::Release);
    let join_deadline = std::time::Instant::now() + Duration::from_secs(1);
    while !stop_thread.is_finished() && std::time::Instant::now() < join_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        stop_thread.is_finished(),
        "sim-attach must observe AtomicBool shutdown without request_shutdown"
    );
    stop_thread
        .join()
        .map_err(|_| "atomic stop worker failed")?
        .map_err(|err| format!("atomic stop loop failed: {err}"))?;

    assert!(
        attach_delivered,
        "--sim-attach client must forward K2 clicks through owod without Conflict"
    );
    let synced_rgba = attach_bridge
        .snapshot_rgba()
        .ok_or("expected synced RGBA frame in attach_bridge")?;
    assert_eq!(
        &synced_rgba[0..4],
        &expected_teal,
        "--sim-attach synced pixel (0,0) must match the live teal framebuffer"
    );

    shutdown.store(true, Ordering::Release);
    drop(client);
    let _ = svc_thread.join();
    server.stop();
    Ok(())
}

#[test]
fn atomic_draw_rollback_and_incremental_shadow_resume_preserve_consistency() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker.advance_ms(300);

    let bg = rgb8_to_rgb565(10, 20, 30);
    let fg = rgb8_to_rgb565(250, 250, 250);
    let (l0, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 0,
        owner_id: "t0".into(),
        owner_pid: 5000,
        pidversion: 1,
        ttl_ms: 30_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    // Call 1: Clear + FillRect.
    let _ = broker.draw(&DrawRequestParams {
        lease_id: l0.lease_id.clone(),
        commands: vec![
            DrawCmd::Clear { color_rgb565: bg },
            DrawCmd::FillRect {
                x: 10,
                y: 10,
                width: 20,
                height: 20,
                color_rgb565: fg,
            },
            DrawCmd::Present,
        ],
    })?;
    // Call 2: Incremental DrawText without Clear.
    let _ = broker.draw(&DrawRequestParams {
        lease_id: l0.lease_id.clone(),
        commands: vec![
            DrawCmd::DrawText {
                x: 40,
                y: 10,
                text: "OK".into(),
                color_rgb565: fg,
                scale: Some(1),
            },
            DrawCmd::Present,
        ],
    })?;

    // Failing mid-batch BlitAsset must NOT mutate framebuffer (Clear(0) rolled back atomically!).
    let bad_draw = broker.draw(&DrawRequestParams {
        lease_id: l0.lease_id.clone(),
        commands: vec![
            DrawCmd::Clear { color_rgb565: 0 },
            DrawCmd::BlitAsset {
                asset_blake3: "a".repeat(64),
                x: 0,
                y: 0,
                src_x: None,
                src_y: None,
                width: None,
                height: None,
            },
        ],
    });
    assert!(bad_draw.is_err());
    assert_eq!(
        broker.leases().live_framebuffer().pixel_at(15, 15),
        Some(fg)
    );

    // Preempt with Tier 3, then release Tier 3 -> resume_cmds MUST replay BOTH Clear+FillRect AND DrawText!
    let (l3, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 3,
        owner_id: "t3".into(),
        owner_pid: 5003,
        pidversion: 1,
        ttl_ms: 5_000,
        audio_policy: AudioPolicy::Mute,
    })?;
    let tr = broker.lease_release(&LeaseReleaseParams {
        lease_id: l3.lease_id,
        owner_id: "t3".into(),
    })?;
    assert!(tr.shadow_resumed);
    assert!(
        tr.resume_cmds
            .iter()
            .any(|c| matches!(c, DrawCmd::Clear { .. })),
        "incremental shadow resume must retain Clear"
    );
    assert!(
        tr.resume_cmds
            .iter()
            .any(|c| matches!(c, DrawCmd::DrawText { .. })),
        "incremental shadow resume must retain incremental DrawText"
    );
    Ok(())
}

#[test]
fn cli_binary_version_and_headless_capture_work_without_hardware() -> TestResult {
    let tmp = unique_tmp_dir("cli-bin")?;
    let _cleanup = DirCleanup(tmp.clone());
    let bin = env!("CARGO_BIN_EXE_owo-hw-broker");

    let ver = Command::new(bin).arg("--version").output()?;
    assert!(ver.status.success());
    let ver_str = String::from_utf8(ver.stdout)?;
    assert!(ver_str.contains("0x1209"));
    assert!(ver_str.contains("0x303A"));
    assert!(ver_str.contains("settle=250ms"));

    let out_png = tmp.join("cli-shot.png");
    let cap = Command::new(bin)
        .arg("--owo-home")
        .arg(&tmp)
        .arg("--headless-capture")
        .arg(&out_png)
        .output()?;
    assert!(cap.status.success());
    let parsed: CaptureResult = serde_json::from_slice(&cap.stdout)?;
    parsed.validate()?;
    assert_eq!(parsed.width, 600);
    assert_eq!(parsed.height, 450);
    assert_eq!(PathBuf::from(&parsed.png_path), out_png);
    let bytes = fs::read(&out_png)?;
    assert_eq!(png_dimensions(&bytes), Some((600, 450)));
    assert_eq!(fs::symlink_metadata(&out_png)?.mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn inject_pointer_click_and_burn_in_shift_work_deterministically() -> TestResult {
    let clock = Arc::new(ManualClock::new(0));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;

    let out = broker.inject(&InjectBatchParams {
        surface: Some("hw".into()),
        events: vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("hw.pad.k1".into()),
                meta: false,
            },
            InjectEvent::PointerClick {
                x: 300.0,
                y: 500.0,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            InjectEvent::KeyTap {
                key: "k3".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    let keys: Vec<&str> = out
        .events_emitted
        .iter()
        .map(|e| e.key_id.as_str())
        .collect();
    assert_eq!(keys, vec!["k1", "k1", "k2", "k2", "k3", "k3"]);

    let mut fb = owo_hw_broker::Rgb565Framebuffer::default();
    fb.set_pixel(10, 10, rgb8_to_rgb565(255, 255, 255));
    fb.update_burn_in_shift(120_000); // step 2 -> (+2, 0)
    assert_eq!(fb.burn_in_offset(), (2, 0));
    let rgba = fb.to_rgba8();
    let shifted_idx = (10 * 600 + 12) * 4;
    assert_eq!(&rgba[shifted_idx..shifted_idx + 4], &[255, 255, 255, 255]);
    Ok(())
}

#[test]
fn headless_virtual_starts_asleep_with_display_stream_and_wakes_on_action_or_key() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: false,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    let initial = broker.display_active_state();
    assert!(!initial.active, "HeadlessVirtual must stay asleep until woken or leased");
    assert!(!initial.terminal_connected);

    // Passive DisplayFrameStream attachment reflects simulator display connectivity without
    // mutating action-controlled `display_awake` (`CHARTER.md` §3 Actions-Only Mutation).
    let mut mem_stream = InMemoryDisplayFrameStream::new();
    broker.attach_display_stream(1, mem_stream.sink())?;
    let attached_state = broker.display_active_state();
    assert!(
        !attached_state.active,
        "passive DisplayFrameStream attach must not mutate hw.display_active.active"
    );
    assert!(attached_state.terminal_connected);
    assert_eq!(broker.status().display_active, attached_state);
    assert!(broker.sim_status_or_launch(false)?.sim_window_active);
    let initial_frame = mem_stream
        .read_latest()?
        .ok_or("expected initial standby HUD frame on attach")?;
    assert!(initial_frame.standby_hud);

    let wake_out = broker.dispatch_action("wake", &Map::new())?;
    assert!(wake_out.state_dirty);
    assert!(broker.display_active_state().active);

    let sleep_out = broker.dispatch_action("sleep", &Map::new())?;
    assert!(sleep_out.state_dirty);
    assert!(!broker.display_active_state().active);

    // Pad key press wakes display automatically.
    let _ = broker.inject(&InjectBatchParams {
        surface: Some("hw".into()),
        events: vec![InjectEvent::HardwareKey {
            key_id: "k1".into(),
            pressed: true,
        }],
        extra: Map::new(),
    })?;
    assert!(
        broker.display_active_state().active,
        "pad key press must auto-wake display_active"
    );

    assert!(broker.detach_display_stream(1));
    assert!(!broker.display_active_state().terminal_connected);
    assert!(!broker.sim_status_or_launch(false)?.sim_window_active);
    Ok(())
}

#[test]
fn sim_window_bridge_true_press_hold_chord_and_atomic_snapshot() -> TestResult {
    let bridge = Arc::new(SimWindowBridge::new());
    let (seq0, rgba0) = bridge
        .snapshot_with_seq()
        .ok_or("expected initial snapshot_with_seq")?;
    assert_eq!(seq0, bridge.frame_seq());
    assert_eq!(
        rgba0.len(),
        (DISPLAY_WIDTH as usize) * (DISPLAY_HEIGHT as usize) * 4
    );
    // Standby HUD must not be a flat dead-black rectangle.
    let first_px = [rgba0[0], rgba0[1], rgba0[2], rgba0[3]];
    assert!(
        rgba0.as_chunks::<4>().0.iter().any(|&px| px != first_px),
        "initial SimWindowBridge standby HUD must draw visible UI pixels"
    );

    assert_eq!(
        owo_hw_broker::sim_window::map_sim_key_char("1"),
        Some(PadKey::K1)
    );
    assert_eq!(
        owo_hw_broker::sim_window::map_sim_key_char("2"),
        Some(PadKey::K2)
    );
    assert_eq!(
        owo_hw_broker::sim_window::map_sim_key_char("3"),
        Some(PadKey::K3)
    );
    assert_eq!(owo_hw_broker::sim_window::map_sim_key_char("x"), None);

    // True press/hold timing with key-repeat deduplication routed through `hw.inject`
    // (the exact production delivery path used by `--sim-attach`).
    let clock = Arc::new(ManualClock::new(5_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;

    let drain_into_inject =
        |b: &mut HwBroker, br: &SimWindowBridge| -> Result<Vec<owo_hw_broker::PadKeyEvent>, HwError> {
            let events = br
                .drain_key_actions()
                .into_iter()
                .map(|a| InjectEvent::HardwareKey {
                    key_id: a.key.as_str().to_owned(),
                    pressed: a.pressed,
                })
                .collect();
            let out = b.inject(&InjectBatchParams {
                surface: Some("hw".into()),
                events,
                extra: Map::new(),
            })?;
            Ok(out.events_emitted)
        };

    assert!(bridge.push_key_event(PadKey::K2, true));
    assert!(
        !bridge.push_key_event(PadKey::K2, true),
        "duplicate press while already held must be deduplicated"
    );
    assert_eq!(bridge.pressed_mask(), PadKey::K2.bit());
    let down_events = drain_into_inject(&mut broker, &bridge)?;
    assert_eq!(down_events.len(), 1);
    assert_eq!(down_events[0].key_id, "k2");
    assert!(down_events[0].pressed);
    let down_ts = down_events[0].timestamp_ms;

    // Hold for 650 ms (>= 600 ms hold threshold), then release.
    let _ = broker.advance_ms(650);
    assert!(bridge.push_key_event(PadKey::K2, false));
    assert!(
        !bridge.push_key_event(PadKey::K2, false),
        "duplicate release must be deduplicated"
    );
    assert_eq!(bridge.pressed_mask(), 0);
    let up_events = drain_into_inject(&mut broker, &bridge)?;
    assert_eq!(up_events.len(), 1);
    assert_eq!(up_events[0].key_id, "k2");
    assert!(!up_events[0].pressed);
    assert_eq!(
        up_events[0].timestamp_ms.saturating_sub(down_ts),
        650,
        "hold duration between press and release must be preserved"
    );

    // Three raw key-down edges within <= 60 ms; GestureEngine classifies the chord.
    assert!(bridge.push_key_event(PadKey::K1, true));
    let _ = drain_into_inject(&mut broker, &bridge)?;
    let _ = broker.advance_ms(20);
    assert!(bridge.push_key_event(PadKey::K2, true));
    let _ = drain_into_inject(&mut broker, &bridge)?;
    let _ = broker.advance_ms(20);
    assert!(bridge.push_key_event(PadKey::K3, true));
    assert_eq!(
        bridge.pressed_mask(),
        PadKey::K1.bit() | PadKey::K2.bit() | PadKey::K3.bit()
    );
    let chord_events = drain_into_inject(&mut broker, &bridge)?;
    assert_eq!(chord_events.len(), 1);
    assert_eq!(chord_events[0].key_id, "k3");
    assert_eq!(chord_events[0].active_keys, vec!["k1", "k2", "k3"]);
    assert_eq!(
        chord_events[0].chord, None,
        "broker must emit raw edges, not chords"
    );
    Ok(())
}

#[test]
fn display_active_semantic_dedup_suppresses_frame_seq_spam() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker.advance_ms(300);

    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 1,
        owner_id: "dedup-owner".into(),
        owner_pid: 9001,
        pidversion: 1,
        ttl_ms: 30_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let state_before = broker.display_active_state();
    for step in 0..5u16 {
        let _ = broker.draw(&DrawRequestParams {
            lease_id: lease.lease_id.clone(),
            commands: vec![
                DrawCmd::Clear {
                    color_rgb565: step.saturating_mul(100),
                },
                DrawCmd::Present,
            ],
        })?;
    }
    let state_after = broker.display_active_state();
    assert!(state_after.frame_seq >= state_before.frame_seq + 5);
    assert!(
        state_before.semantic_eq(&state_after),
        "frame_seq increments alone must NOT break DisplayActiveState::semantic_eq"
    );
    assert_ne!(
        state_before, state_after,
        "full struct equality still sees frame_seq advance"
    );

    let _ = broker.lease_release(&LeaseReleaseParams {
        lease_id: lease.lease_id,
        owner_id: "dedup-owner".into(),
    })?;
    let state_released = broker.display_active_state();
    assert!(
        !state_after.semantic_eq(&state_released),
        "lease release must trigger semantic change"
    );
    Ok(())
}

#[test]
fn sim_request_params_defaults_launch_true_and_accepts_explicit_false() -> TestResult {
    let default_val = SimRequestParams::default();
    assert!(
        default_val.launch,
        "SimRequestParams::default().launch must be true"
    );

    let from_empty: SimRequestParams = serde_json::from_value(json!({}))?;
    assert!(
        from_empty.launch,
        "deserializing {{}} into SimRequestParams must default launch=true"
    );

    let explicit_false: SimRequestParams = serde_json::from_value(json!({ "launch": false }))?;
    assert!(
        !explicit_false.launch,
        "explicit launch=false must deserialize as false"
    );

    let explicit_true: SimRequestParams = serde_json::from_value(json!({ "launch": true }))?;
    assert!(explicit_true.launch);

    let manifest = build_ability_manifest();
    let sim_cmd = manifest
        .commands
        .iter()
        .find(|c| c.name == "hw.sim")
        .ok_or("missing hw.sim command in ability manifest")?;
    assert!(
        sim_cmd.description.contains("launch=true")
            || sim_cmd.description.contains("--launch=false"),
        "hw.sim manifest description should document default launch=true / --launch=false: {}",
        sim_cmd.description
    );
    Ok(())
}

#[test]
fn hw_sim_dispatch_defaults_launch_true_without_duplicating_active_display_stream() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    let stream = InMemoryDisplayFrameStream::new();
    broker.attach_display_stream(1, stream.sink())?;

    // Empty `{}` defaults launch=true, yet must NOT spawn a duplicate child when a live
    // DisplayFrameStream viewer is attached.
    let sim_out = broker.dispatch_action("sim", &Map::new())?;
    assert_eq!(
        sim_out
            .result
            .get("sim_window_active")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        sim_out.result.get("launched").and_then(Value::as_bool),
        Some(false)
    );
    assert!(sim_out.result.get("launched_pid").is_none());

    // Detach viewer -> status-only query via `{"launch": false}` reports inactive and spawns nothing.
    assert!(broker.detach_display_stream(1));
    let mut no_launch = Map::new();
    no_launch.insert("launch".into(), Value::Bool(false));
    let status_only = broker.dispatch_action("sim", &no_launch)?;
    assert_eq!(
        status_only
            .result
            .get("sim_window_active")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        status_only.result.get("launched").and_then(Value::as_bool),
        Some(false)
    );
    assert!(status_only.result.get("launched_pid").is_none());
    Ok(())
}

#[test]
fn real_usb_pad_transport_degrades_safely_offline_and_normalizes_hid_reports() -> TestResult {
    let mut transport = RealUsbPadTransport::new();
    assert_eq!(transport.adapter_name(), "real-usb-hid-0xff60");
    assert!(
        !transport.is_connected(),
        "RealUsbPadTransport must stay safely offline when no VID 0x1209/0xFF60 pad is attached"
    );
    assert_eq!(transport.read_report()?, None);
    let hb = encode_pad_heartbeat_report(1, PAD_HEARTBEAT_INTERVAL_MS as u16);
    assert!(
        matches!(
            transport.write_heartbeat(&hb),
            Err(HwError::DeviceOffline(_))
        ),
        "write_heartbeat must return DeviceOffline when no physical pad is attached"
    );

    let mut actor = PadActor::new(Box::new(transport));
    assert!(!actor.tick_heartbeat(1_000)?);
    assert!(actor.firmware_fallback_expected());
    assert!(actor.poll_events(1_000)?.is_empty());

    // Pure HID report normalization & bounded queue seam.
    let raw_key = encode_pad_key_report(PadKey::K2, true, PadKey::K2.bit(), false);
    let exact = RealUsbPadTransport::normalize_input_report(&raw_key)
        .ok_or("exact 64-byte Raw HID report must normalize")?;
    let decoded = decode_pad_key_report(&exact)?;
    assert_eq!(decoded.key, PadKey::K2);
    assert!(decoded.pressed);

    // 65-byte buffer with leading report-ID 0x00 also normalizes cleanly.
    let mut prefixed = Vec::with_capacity(RAW_HID_REPORT_LEN + 1);
    prefixed.push(0x00);
    prefixed.extend_from_slice(&raw_key);
    assert_eq!(
        RealUsbPadTransport::normalize_input_report(&prefixed),
        Some(raw_key)
    );

    // Short / non-zero-report-ID buffers are rejected cleanly without panicking.
    assert_eq!(
        RealUsbPadTransport::normalize_input_report(&raw_key[..8]),
        None
    );
    prefixed[0] = 0x02;
    assert_eq!(RealUsbPadTransport::normalize_input_report(&prefixed), None);
    Ok(())
}

struct ToggleTerminalTransport {
    connected: Arc<AtomicBool>,
    written_packets: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl TerminalTransport for ToggleTerminalTransport {
    fn adapter_name(&self) -> &str {
        "toggle-terminal"
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    fn write_cobs_packet(&mut self, packet: &[u8]) -> Result<(), HwError> {
        if !self.is_connected() {
            return Err(HwError::DeviceOffline("toggle terminal offline".into()));
        }
        let mut guard = self
            .written_packets
            .lock()
            .map_err(|_| HwError::DeviceOffline("lock poisoned".into()))?;
        guard.push(packet.to_vec());
        Ok(())
    }
}

#[test]
fn terminal_actor_rearms_250ms_settle_timer_on_dynamic_connect_and_reconnect() -> TestResult {
    let clock = Arc::new(ManualClock::new(1_000));
    let connected = Arc::new(AtomicBool::new(false));
    let written = Arc::new(Mutex::new(Vec::new()));
    let term_transport = ToggleTerminalTransport {
        connected: Arc::clone(&connected),
        written_packets: Arc::clone(&written),
    };
    let mut broker = HwBroker::with_transports(
        AdapterMode::RealUsb,
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
        Box::new(VirtualPadTransport::new("pad")),
        Box::new(term_transport),
        None,
        64 * 1024,
        false,
        1_000,
    )?;

    assert!(!broker.terminal().is_connected());
    assert!(!broker.terminal().is_settled(1_000));
    assert_eq!(
        broker.terminal().settle_remaining_ms(1_000),
        USB_SETTLE_DELAY_MS
    );
    assert!(!broker.display_active_state().terminal_connected);

    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 1,
        owner_id: "term-test".into(),
        owner_pid: 7001,
        pidversion: 1,
        ttl_ms: 60_000,
        audio_policy: AudioPolicy::Allow,
    })?;

    // Dynamic connect at t = 5_000 ms -> tick() must detect false -> true and arm 250 ms settle!
    let _ = broker.advance_ms(4_000); // now = 5_000
    connected.store(true, Ordering::Release);
    let (dirty_on_connect, _) = broker.tick(Duration::ZERO)?;
    assert!(dirty_on_connect, "terminal connect must mark state_dirty");
    assert!(broker.terminal().is_connected());
    assert!(broker.display_active_state().terminal_connected);
    assert!(!broker.terminal().is_settled(5_000));
    assert_eq!(
        broker.terminal().settle_remaining_ms(5_000),
        USB_SETTLE_DELAY_MS
    );

    // Draw at t = 5_100 ms (100 ms after connect): must defer COBS packet for remaining 150 ms.
    let _ = broker.advance_ms(100); // now = 5_100
    let draw_out = broker.draw(&DrawRequestParams {
        lease_id: lease.lease_id.clone(),
        commands: vec![
            DrawCmd::Clear {
                color_rgb565: 0x07E0,
            },
            DrawCmd::Present,
        ],
    })?;
    let term_out = draw_out
        .terminal
        .ok_or("expected visible terminal outcome")?;
    assert!(!term_out.settled);
    assert_eq!(term_out.packets_sent_now, 0);
    assert_eq!(term_out.packets_deferred_settling, 1);
    assert_eq!(term_out.settle_remaining_ms, 150);
    assert_eq!(written.lock().map_err(|_| "lock poisoned")?.len(), 0);

    // Advance 150 ms to t = 5_250 ms -> tick() flushes the deferred COBS packet.
    let _ = broker.advance_ms(150); // now = 5_250
    let _ = broker.tick(Duration::ZERO)?;
    assert!(broker.terminal().is_settled(5_250));
    assert_eq!(broker.terminal().packets_sent(), 1);
    assert_eq!(written.lock().map_err(|_| "lock poisoned")?.len(), 1);

    // Disconnect at t = 5_400 ms -> clears settled state.
    let _ = broker.advance_ms(150); // now = 5_400
    connected.store(false, Ordering::Release);
    let (dirty_on_disconnect, _) = broker.tick(Duration::ZERO)?;
    assert!(
        dirty_on_disconnect,
        "terminal disconnect must mark state_dirty"
    );
    assert!(!broker.terminal().is_connected());
    assert!(!broker.terminal().is_settled(5_400));
    assert_eq!(
        broker.terminal().settle_remaining_ms(5_400),
        USB_SETTLE_DELAY_MS
    );

    // Reconnect at t = 6_000 ms -> MUST re-arm fresh 250 ms settle window!
    let _ = broker.advance_ms(600); // now = 6_000
    connected.store(true, Ordering::Release);
    let (dirty_on_reconnect, _) = broker.tick(Duration::ZERO)?;
    assert!(dirty_on_reconnect);
    assert!(!broker.terminal().is_settled(6_000));
    assert_eq!(
        broker.terminal().settle_remaining_ms(6_000),
        USB_SETTLE_DELAY_MS
    );
    assert!(!broker.terminal().is_settled(6_100));
    assert_eq!(broker.terminal().settle_remaining_ms(6_100), 150);
    assert!(broker.terminal().is_settled(6_250));
    Ok(())
}

#[test]
fn real_usb_terminal_transport_vid_discovery_and_probe_auto_open_are_safe_headless() -> TestResult {
    // 1. Default RealUsbTerminalTransport::new() stays safely offline when no VID 0x303A board exists.
    let transport = RealUsbTerminalTransport::new();
    assert_eq!(transport.adapter_name(), "real-usb-cdc-0x303a");
    assert!(
        !transport.is_connected(),
        "must not auto-open unrelated /dev/cu.* serial devices when VID 0x303A is absent"
    );
    assert_eq!(transport.device_path(), None);

    // 2. Callout path filter accepts only /dev/cu.usbmodem* paths.
    assert!(RealUsbTerminalTransport::is_usbmodem_callout_path(
        Path::new("/dev/cu.usbmodem14201")
    ));
    assert!(!RealUsbTerminalTransport::is_usbmodem_callout_path(
        Path::new("/dev/cu.Bluetooth-Incoming-Port")
    ));
    assert!(!RealUsbTerminalTransport::is_usbmodem_callout_path(
        Path::new("/dev/cu.debug-console")
    ));
    assert!(!RealUsbTerminalTransport::is_usbmodem_callout_path(
        Path::new("/tmp/cu.usbmodem14201")
    ));

    // 3. IOKit VID discovery succeeds headlessly and every returned entry matches /dev/cu.usbmodem*.
    let discovered = RealUsbTerminalTransport::discover_vid_usbmodem_paths(USB_VID_OWO_TERMINAL);
    for path in &discovered {
        assert!(RealUsbTerminalTransport::is_usbmodem_callout_path(path));
    }

    // 4. End-to-end probe_and_open_with + raw termios + COBS write + hangup disconnect via real PTY.
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let mut name_buf = [0 as libc::c_char; 256];
    // SAFETY: `openpty` writes fresh PTY master/slave FDs and NUL-terminated slave path into `name_buf`.
    let rc = unsafe {
        libc::openpty(
            &raw mut master_fd,
            &raw mut slave_fd,
            name_buf.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty must succeed on macOS");
    // SAFETY: `master_fd` and `slave_fd` are newly opened by `openpty`; set `FD_CLOEXEC` so
    // parallel tests spawning subprocesses cannot inherit the PTY master and delay `POLLHUP`.
    unsafe {
        let _ = libc::fcntl(master_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let _ = libc::fcntl(slave_fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    // SAFETY: `master_fd` and `slave_fd` are newly opened by `openpty`.
    let mut master_file = fs::File::from(unsafe { std::os::fd::OwnedFd::from_raw_fd(master_fd) });
    let slave_keepalive = unsafe { std::os::fd::OwnedFd::from_raw_fd(slave_fd) };
    // SAFETY: `name_buf` is NUL-terminated by `openpty`.
    let slave_path = PathBuf::from(
        unsafe { std::ffi::CStr::from_ptr(name_buf.as_ptr()) }
            .to_str()?
            .to_owned(),
    );

    let mut probed = RealUsbTerminalTransport::new();
    let missing_path = PathBuf::from("/dev/cu.usbmodem-nonexistent-owo-test");
    let opened = probed.probe_and_open_with(|| vec![missing_path.clone(), slave_path.clone()]);
    assert!(
        opened,
        "probe_and_open_with must skip missing path and open valid TTY"
    );
    assert!(probed.is_connected());
    assert_eq!(probed.device_path(), Some(slave_path.as_path()));

    let packets = encode_draw_batch_cobs(&[
        DrawCmd::Clear {
            color_rgb565: 0xF800,
        },
        DrawCmd::Present,
    ])?;
    probed.write_cobs_packet(&packets[0])?;
    let mut received = vec![0u8; packets[0].len()];
    master_file.read_exact(&mut received)?;
    assert_eq!(received, packets[0]);

    // Closing PTY master triggers hangup -> poll_connection clears fd and marks disconnected!
    drop(master_file);
    drop(slave_keepalive);
    probed.poll_connection(10_000);
    assert!(
        !probed.is_connected(),
        "hangup on closed PTY must clear RealUsbTerminalTransport fd"
    );
    assert_eq!(probed.device_path(), None);

    // 5. Full RealUsb Adapter 1 HwBroker constructs and ticks cleanly headlessly without hardware.
    let clock = Arc::new(ManualClock::new(1_000));
    let mut real_broker = HwBroker::new(
        HwBrokerConfig {
            live_os_proc_watch: false,
            ..HwBrokerConfig::default()
        },
        clock,
    )?;
    assert_eq!(real_broker.status().adapter_mode, "real_usb");
    assert!(!real_broker.pad().is_connected());
    assert!(!real_broker.terminal().is_connected());
    let (_, events) = real_broker.tick(Duration::ZERO)?;
    assert!(events.is_empty());
    Ok(())
}

#[test]
fn hw_tone_and_led_dispatch_validate_bounds_honor_tier3_mute_and_emit_zero_input_events(
) -> TestResult {
    let clock = Arc::new(ManualClock::new(10_000));
    let mut broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: 64 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    // Advance past mandatory 250 ms USB settle window so terminal transmits immediately.
    let _ = broker.advance_ms(USB_SETTLE_DELAY_MS);

    // 1. Valid hw.tone succeeds with empty emitted_input_events (Infinite-Loop Guardrail #1).
    let mut tone_args = Map::new();
    tone_args.insert("freq_hz".into(), json!(440));
    tone_args.insert("duration_ms".into(), json!(150));
    let tone_out = broker.dispatch_action("tone", &tone_args)?;
    assert!(
        tone_out.emitted_input_events.is_empty(),
        "hw.tone must never emit hw.input.* events"
    );
    assert_eq!(
        tone_out.result.get("muted").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        tone_out.result.get("dispatched").and_then(Value::as_bool),
        Some(true)
    );
    let sent_after_first_tone = broker.terminal().packets_sent();
    assert_eq!(sent_after_first_tone, 1);

    // Boundary checks on both sides for hw.tone (PROG-020).
    for (label, bad_args) in [
        ("freq_hz=0", json!({"freq_hz": 0, "duration_ms": 100})),
        ("freq_hz=19", json!({"freq_hz": 19, "duration_ms": 100})),
        (
            "freq_hz=20001",
            json!({"freq_hz": 20001, "duration_ms": 100}),
        ),
        ("duration_ms=0", json!({"freq_hz": 440, "duration_ms": 0})),
        (
            "duration_ms=10001",
            json!({"freq_hz": 440, "duration_ms": 10001}),
        ),
        (
            "duty=0",
            json!({"freq_hz": 440, "duration_ms": 100, "duty": 0}),
        ),
        (
            "duty=101",
            json!({"freq_hz": 440, "duration_ms": 100, "duty": 101}),
        ),
        (
            "volume=101",
            json!({"freq_hz": 440, "duration_ms": 100, "volume": 101}),
        ),
    ] {
        let map = bad_args
            .as_object()
            .cloned()
            .ok_or("expected JSON object")?;
        let err = broker.dispatch_action("tone", &map);
        assert!(
            matches!(err, Err(HwError::InvalidParams(_))),
            "expected InvalidParams for hw.tone {label}, got {err:?}"
        );
    }
    assert_eq!(
        broker.terminal().packets_sent(),
        sent_after_first_tone,
        "failed hw.tone validation must not transmit any packet"
    );

    // Valid boundary extremes pass.
    for ok_args in [
        json!({"freq_hz": 20, "duration_ms": 1, "duty": 1, "volume": 0}),
        json!({"freq_hz": 20000, "duration_ms": 10000, "duty": 100, "volume": 100}),
    ] {
        let map = ok_args.as_object().cloned().ok_or("expected JSON object")?;
        let out = broker.dispatch_action("tone", &map)?;
        assert!(out.emitted_input_events.is_empty());
        assert_eq!(
            out.result.get("dispatched").and_then(Value::as_bool),
            Some(true)
        );
    }

    // 2. Tier 3 overlay lease with AudioPolicy::Mute suppresses hw.tone output.
    let (overlay_lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: LeaseTier::Overlay.as_u8(),
        owner_id: "speak".into(),
        owner_pid: 4242,
        pidversion: 7,
        ttl_ms: 5_000,
        audio_policy: AudioPolicy::Mute,
    })?;
    assert!(broker.leases().audio_muted());
    let packets_before_mute = broker.terminal().packets_sent();
    let muted_out = broker.dispatch_action("tone", &tone_args)?;
    assert!(muted_out.emitted_input_events.is_empty());
    assert_eq!(
        muted_out.result.get("muted").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        muted_out.result.get("dispatched").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        broker.terminal().packets_sent(),
        packets_before_mute,
        "muted hw.tone must not transmit any buzzer packet to terminal"
    );

    // Releasing Tier 3 mute lease restores hw.tone transmission.
    let _ = broker.lease_release(&LeaseReleaseParams {
        lease_id: overlay_lease.lease_id,
        owner_id: "speak".into(),
    })?;
    assert!(!broker.leases().audio_muted());
    let packets_after_release = broker.terminal().packets_sent();
    let unmuted_out = broker.dispatch_action("tone", &tone_args)?;
    assert_eq!(
        unmuted_out.result.get("muted").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        unmuted_out
            .result
            .get("dispatched")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(broker.terminal().packets_sent(), packets_after_release + 1);

    // 3. Valid hw.led payloads (index + r/g/b, mask + rgb8, off mode) succeed with empty input events.
    let mut led_rgb = Map::new();
    led_rgb.insert("index".into(), json!(0));
    led_rgb.insert("r".into(), json!(255));
    led_rgb.insert("g".into(), json!(128));
    led_rgb.insert("b".into(), json!(64));
    led_rgb.insert("brightness".into(), json!(180));
    led_rgb.insert("mode".into(), json!("solid"));
    let led_out = broker.dispatch_action("led", &led_rgb)?;
    assert!(
        led_out.emitted_input_events.is_empty(),
        "hw.led must never emit hw.input.* events"
    );
    assert_eq!(led_out.result.get("mask").and_then(Value::as_u64), Some(1));
    assert_eq!(
        led_out.result.get("dispatched").and_then(Value::as_bool),
        Some(true)
    );

    let mut led_mask = Map::new();
    led_mask.insert("mask".into(), json!(0b110));
    led_mask.insert("rgb8".into(), json!([10, 20, 30]));
    led_mask.insert("mode".into(), json!("blink"));
    let led_mask_out = broker.dispatch_action("led", &led_mask)?;
    assert!(led_mask_out.emitted_input_events.is_empty());
    assert_eq!(
        led_mask_out.result.get("mask").and_then(Value::as_u64),
        Some(6)
    );

    let mut led_off = Map::new();
    led_off.insert("index".into(), json!(2));
    led_off.insert("mode".into(), json!("off"));
    let led_off_out = broker.dispatch_action("led", &led_off)?;
    assert_eq!(
        led_off_out.result.get("brightness").and_then(Value::as_u64),
        Some(0)
    );

    // Verify virtual state snapshot exposed in hw.status.
    let status = broker.status();
    assert!(status.last_tone.is_some());
    assert_eq!(status.led_states.len(), 3);
    assert_eq!(status.led_states[0].r, 255);
    assert_eq!(status.led_states[1].g, 20);
    assert_eq!(status.led_states[2].brightness, 0);

    // Invalid hw.led payloads fail closed.
    for (label, bad_args) in [
        ("index=3", json!({"index": 3, "rgb8": [1, 2, 3]})),
        ("mask=0", json!({"mask": 0, "rgb8": [1, 2, 3]})),
        ("mask=0x08", json!({"mask": 8, "rgb8": [1, 2, 3]})),
        (
            "both index and mask",
            json!({"index": 0, "mask": 1, "rgb8": [1, 2, 3]}),
        ),
        (
            "both rgb8 and r",
            json!({"index": 0, "rgb8": [1, 2, 3], "r": 1}),
        ),
        ("partial rgb", json!({"index": 0, "r": 10, "g": 20})),
        (
            "missing color for solid",
            json!({"index": 0, "mode": "solid"}),
        ),
    ] {
        let map = bad_args
            .as_object()
            .cloned()
            .ok_or("expected JSON object")?;
        let err = broker.dispatch_action("led", &map);
        assert!(
            matches!(err, Err(HwError::InvalidParams(_))),
            "expected InvalidParams for hw.led {label}, got {err:?}"
        );
    }

    // Offline RealUsb broker degrades cleanly without hardware attached.
    let mut offline_broker = HwBroker::new(
        HwBrokerConfig {
            live_os_proc_watch: false,
            ..HwBrokerConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
    )?;
    let off_tone = offline_broker.dispatch_action("tone", &tone_args)?;
    assert_eq!(
        off_tone.result.get("dispatched").and_then(Value::as_bool),
        Some(false)
    );
    let off_led = offline_broker.dispatch_action("led", &led_rgb)?;
    assert_eq!(
        off_led.result.get("dispatched").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(offline_broker.status().led_states[0].r, 255);
    Ok(())
}

#[test]
fn lease_proc_watcher_verifies_udata_pidversion_on_note_exit() -> TestResult {
    let mut watcher = owo_hw_broker::LeaseProcWatcher::new(false)?;
    let owner_v1 = LeaseOwnerIdentity::new(5001, 11);
    let owner_v2 = LeaseOwnerIdentity::new(5001, 22);
    assert!(watcher.watch(owner_v1)?);
    assert!(watcher.watch(owner_v2)?);

    // Stale NOTE_EXIT with mismatched pidversion is ignored and removes nothing.
    assert_eq!(watcher.apply_note_exit_event(5001, 999), None);

    // Matching NOTE_EXIT for v1 pops ONLY v1 and preserves v2.
    assert_eq!(watcher.apply_note_exit_event(5001, 11), Some(owner_v1));
    assert_eq!(watcher.apply_note_exit_event(5001, 11), None);

    // Matching NOTE_EXIT for v2 pops v2.
    assert_eq!(watcher.apply_note_exit_event(5001, 22), Some(owner_v2));
    assert_eq!(watcher.apply_note_exit_event(5001, 22), None);
    Ok(())
}

// ---------------------------------------------------------------------------
// Issue #382: Input Monitoring TCC denial surfacing, hw:permissions, and
// hw.request_permission lifecycle (zero real macOS TCC popups via injectable
// PermissionBackend + HidManagerSession).
// ---------------------------------------------------------------------------

struct MockPermissionBackend {
    access: Mutex<owo_hw_broker::PermissionStatus>,
    aqua_session: AtomicBool,
    prompt_result_access: Mutex<Option<owo_hw_broker::PermissionStatus>>,
    check_calls: AtomicU64,
    request_calls: AtomicU64,
    open_settings_calls: AtomicU64,
    /// Optional one-shot status flip applied right after the next `check_input_monitoring` call
    /// (exercises TOCTOU `Granted -> Denied` between broker check and `try_reopen`).
    flip_after_next_check: Mutex<Option<owo_hw_broker::PermissionStatus>>,
}

impl MockPermissionBackend {
    fn new(initial: owo_hw_broker::PermissionStatus, aqua_session: bool) -> Self {
        Self {
            access: Mutex::new(initial),
            aqua_session: AtomicBool::new(aqua_session),
            prompt_result_access: Mutex::new(None),
            check_calls: AtomicU64::new(0),
            request_calls: AtomicU64::new(0),
            open_settings_calls: AtomicU64::new(0),
            flip_after_next_check: Mutex::new(None),
        }
    }

    fn set_access(&self, next: owo_hw_broker::PermissionStatus) {
        if let Ok(mut guard) = self.access.lock() {
            *guard = next;
        }
    }

    fn set_prompt_result(&self, next: Option<owo_hw_broker::PermissionStatus>) {
        if let Ok(mut guard) = self.prompt_result_access.lock() {
            *guard = next;
        }
    }

    fn set_flip_after_next_check(&self, next: owo_hw_broker::PermissionStatus) {
        if let Ok(mut guard) = self.flip_after_next_check.lock() {
            *guard = Some(next);
        }
    }

    fn set_aqua(&self, aqua: bool) {
        self.aqua_session.store(aqua, Ordering::Release);
    }

    fn check_calls(&self) -> u64 {
        self.check_calls.load(Ordering::Acquire)
    }

    fn request_calls(&self) -> u64 {
        self.request_calls.load(Ordering::Acquire)
    }

    fn open_settings_calls(&self) -> u64 {
        self.open_settings_calls.load(Ordering::Acquire)
    }
}

impl owo_hw_broker::PermissionBackend for MockPermissionBackend {
    fn check_input_monitoring(&self) -> owo_hw_broker::PermissionStatus {
        self.check_calls.fetch_add(1, Ordering::AcqRel);
        let current = self
            .access
            .lock()
            .map(|g| *g)
            .unwrap_or(owo_hw_broker::PermissionStatus::Denied);
        if let Ok(mut flip) = self.flip_after_next_check.lock() {
            if let Some(next) = flip.take() {
                self.set_access(next);
            }
        }
        current
    }

    fn request_input_monitoring(&self) -> bool {
        self.request_calls.fetch_add(1, Ordering::AcqRel);
        if let Ok(Some(next)) = self.prompt_result_access.lock().map(|g| *g) {
            self.set_access(next);
            return next == owo_hw_broker::PermissionStatus::Granted;
        }
        self.access
            .lock()
            .is_ok_and(|g| *g == owo_hw_broker::PermissionStatus::Granted)
    }

    fn open_input_monitoring_settings(&self) -> Result<bool, HwError> {
        if !self.aqua_session.load(Ordering::Acquire) {
            return Ok(false);
        }
        self.open_settings_calls.fetch_add(1, Ordering::AcqRel);
        Ok(true)
    }
}

struct FakeHidSession {
    connected: bool,
}

impl owo_hw_broker::HidManagerSession for FakeHidSession {
    fn pump(&mut self) {}

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn write_output_report(&mut self, _report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        if self.connected {
            Ok(())
        } else {
            Err(HwError::DeviceOffline(
                "physical OwO Pad (VID 0x1209, usage_page 0xFF60) is not attached".into(),
            ))
        }
    }

    fn read_report(&mut self) -> Option<[u8; RAW_HID_REPORT_LEN]> {
        None
    }
}

#[test]
fn input_monitoring_denied_surfaces_typed_error_and_recovers_on_reopen() -> TestResult {
    use owo_hw_broker::{HidManagerSession, HidOpenError, PermissionStatus};

    // 1. Denied at startup: never invokes IOHIDManagerOpen and reports Input Monitoring denial
    //    instead of silently claiming "not attached".
    let backend = Arc::new(MockPermissionBackend::new(PermissionStatus::Denied, false));
    let open_attempts = Arc::new(AtomicU64::new(0));
    let force_not_permitted = Arc::new(AtomicBool::new(false));
    let attempts_clone = Arc::clone(&open_attempts);
    let force_clone = Arc::clone(&force_not_permitted);

    let mut transport = RealUsbPadTransport::with_backend(
        Arc::clone(&backend) as Arc<dyn owo_hw_broker::PermissionBackend>,
        move |_vid, _up| {
            attempts_clone.fetch_add(1, Ordering::AcqRel);
            if force_clone.load(Ordering::Acquire) {
                Err(HidOpenError::InputMonitoringDenied)
            } else {
                Ok(Box::new(FakeHidSession { connected: true }) as Box<dyn HidManagerSession>)
            }
        },
    );

    assert_eq!(open_attempts.load(Ordering::Acquire), 0);
    assert_eq!(
        transport.open_error(),
        Some(HidOpenError::InputMonitoringDenied)
    );
    assert!(!transport.is_hid_open());
    assert!(!transport.is_connected());
    assert!(!transport.requires_restart());

    let hb = encode_pad_heartbeat_report(1, PAD_HEARTBEAT_INTERVAL_MS as u16);
    let err = transport.write_heartbeat(&hb);
    match err {
        Err(HwError::DeviceOffline(msg)) => {
            assert!(
                msg.contains("Input Monitoring"),
                "expected Input Monitoring denial detail, got: {msg}"
            );
            assert!(
                !msg.contains("is not attached"),
                "must not misreport TCC denial as unplugged: {msg}"
            );
        }
        other => return Err(format!("expected DeviceOffline, got {other:?}").into()),
    }

    // 2. Grant in TCC while macOS still returns kIOReturnNotPermitted -> requires_restart = true.
    backend.set_access(PermissionStatus::Granted);
    force_not_permitted.store(true, Ordering::Release);
    assert_eq!(
        transport.try_reopen(),
        Err(HidOpenError::InputMonitoringDenied)
    );
    assert_eq!(open_attempts.load(Ordering::Acquire), 1);
    assert!(transport.requires_restart());
    assert!(!transport.is_hid_open());

    // 3. When IOHIDManagerOpen succeeds after grant -> live re-open clears error & requires_restart.
    force_not_permitted.store(false, Ordering::Release);
    assert_eq!(transport.try_reopen(), Ok(()));
    assert_eq!(open_attempts.load(Ordering::Acquire), 2);
    assert!(transport.is_hid_open());
    assert!(transport.is_connected());
    assert_eq!(transport.open_error(), None);
    assert!(!transport.requires_restart());
    transport.write_heartbeat(&hb)?;
    Ok(())
}

#[test]
fn hw_permissions_state_table_request_permission_watch_ttl_and_restart() -> TestResult {
    use owo_hw_broker::{
        HidManagerSession, HidOpenError, PermissionActionTaken, PermissionStatus,
        RequestPermissionMode, RequestPermissionParams, INPUT_MONITORING_PERMISSION_ID,
        INPUT_MONITORING_SETTINGS_URL, PERMISSION_WATCH_TTL_MS, STATE_KEY_PERMISSIONS,
    };

    let tmp = unique_tmp_dir("hw-perms")?;
    let _cleanup = DirCleanup(tmp.clone());

    let clock = Arc::new(ManualClock::new(10_000));
    let backend = Arc::new(MockPermissionBackend::new(
        PermissionStatus::NotDetermined,
        false,
    ));
    let open_attempts = Arc::new(AtomicU64::new(0));
    let open_override: Arc<Mutex<Option<HidOpenError>>> = Arc::new(Mutex::new(None));
    let attempts_clone = Arc::clone(&open_attempts);
    let override_clone = Arc::clone(&open_override);

    let pad = RealUsbPadTransport::with_backend(
        Arc::clone(&backend) as Arc<dyn owo_hw_broker::PermissionBackend>,
        move |_vid, _up| {
            attempts_clone.fetch_add(1, Ordering::AcqRel);
            if let Ok(Some(err)) = override_clone.lock().map(|g| *g) {
                Err(err)
            } else {
                Ok(Box::new(FakeHidSession { connected: true }) as Box<dyn HidManagerSession>)
            }
        },
    );

    let mut broker = HwBroker::with_transports_and_permissions(
        AdapterMode::RealUsb,
        Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
        Box::new(pad),
        Box::new(VirtualTerminalTransport::new("test-terminal")),
        Arc::clone(&backend) as Arc<dyn owo_hw_broker::PermissionBackend>,
        Some(tmp.clone()),
        DEFAULT_PSRAM_BUDGET_BYTES,
        false,
        10_000,
    )?;

    // Startup on NotDetermined must NOT prompt or open HID manager (zero unsolicited TCC popups).
    assert_eq!(backend.request_calls(), 0);
    assert_eq!(open_attempts.load(Ordering::Acquire), 0);
    let initial = broker.permissions_state();
    assert_eq!(initial.schema_version, 1);
    assert_eq!(initial.service_id, "hw");
    assert!(!initial.gui_capable);
    assert_eq!(initial.items.len(), 1);
    let item = &initial.items[0];
    assert_eq!(item.id, INPUT_MONITORING_PERMISSION_ID);
    assert_eq!(item.label, "Input Monitoring");
    assert!(item.required);
    assert_eq!(item.status, PermissionStatus::NotDetermined);
    assert!(item.can_prompt);
    assert_eq!(item.settings_url, INPUT_MONITORING_SETTINGS_URL);
    assert!(!item.requires_restart);
    assert!(!item.watching);
    assert_eq!(item.affects, vec!["hw.pad_input".to_owned()]);
    assert!(item.checked_at_unix_ms > 0);

    // Fail-closed validation rejects unknown permissions, modes, and extra fields with zero effects.
    let checks_before = backend.check_calls();
    for bad in [
        json!({ "permission": "camera" }),
        json!({ "permission": "input_monitoring", "mode": "bogus" }),
        json!({ "permission": "input_monitoring", "extra": true }),
    ] {
        let map = bad.as_object().cloned().ok_or("expected json object")?;
        assert!(matches!(
            broker.dispatch_action("request_permission", &map),
            Err(HwError::InvalidParams(_))
        ));
    }
    assert_eq!(backend.check_calls(), checks_before);
    assert_eq!(backend.request_calls(), 0);

    // 1. NotDetermined + auto -> calls IOHIDRequestAccess; user denies -> starts 120s watch.
    backend.set_prompt_result(Some(PermissionStatus::Denied));
    let prompted = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::Auto,
    })?;
    assert_eq!(backend.request_calls(), 1);
    assert_eq!(prompted.status, PermissionStatus::Denied);
    assert_eq!(prompted.action_taken, PermissionActionTaken::Prompted);
    assert!(prompted.watching);
    assert!(!prompted.requires_restart);
    assert_eq!(prompted.settings_url, INPUT_MONITORING_SETTINGS_URL);

    // 2. Denied + auto on non-Aqua -> returns settings_url without spawning /usr/bin/open.
    let non_aqua = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::Auto,
    })?;
    assert_eq!(
        non_aqua.action_taken,
        PermissionActionTaken::ReturnedSettingsUrl
    );
    assert!(non_aqua.watching);
    assert_eq!(backend.open_settings_calls(), 0);

    // 3. Denied + prompt on Aqua -> MUST NOT open System Settings (returns settings_url only).
    backend.set_aqua(true);
    let prompt_denied = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::Prompt,
    })?;
    assert_eq!(
        prompt_denied.action_taken,
        PermissionActionTaken::ReturnedSettingsUrl
    );
    assert!(prompt_denied.watching);
    assert_eq!(backend.open_settings_calls(), 0);

    // 4. Denied + auto on Aqua -> opens System Settings deep-link and keeps watching.
    let aqua = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::Auto,
    })?;
    assert_eq!(aqua.action_taken, PermissionActionTaken::OpenedSettings);
    assert!(aqua.watching);
    assert_eq!(backend.open_settings_calls(), 1);

    // 5. Bounded 120s watch TTL: probes at 1 Hz while watching, stops completely after 120s.
    clock.sleep(Duration::from_millis(1_000));
    let _ = broker.tick(Duration::ZERO)?;
    let checks_mid = backend.check_calls();
    assert!(checks_mid > checks_before);

    clock.sleep(Duration::from_millis(PERMISSION_WATCH_TTL_MS));
    let (dirty_on_expire, _) = broker.tick(Duration::ZERO)?;
    assert!(dirty_on_expire);
    assert!(!broker.permissions_state().items[0].watching);
    let checks_after_expire = backend.check_calls();
    // Subsequent ticks after watch expiry do ZERO TCC probes (0% idle CPU).
    for _ in 0..5 {
        clock.sleep(Duration::from_millis(2_000));
        let _ = broker.tick(Duration::ZERO)?;
    }
    assert_eq!(backend.check_calls(), checks_after_expire);

    // 6. TOCTOU safety: if TCC flips Granted -> Denied between broker check and try_reopen(),
    //    broker MUST resync to Denied instead of falsely flagging requires_restart: true.
    backend.set_access(PermissionStatus::Granted);
    backend.set_flip_after_next_check(PermissionStatus::Denied);
    let toctou = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::Recheck,
    })?;
    assert_eq!(toctou.status, PermissionStatus::Denied);
    assert!(!toctou.requires_restart);

    // 7. Non-TCC HID open error after grant clears watching instead of spinning at 1 Hz.
    let _ = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::OpenSettings,
    })?;
    assert!(broker.permissions_state().items[0].watching);
    if let Ok(mut guard) = open_override.lock() {
        *guard = Some(HidOpenError::OpenFailed { io_return: -1 });
    }
    backend.set_access(PermissionStatus::Granted);
    clock.sleep(Duration::from_millis(1_000));
    let _ = broker.tick(Duration::ZERO)?;
    assert_eq!(
        broker.permissions_state().items[0].status,
        PermissionStatus::Granted
    );
    assert!(!broker.permissions_state().items[0].requires_restart);
    assert!(!broker.permissions_state().items[0].watching);

    // 8. Final boundary check on watch TTL expiry (<1s since prior probe) catches last-moment grant
    //    and flags requires_restart: true when kIOReturnNotPermitted persists after grant.
    backend.set_access(PermissionStatus::Denied);
    let _ = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::OpenSettings,
    })?;
    // Advance to 500 ms before deadline so probe fires at t = deadline - 500ms.
    clock.sleep(Duration::from_millis(PERMISSION_WATCH_TTL_MS - 500));
    let _ = broker.tick(Duration::ZERO)?;
    assert!(broker.permissions_state().items[0].watching);
    // Grant in the final 500 ms while macOS keeps returning kIOReturnNotPermitted.
    if let Ok(mut guard) = open_override.lock() {
        *guard = Some(HidOpenError::InputMonitoringDenied);
    }
    backend.set_access(PermissionStatus::Granted);
    clock.sleep(Duration::from_millis(500));
    let (dirty_restart, _) = broker.tick(Duration::ZERO)?;
    assert!(dirty_restart);
    let restart_item = &broker.permissions_state().items[0];
    assert_eq!(restart_item.status, PermissionStatus::Granted);
    assert!(restart_item.requires_restart);
    assert!(!restart_item.watching);

    // 9. When IOHIDManagerOpen succeeds on recheck -> live re-open clears requires_restart!
    if let Ok(mut guard) = open_override.lock() {
        *guard = None;
    }
    let rechecked = broker.request_permission(&RequestPermissionParams {
        permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
        mode: RequestPermissionMode::Recheck,
    })?;
    assert_eq!(rechecked.status, PermissionStatus::Granted);
    assert_eq!(rechecked.action_taken, PermissionActionTaken::Rechecked);
    assert!(!rechecked.requires_restart);
    assert!(!rechecked.watching);
    assert!(broker.pad().is_connected());

    // 10. End-to-end live `owod` StateTable projection check for `hw:permissions`.
    let socket = tmp.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&tmp))?)?;
    let broker_arc = Arc::new(Mutex::new(broker));
    let stop = Arc::new(AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);
    let srv_broker = Arc::clone(&broker_arc);
    let srv_sock = socket.clone();
    let srv = thread::spawn(move || run_owod_service_loop(&srv_sock, srv_broker, srv_stop));

    let mut client = CtlClient::connect(&socket, Duration::from_secs(5))?;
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
            instance_id: format!("hw-perm-test-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;

    let mut published = None;
    for _ in 0..80 {
        let params: Map<String, Value> =
            serde_json::from_value(serde_json::to_value(StateGetParams {
                service_id: Some("hw".into()),
                key: Some(STATE_KEY_PERMISSIONS.into()),
                host_id: None,
            })?)?;
        let res = client.call("state.get", params)?;
        if let Some(entries) = res.get("entries").and_then(Value::as_array) {
            if let Some(entry) = entries.first() {
                published = entry.get("payload").cloned();
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    stop.store(true, Ordering::Release);
    srv.join().map_err(|_| "hw service thread panicked")??;

    let payload = published.ok_or("hw:permissions was not published to owod StateTable")?;
    assert_eq!(payload["schema_version"], 1);
    assert_eq!(payload["service_id"], "hw");
    assert_eq!(payload["gui_capable"], false);
    assert_eq!(payload["items"][0]["id"], "input_monitoring");
    assert_eq!(payload["items"][0]["status"], "granted");
    assert_eq!(payload["items"][0]["requires_restart"], false);
    assert_eq!(payload["items"][0]["watching"], false);
    assert_eq!(payload["items"][0]["affects"], json!(["hw.pad_input"]));
    Ok(())
}

#[test]
fn zero_wakeup_hw_broker_idles_at_zero_hz_and_wakes_on_evfilt_proc_and_hotplug() -> TestResult {
    struct HwJoinGuard {
        stop: Arc<AtomicBool>,
        waker: owo_ctl::WakePipeWaker,
        handle: Option<thread::JoinHandle<Result<(), HwError>>>,
    }
    impl Drop for HwJoinGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = self.waker.wake();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    let tmp_path = unique_tmp_dir("hw-zero-wake")?;
    let _cleanup = DirCleanup(tmp_path.clone());
    let sock_path = tmp_path.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp_path))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(owo_ctl::UptimeClock::new());
    let broker = HwBroker::with_transports(
        AdapterMode::HeadlessVirtual,
        clock,
        Box::new(VirtualPadTransport::new("zero-wake-pad")),
        Box::new(VirtualTerminalTransport::new("zero-wake-term")),
        Some(tmp_path.clone()),
        64 * 1024,
        true,
        0,
    )?;
    assert_eq!(
        broker.next_wake_timeout(),
        None,
        "completely idle HwBroker must schedule None (indefinite wait)"
    );
    #[cfg(target_os = "macos")]
    assert!(
        broker.proc_watcher_kq_fd().is_some(),
        "live_os_proc_watch must expose LeaseProcWatcher::kq_fd for outer EventReactor"
    );

    let broker_arc = Arc::new(Mutex::new(broker));
    let wake_pipe = owo_ctl::WakePipe::new()?;
    let waker = wake_pipe.waker();
    let wake_fd = wake_pipe.read_fd();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let broker_bg = Arc::clone(&broker_arc);
    let sock_bg = sock_path.clone();

    let mut srv_guard = HwJoinGuard {
        stop: Arc::clone(&stop),
        waker: waker.clone(),
        handle: Some(thread::spawn(move || {
            owo_hw_broker::run_owod_service_loop_with_wake(
                &sock_bg,
                broker_bg,
                &stop_bg,
                Some(wake_fd),
            )
        })),
    };

    // Wait until `hw` registers with `owod`.
    let mut client = CtlClient::connect(&sock_path, Duration::from_secs(2))?;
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
            instance_id: format!("hw-zero-wake-test-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    let mut registered = false;
    for _ in 0..80 {
        let res = client.call("service.health", Map::new())?;
        if res
            .get("services")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|s| {
                    s.get("service_id").and_then(Value::as_str) == Some("hw")
                        && s.get("online").and_then(Value::as_bool) == Some(true)
                })
            })
        {
            registered = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(registered, "hw service must register online on owod");

    // Idle 350ms (previously ~22 wakeups at 62 Hz); indefinite kqueue must perform 0 timer wakeups.
    thread::sleep(Duration::from_millis(350));

    // Verify nested `EVFILT_PROC` kqueue FD wakes the outer `EventReactor` immediately when a
    // lease-owning child process exits — without waiting for the 30s lease TTL!
    #[cfg(target_os = "macos")]
    {
        use std::process::Stdio;
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let child_pid = child.id();
        let child_stdin = child.stdin.take();

        let mut lease_args = Map::new();
        lease_args.insert("tier".into(), json!(2));
        lease_args.insert("owner_id".into(), json!("proc-exit-wakeup"));
        lease_args.insert("owner_pid".into(), json!(child_pid));
        lease_args.insert("pidversion".into(), json!(1));
        lease_args.insert("ttl_ms".into(), json!(30_000));
        let mut call_params = Map::new();
        call_params.insert("service_id".into(), json!("hw"));
        call_params.insert("action".into(), json!("lease_acquire"));
        call_params.insert("arguments".into(), Value::Object(lease_args));
        let _ = client.call("service.call", call_params)?;

        {
            let guard = broker_arc.lock().map_err(|_| "broker lock poisoned")?;
            assert_eq!(guard.leases().active_tier(), Some(LeaseTier::Interactive));
            assert!(
                guard.next_wake_timeout().is_some(),
                "active lease TTL must arm a bounded timeout"
            );
        }

        // Close stdin so `/bin/cat` exits cleanly right away.
        drop(child_stdin);
        let _ = child.wait()?;

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut auto_released = false;
        while std::time::Instant::now() < deadline {
            if broker_arc
                .lock()
                .map_err(|_| "broker lock poisoned")?
                .leases()
                .active_tier()
                .is_none()
            {
                auto_released = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            auto_released,
            "outer EventReactor must wake immediately on nested EVFILT_PROC child exit (<2s vs 30s TTL)"
        );
        assert_eq!(
            broker_arc
                .lock()
                .map_err(|_| "broker lock poisoned")?
                .next_wake_timeout(),
            None,
            "after EVFILT_PROC release, idle HwBroker must return to None (indefinite wait)"
        );
    }

    stop.store(true, Ordering::Release);
    waker.wake()?;
    srv_guard
        .handle
        .take()
        .ok_or("missing hw service handle")?
        .join()
        .map_err(|_| "hw service thread panicked")??;

    let wakeups = broker_arc
        .lock()
        .map_err(|_| "broker lock poisoned")?
        .last_session_wakeups();
    // Max expected wakeups: 0 idle timer wakes + 1 lease_acquire RPC + 1 EVFILT_PROC exit + 1 shutdown.
    assert!(
        wakeups <= 4,
        "idle owo-hw-broker must perform 0 timer wakeups (expected <=4 event-driven wakes, got {wakeups})"
    );

    // Verify macOS IOKit IONotificationPort arms and tears down cleanly on both USB transports.
    #[cfg(target_os = "macos")]
    {
        let reactor = owo_ctl::EventReactor::new()?;
        let mut usb_term = owo_hw_broker::RealUsbTerminalTransport::new();
        assert!(!usb_term.uses_hotplug_notifications());
        usb_term.set_hotplug_waker(Some(reactor.waker()));
        assert!(
            usb_term.uses_hotplug_notifications(),
            "IONotificationPort for IOSerialBSDClient must arm cleanly on macOS"
        );
        usb_term.set_hotplug_waker(None);
        assert!(!usb_term.uses_hotplug_notifications());

        let mut usb_pad = owo_hw_broker::RealUsbPadTransport::new();
        assert!(!usb_pad.uses_hotplug_notifications());
        usb_pad.set_hotplug_waker(Some(reactor.waker()));
        assert!(
            usb_pad.uses_hotplug_notifications(),
            "IONotificationPort for IOHIDDevice must arm cleanly on macOS"
        );
        usb_pad.set_hotplug_waker(None);
        assert!(!usb_pad.uses_hotplug_notifications());
    }

    drop(wake_pipe);
    drop(client);
    server.stop();
    Ok(())
}

fn hex_to_bytes(hex: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).ok_or("bad hex")?;
        let lo = (bytes[i + 1] as char).to_digit(16).ok_or("bad hex")?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Ok(out)
}

fn virtual_broker(now_ms: u64, budget: usize) -> Result<(HwBroker, Arc<ManualClock>), HwError> {
    let clock = Arc::new(ManualClock::new(now_ms));
    let broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: budget,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    Ok((broker, clock))
}

#[test]
fn canonical_wire_spec_matches_rust_constants_and_golden_vectors() -> TestResult {
    let spec: Value = serde_json::from_str(include_str!("../../../spec/hardware-wire/wire.json"))?;
    assert_eq!(spec["draw_wire_version"], 1);
    assert_eq!(spec["max_cobs_packet_bytes"], MAX_COBS_PACKET_BYTES);
    assert_eq!(spec["usb_settle_delay_ms"], USB_SETTLE_DELAY_MS);
    assert_eq!(spec["max_settle_queue_packets"], MAX_SETTLE_QUEUE_PACKETS);
    assert_eq!(spec["display_width"], DISPLAY_WIDTH);
    assert_eq!(spec["display_height"], DISPLAY_HEIGHT);
    assert_eq!(spec["pad"]["usb_vid"], USB_VID_OWO_PAD);
    assert_eq!(spec["terminal"]["usb_vid"], USB_VID_OWO_TERMINAL);
    assert_eq!(spec["terminal"]["opcodes"]["tone"], OP_TONE);
    assert_eq!(spec["terminal"]["hw_tone_opcode"], OP_TONE);
    assert_eq!(
        spec["terminal"]["opcodes"]["audio_play_tone"],
        OP_AUDIO_PLAY_TONE
    );
    assert_eq!(
        spec["terminal"]["opcodes"]["audio_play_cue"],
        OP_AUDIO_PLAY_CUE
    );
    assert_eq!(
        spec["terminal"]["opcodes"]["audio_set_mute"],
        OP_AUDIO_SET_MUTE
    );
    assert_eq!(spec["terminal"]["opcodes"]["audio_stop"], OP_AUDIO_STOP);
    assert_eq!(
        spec["terminal"]["opcodes"]["audio_set_volume"],
        OP_AUDIO_SET_VOLUME
    );
    assert_eq!(spec["terminal"]["opcodes"]["asset_begin"], OP_ASSET_BEGIN);
    assert_eq!(spec["terminal"]["opcodes"]["asset_chunk"], OP_ASSET_CHUNK);
    assert_eq!(spec["terminal"]["opcodes"]["asset_commit"], OP_ASSET_COMMIT);
    assert_eq!(spec["pad"]["raw_hid_usage_page"], RAW_HID_USAGE_PAGE);
    let offsets = spec["burn_in_offsets"]
        .as_array()
        .ok_or("burn_in_offsets")?;
    assert_eq!(offsets.len(), BURN_IN_OFFSETS.len());
    for (idx, pair) in offsets.iter().enumerate() {
        let xy = pair.as_array().ok_or("offset pair")?;
        assert_eq!(xy[0].as_i64(), Some(i64::from(BURN_IN_OFFSETS[idx].0)));
        assert_eq!(xy[1].as_i64(), Some(i64::from(BURN_IN_OFFSETS[idx].1)));
    }

    let golden: Value = serde_json::from_str(include_str!(
        "../../../spec/hardware-wire/golden-vectors.json"
    ))?;
    let tone = encode_tone_packet_cobs(&TonePacket {
        freq_hz: 1000,
        duration_ms: 100,
        duty: 50,
        volume: 100,
    })?;
    assert_eq!(
        tone,
        hex_to_bytes(
            golden["vectors"]["tone_1000hz_100ms"]["cobs_hex"]
                .as_str()
                .ok_or("tone")?
        )?
    );
    assert_eq!(
        encode_audio_stop_cobs()?,
        hex_to_bytes(
            golden["vectors"]["audio_stop"]["cobs_hex"]
                .as_str()
                .ok_or("stop")?
        )?
    );
    assert_eq!(
        encode_audio_set_mute_cobs(true, true)?,
        hex_to_bytes(
            golden["vectors"]["audio_set_mute_tier3"]["cobs_hex"]
                .as_str()
                .ok_or("mute")?
        )?
    );
    assert_eq!(
        encode_audio_set_mute_cobs(false, true)?,
        hex_to_bytes(
            golden["vectors"]["audio_set_unmute_tier3"]["cobs_hex"]
                .as_str()
                .ok_or("unmute")?
        )?
    );
    assert_eq!(
        encode_pad_heartbeat_report(1, 500).as_slice(),
        hex_to_bytes(
            golden["vectors"]["pad_heartbeat_seq1"]["report_hex"]
                .as_str()
                .ok_or("hb")?
        )?
        .as_slice()
    );
    let decoded = cobs_decode(&tone)?;
    assert_eq!(decoded, hex_to_bytes("010108e80364003264")?);
    let _ = cobs_encode(&decoded);
    Ok(())
}

#[test]
fn stateful_virtual_terminal_rejects_blit_without_psram_upload() -> TestResult {
    let mut term = TerminalActor::new(Box::new(VirtualTerminalTransport::new("vt")), 0);
    let digest = "11".repeat(32);
    let packets = encode_draw_batch_cobs(&[DrawCmd::BlitAsset {
        asset_blake3: digest,
        x: 10,
        y: 12,
        src_x: None,
        src_y: None,
        width: None,
        height: None,
    }])?;
    match term.submit_encoded_packets(packets, 300) {
        Err(HwError::NotFound(_)) => {}
        other => return Err(format!("expected NOT_FOUND, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn asset_upload_streams_psram_then_blit_renders_and_cache_hit_skips_chunks() -> TestResult {
    let (mut broker, _) = virtual_broker(0, 64 * 1024)?;
    let _ = broker.advance_ms(300);
    let red = rgb8_to_rgb565(255, 0, 0);
    let pixels = vec![red; 16];
    let digest = compute_asset_blake3(4, 4, &pixels);
    let up1 = broker.asset_upload(AssetUploadParams {
        width: 4,
        height: 4,
        pixels_rgb565: pixels.clone(),
    })?;
    assert!(!up1.cache_hit);
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert!(snap.psram_digests.contains(&digest));

    let packets_after_upload = broker.terminal().packets_sent();
    let up2 = broker.asset_upload(AssetUploadParams {
        width: 4,
        height: 4,
        pixels_rgb565: pixels,
    })?;
    assert!(up2.cache_hit);
    assert_eq!(
        broker.terminal().packets_sent(),
        packets_after_upload,
        "terminal cache hit must skip redundant chunk spam"
    );

    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 2,
        owner_id: "blit-owner".into(),
        owner_pid: 11,
        pidversion: 1,
        ttl_ms: 5_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let draw = broker.draw(&DrawRequestParams {
        lease_id: lease.lease_id,
        commands: vec![
            DrawCmd::Clear { color_rgb565: 0 },
            DrawCmd::BlitAsset {
                asset_blake3: digest,
                x: 10,
                y: 12,
                src_x: None,
                src_y: None,
                width: None,
                height: None,
            },
            DrawCmd::Present,
        ],
    })?;
    assert!(draw.visible);
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert_eq!(snap.sample_pixel, Some(red));
    Ok(())
}

#[test]
fn large_asset_upload_during_settle_survives_64_packet_queue() -> TestResult {
    let (mut broker, _) = virtual_broker(0, 256 * 1024)?;
    assert!(!broker.terminal().is_settled(0));
    let pixels = vec![0xF800u16; 256 * 256];
    let digest = compute_asset_blake3(256, 256, &pixels);
    let upload_packets = encode_asset_upload_packets(&digest, 256, 256, &pixels)?;
    assert!(
        upload_packets.len() > 64,
        "fixture must exceed MAX_SETTLE_QUEUE_PACKETS"
    );
    let _ = broker.asset_upload(AssetUploadParams {
        width: 256,
        height: 256,
        pixels_rgb565: pixels,
    })?;
    let _ = broker.advance_ms(300);
    let _ = broker.tick(Duration::ZERO)?;
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert!(
        snap.psram_digests.contains(&digest),
        "post-settle asset sync must commit the >64-chunk sprite"
    );
    Ok(())
}

#[test]
fn inject_advance_after_settle_resyncs_psram_before_deferred_blit() -> TestResult {
    let (mut broker, _) = virtual_broker(0, 256 * 1024)?;
    assert!(!broker.terminal().is_settled(0));
    let red = rgb8_to_rgb565(255, 0, 0);
    let pixels = vec![red; 256 * 256];
    let digest = compute_asset_blake3(256, 256, &pixels);
    let upload_packets = encode_asset_upload_packets(&digest, 256, 256, &pixels)?;
    assert!(
        upload_packets.len() > 64,
        "fixture must exceed MAX_SETTLE_QUEUE_PACKETS"
    );
    let _ = broker.asset_upload(AssetUploadParams {
        width: 256,
        height: 256,
        pixels_rgb565: pixels,
    })?;
    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 2,
        owner_id: "settle-blit".into(),
        owner_pid: 17,
        pidversion: 1,
        ttl_ms: 5_000,
        audio_policy: AudioPolicy::Allow,
    })?;
    let _ = broker.draw(&DrawRequestParams {
        lease_id: lease.lease_id,
        commands: vec![
            DrawCmd::Clear { color_rgb565: 0 },
            DrawCmd::BlitAsset {
                asset_blake3: digest.clone(),
                x: 10,
                y: 12,
                src_x: None,
                src_y: None,
                width: None,
                height: None,
            },
            DrawCmd::Present,
        ],
    })?;
    let _ = broker.inject(&InjectBatchParams {
        surface: Some("hw".into()),
        events: vec![InjectEvent::AdvanceMs { ms: 300 }],
        extra: Map::new(),
    })?;
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert!(
        snap.psram_digests.contains(&digest),
        "inject AdvanceMs must resync PSRAM before flushing deferred blit packets"
    );
    assert_eq!(snap.sample_pixel, Some(red));
    Ok(())
}

#[test]
fn drop_pending_asset_packets_removes_truncated_settle_uploads() -> TestResult {
    let mut terminal =
        TerminalActor::new(Box::new(VirtualTerminalTransport::new("drop-pending")), 0);
    let pixels = vec![0xF800u16; 4];
    let digest = compute_asset_blake3(2, 2, &pixels);
    let asset_packets = encode_asset_upload_packets(&digest, 2, 2, &pixels)?;
    let draw_packets =
        encode_draw_batch_cobs(&[DrawCmd::Clear { color_rgb565: 0 }, DrawCmd::Present])?;
    let _ = terminal.submit_encoded_packets(asset_packets.clone(), 0)?;
    let _ = terminal.submit_encoded_packets(draw_packets.clone(), 0)?;
    assert!(terminal.has_pending_settle_packets());
    let dropped = terminal.drop_pending_asset_packets();
    assert_eq!(
        dropped,
        asset_packets.len(),
        "settle-queue OP_ASSET_* packets must be dropped before deferred draws flush"
    );
    assert!(
        terminal.has_pending_settle_packets(),
        "deferred draw packets must remain after dropping asset packets"
    );
    let flushed = terminal.flush_settled(300)?;
    assert_eq!(flushed, draw_packets.len());
    Ok(())
}

#[test]
fn tier3_mute_emits_stop_and_mute_wire_packets_and_release_unmutes() -> TestResult {
    let (mut broker, _) = virtual_broker(0, 64 * 1024)?;
    let _ = broker.advance_ms(300);
    let tone = broker.tone(&ToneRequestParams {
        freq_hz: 1000,
        duration_ms: 100,
        duty: Some(50),
        volume: Some(100),
    })?;
    assert!(tone.dispatched);
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert!(snap.audio_active);
    assert!(!snap.audio_muted);

    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: LeaseTier::Overlay.as_u8(),
        owner_id: "speak".into(),
        owner_pid: 42,
        pidversion: 1,
        ttl_ms: 5_000,
        audio_policy: AudioPolicy::Mute,
    })?;
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert!(snap.audio_muted, "Tier 3 mute must reach the terminal wire");
    assert!(
        !snap.audio_active,
        "in-flight virtual audio must silence on mute"
    );
    assert_eq!(snap.last_opcode, Some(OP_AUDIO_SET_MUTE));

    let _ = broker.lease_release(&LeaseReleaseParams {
        lease_id: lease.lease_id,
        owner_id: "speak".into(),
    })?;
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert!(!snap.audio_muted);
    assert!(
        !snap.audio_active,
        "release must not replay suppressed audio"
    );
    Ok(())
}

#[test]
fn two_key_press_within_40ms_emits_raw_edges_without_broker_chord() -> TestResult {
    let (mut broker, _) = virtual_broker(1_000, 64 * 1024)?;
    let inject = broker.inject(&InjectBatchParams {
        surface: Some("hw".into()),
        events: vec![
            InjectEvent::HardwareKey {
                key_id: "k1".into(),
                pressed: true,
            },
            InjectEvent::AdvanceMs { ms: 40 },
            InjectEvent::HardwareKey {
                key_id: "k2".into(),
                pressed: true,
            },
        ],
        extra: Map::new(),
    })?;
    assert_eq!(inject.events_emitted.len(), 2);
    assert!(inject.events_emitted.iter().all(|ev| ev.chord.is_none()));
    assert_eq!(inject.events_emitted[1].active_keys, vec!["k1", "k2"]);
    Ok(())
}

#[test]
fn terminal_reconnect_resyncs_cached_assets_before_blit() -> TestResult {
    let (mut broker, _) = virtual_broker(0, 64 * 1024)?;
    let _ = broker.advance_ms(300);
    let pixels = vec![rgb8_to_rgb565(0, 255, 0); 4];
    let digest = compute_asset_blake3(2, 2, &pixels);
    let _ = broker.asset_upload(AssetUploadParams {
        width: 2,
        height: 2,
        pixels_rgb565: pixels,
    })?;
    broker.terminal_mut().set_virtual_connected(false);
    let _ = broker.tick(Duration::ZERO)?;
    broker.terminal_mut().set_virtual_connected(true);
    let _ = broker.tick(Duration::ZERO)?;
    let _ = broker.advance_ms(300);
    let _ = broker.tick(Duration::ZERO)?;
    let snap = broker
        .terminal()
        .virtual_snapshot()
        .ok_or("expected virtual terminal")?;
    assert!(snap.psram_digests.contains(&digest));
    Ok(())
}

fn workspace_owo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/owo")
}

fn handshake_hw_client(
    sock_path: &Path,
) -> Result<CtlClient<std::os::unix::net::UnixStream>, Box<dyn std::error::Error>> {
    let mut client = CtlClient::connect(sock_path, Duration::from_secs(5))?;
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
            instance_id: format!("parity-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    for _ in 0..40 {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String(HW_SERVICE_ID.to_owned()));
        let res = client.call("service.discover", params)?;
        if res
            .get("products")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|p| {
                    p.get("service_id").and_then(Value::as_str) == Some("hw")
                        && p.get("online").and_then(Value::as_bool) == Some(true)
                })
            })
        {
            return Ok(client);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err("hw service must register online on owod".into())
}

fn call_hw_action(
    cli: &mut CtlClient<std::os::unix::net::UnixStream>,
    action: &str,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let sc = ServiceCallParams {
        service_id: "hw".into(),
        action: action.to_owned(),
        arguments,
        timeout_ms: Some(5_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let map: Map<String, Value> = serde_json::from_value(serde_json::to_value(&sc)?)?;
    Ok(cli.call("service.call", map)?)
}

#[test]
fn tier5_isolated_hub_replays_upload_blit_mute_and_raw_inject() -> TestResult {
    let tmp = unique_tmp_dir("t5wire")?;
    let _cleanup = DirCleanup(tmp.clone());
    let sock_path = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(ManualClock::new(10_000));
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    let _ = broker_inner.advance_ms(300);
    let broker_arc = Arc::new(Mutex::new(broker_inner));
    let shutdown = Arc::new(AtomicBool::new(false));
    let svc_sock = sock_path.clone();
    let svc_broker = Arc::clone(&broker_arc);
    let svc_shutdown = Arc::clone(&shutdown);
    let svc_thread = thread::spawn(move || {
        let _ = run_owod_service_loop(&svc_sock, svc_broker, svc_shutdown);
    });

    let mut client = handshake_hw_client(&sock_path)?;
    let sim_bridge = Arc::new(SimWindowBridge::new_client());
    let sim_stop = Arc::new(AtomicBool::new(false));
    let sim_thread = {
        let sock = sock_path.clone();
        let br = Arc::clone(&sim_bridge);
        let st = Arc::clone(&sim_stop);
        thread::spawn(move || run_sim_attach_client_loop(&sock, br, st))
    };
    for _ in 0..80 {
        if sim_bridge.is_available() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(sim_bridge.is_available(), "sim-attach must attach via SHM");
    let pid = std::process::id().max(1);
    let red = rgb8_to_rgb565(255, 0, 0);
    let pixels = vec![red; 16];
    let digest = compute_asset_blake3(4, 4, &pixels);

    let mut upload_args = Map::new();
    upload_args.insert("width".into(), json!(4));
    upload_args.insert("height".into(), json!(4));
    upload_args.insert("pixels_rgb565".into(), json!(pixels));
    let upload = call_hw_action(&mut client, "asset_upload", upload_args)?;
    assert_eq!(
        upload.get("asset_blake3").and_then(Value::as_str),
        Some(digest.as_str())
    );
    let packets_after_upload = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .terminal()
        .packets_sent();
    assert!(packets_after_upload > 0, "upload must stream PSRAM packets");

    let mut acq = Map::new();
    acq.insert("tier".into(), json!(2));
    acq.insert("owner_id".into(), json!("t5-blit"));
    acq.insert("owner_pid".into(), json!(pid));
    acq.insert("pidversion".into(), json!(1));
    acq.insert("ttl_ms".into(), json!(30_000));
    let lease = call_hw_action(&mut client, "lease_acquire", acq)?;
    let lease_id = lease
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or("lease_id")?
        .to_owned();
    let mut draw_args = Map::new();
    draw_args.insert("lease_id".into(), json!(lease_id));
    draw_args.insert(
        "commands".into(),
        json!([
            { "op": "clear", "color_rgb565": 0 },
            { "op": "blit_asset", "asset_blake3": digest, "x": 10, "y": 12 },
            { "op": "present" }
        ]),
    );
    let draw = call_hw_action(&mut client, "draw", draw_args)?;
    assert_eq!(draw.get("visible").and_then(Value::as_bool), Some(true));
    let snap = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .terminal()
        .virtual_snapshot()
        .ok_or("virtual terminal")?;
    assert!(snap.psram_digests.contains(&digest));
    assert_eq!(snap.sample_pixel, Some(red));

    let mut tone_args = Map::new();
    tone_args.insert("freq_hz".into(), json!(1000));
    tone_args.insert("duration_ms".into(), json!(100));
    let _ = call_hw_action(&mut client, "tone", tone_args)?;
    let mut mute_acq = Map::new();
    mute_acq.insert("tier".into(), json!(3));
    mute_acq.insert("owner_id".into(), json!("speak"));
    mute_acq.insert("owner_pid".into(), json!(pid));
    mute_acq.insert("pidversion".into(), json!(1));
    mute_acq.insert("ttl_ms".into(), json!(5_000));
    mute_acq.insert("audio_policy".into(), json!("mute"));
    let mute_lease = call_hw_action(&mut client, "lease_acquire", mute_acq)?;
    let mute_id = mute_lease
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or("mute lease")?
        .to_owned();
    let snap = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .terminal()
        .virtual_snapshot()
        .ok_or("virtual terminal")?;
    assert!(snap.audio_muted);
    assert!(!snap.audio_active);
    let mut rel = Map::new();
    rel.insert("lease_id".into(), json!(mute_id));
    rel.insert("owner_id".into(), json!("speak"));
    let _ = call_hw_action(&mut client, "lease_release", rel)?;

    let mut inj = Map::new();
    inj.insert("surface".into(), json!("hw"));
    inj.insert(
        "events".into(),
        json!([
            { "kind": "hardware_key", "key_id": "k1", "pressed": true },
            { "kind": "advance_ms", "ms": 40 },
            { "kind": "hardware_key", "key_id": "k2", "pressed": true }
        ]),
    );
    let inj_res = call_hw_action(&mut client, "inject", inj)?;
    let events = inj_res
        .get("events_emitted")
        .and_then(Value::as_array)
        .ok_or("events")?;
    assert_eq!(events.len(), 2);
    assert!(events
        .iter()
        .all(|ev| ev.get("chord").is_none() || ev.get("chord") == Some(&Value::Null)));

    let count_before_k3 = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .pad()
        .events_emitted();
    sim_bridge.push_key_click(PadKey::K3);
    let mut saw_k3 = false;
    for _ in 0..40 {
        let count = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .pad()
            .events_emitted();
        if count >= count_before_k3 + 2 {
            saw_k3 = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_k3, "simulator K3 click must reach the pad owner");
    sim_stop.store(true, Ordering::Release);
    sim_bridge.request_shutdown();
    sim_thread.join().map_err(|_| "sim thread panicked")??;

    let owo_bin = workspace_owo_bin();
    if owo_bin.exists() {
        let inject_json = json!({
            "surface": "hw",
            "events": [
                { "kind": "hardware_key", "key_id": "k1", "pressed": true },
                { "kind": "advance_ms", "ms": 20 },
                { "kind": "hardware_key", "key_id": "k2", "pressed": true }
            ]
        })
        .to_string();
        let cli = Command::new(&owo_bin)
            .env("OWO_CTL_SOCK", &sock_path)
            .env("OWO_HOME", &tmp)
            .args(["hw", "inject", "--json", &inject_json])
            .output()?;
        assert!(
            cli.status.success(),
            "CLI hw inject failed: {}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let cli_json: Value = serde_json::from_slice(&cli.stdout)?;
        let cli_events = cli_json
            .get("events_emitted")
            .and_then(Value::as_array)
            .ok_or("CLI inject missing events_emitted")?;
        assert_eq!(cli_events.len(), 2);
        assert!(cli_events
            .iter()
            .all(|ev| ev.get("chord").is_none() || ev.get("chord") == Some(&Value::Null)));

        let mut mcp = Command::new(&owo_bin)
            .env("OWO_CTL_SOCK", &sock_path)
            .env("OWO_HOME", &tmp)
            .arg("mcp")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = mcp.stdin.take() {
            use std::io::Write;
            writeln!(
                stdin,
                "{}",
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"owo_hw_inject","arguments":{
                    "surface": "hw",
                    "events": [
                        { "kind": "hardware_key", "key_id": "k3", "pressed": true }
                    ]
                }}})
            )?;
        }
        let mcp_out = mcp.wait_with_output()?;
        let mcp_text = String::from_utf8_lossy(&mcp_out.stdout);
        assert!(
            mcp_text.contains("k3") && !mcp_text.contains("\"chord\":["),
            "MCP hw inject must emit a raw k3 edge: {mcp_text} stderr={}",
            String::from_utf8_lossy(&mcp_out.stderr)
        );
    }

    shutdown.store(true, Ordering::Release);
    drop(client);
    server.stop();
    let _ = svc_thread.join();
    Ok(())
}

#[test]
fn issue_586_hw_broker_reports_input_monitoring_when_auth_is_online() -> TestResult {
    let tmp = unique_tmp_dir("hw-auth-report")?;
    let _cleanup = DirCleanup(tmp.clone());
    let sock_path = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let db_path = tmp.join("authd").join("authd.db");
    fs::create_dir_all(tmp.join("authd"))?;
    let (store, _) = owo_authd::AuthStore::open(&db_path)?;
    let auth_svc = owo_authd::AuthService::new(
        store,
        owo_authd::MemoryKeychainBackend::new(),
        owo_authd::AuthConfig::default(),
    );
    let mut daemon = owo_authd::AuthDaemon::connect(&sock_path, Duration::from_secs(2), auth_svc)?;
    let auth_stop = Arc::new(AtomicBool::new(false));
    let auth_stop_bg = Arc::clone(&auth_stop);
    let auth_thread = thread::spawn(move || daemon.run_until(&auth_stop_bg));

    let clock = Arc::new(ManualClock::new(10_000));
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock) as Arc<dyn owo_ctl::Clock + Send + Sync>,
    )?;
    let _ = broker_inner.advance_ms(300);
    let broker_arc = Arc::new(Mutex::new(broker_inner));
    let hw_stop = Arc::new(AtomicBool::new(false));
    let hw_stop_bg = Arc::clone(&hw_stop);
    let hw_broker = Arc::clone(&broker_arc);
    let hw_sock = sock_path.clone();
    let hw_thread = thread::spawn(move || run_owod_service_loop(&hw_sock, hw_broker, hw_stop_bg));

    let mut client = CtlClient::connect(&sock_path, Duration::from_secs(5))?;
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
            instance_id: format!("hw-auth-report-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;

    let mut reported = false;
    for _ in 0..80 {
        let mut args = Map::new();
        args.insert("host_id".into(), json!("local"));
        args.insert("bundle_id".into(), json!("dev.owo.hw-broker"));
        let mut call = Map::new();
        call.insert("service_id".into(), json!("auth"));
        call.insert("action".into(), json!("perm_list"));
        call.insert("arguments".into(), Value::Object(args));
        if let Ok(res) = client.call("service.call", call) {
            if res
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("bundle_id").and_then(Value::as_str) == Some("dev.owo.hw-broker")
                            && item.get("permission").and_then(Value::as_str)
                                == Some("input_monitoring")
                    })
                })
            {
                reported = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }

    hw_stop.store(true, Ordering::Release);
    auth_stop.store(true, Ordering::Release);
    drop(client);
    server.stop();
    let _ = hw_thread.join();
    let _ = auth_thread.join();
    assert!(
        reported,
        "hw-broker must report input_monitoring to authd when auth is online"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Issue #627: DisplayFrameStream SHM zero-copy delivery, 0 Hz idle wakeup ceiling,
// fail-closed SCM_RIGHTS FD draining, disconnect/reconnect key reset, and 60 fps soak.
// ---------------------------------------------------------------------------

fn count_tmp_sim_attach_pngs() -> usize {
    let Ok(entries) = fs::read_dir("/tmp") else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("owo-hw-sim-attach-") && name.ends_with(".png"))
        })
        .count()
}

#[test]
fn display_frame_stream_shm_delivers_frames_standby_hud_and_zero_tmp_png_or_polls() -> TestResult {
    let tmp = unique_tmp_dir("shm-ac1")?;
    let _cleanup = DirCleanup(tmp.clone());
    let sock_path = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(owo_ctl::UptimeClock::new());
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker_inner.advance_ms(USB_SETTLE_DELAY_MS + 10);
    let broker_arc = Arc::new(Mutex::new(broker_inner));

    let broker_wake = WakePipe::new()?;
    let broker_waker = broker_wake.waker();
    let broker_wake_fd = broker_wake.read_fd();
    let broker_stop = Arc::new(AtomicBool::new(false));
    let broker_thread = {
        let sock = sock_path.clone();
        let brk = Arc::clone(&broker_arc);
        let st = Arc::clone(&broker_stop);
        thread::spawn(move || run_owod_service_loop_with_wake(&sock, brk, &st, Some(broker_wake_fd)))
    };

    let mut admin = handshake_hw_client(&sock_path)?;
    let tmp_pngs_before = count_tmp_sim_attach_pngs();

    let sim_wake = WakePipe::new()?;
    let sim_waker = sim_wake.waker();
    let sim_wake_fd = sim_wake.read_fd();
    let sim_stop = Arc::new(AtomicBool::new(false));
    let sim_bridge = Arc::new(SimWindowBridge::new_client());
    let sim_thread = {
        let sock = sock_path.clone();
        let br = Arc::clone(&sim_bridge);
        let st = Arc::clone(&sim_stop);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(sim_wake_fd), None)
                .map(|_| ())
        })
    };

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        let viewers = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count();
        if sim_bridge.is_available() && viewers == 1 && sim_bridge.frame_seq() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(sim_bridge.is_available());
    assert!(
        sim_bridge.frame_seq() >= 2,
        "initial standby HUD frame must land over SHM on attach"
    );
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count(),
        1
    );

    // `hw.sim` reports sim_window_active == true derived from live DisplayFrameStream viewer.
    let mut no_launch = Map::new();
    no_launch.insert("launch".into(), Value::Bool(false));
    let sim_meta = call_hw_action(&mut admin, "sim", no_launch)?;
    assert_eq!(
        sim_meta.get("sim_window_active").and_then(Value::as_bool),
        Some(true)
    );

    // Acquire Tier 0 lease + wait for the asynchronous standby_hud: true -> false SHM frame
    // to settle so its doorbell cannot satisfy the `hw.draw` frame_seq wait below.
    let pid = std::process::id().max(1);
    let seq_before_lease = sim_bridge.frame_seq();
    let mut acq = Map::new();
    acq.insert("tier".into(), json!(0));
    acq.insert("owner_id".into(), json!("ac1-owner"));
    acq.insert("owner_pid".into(), json!(pid));
    acq.insert("pidversion".into(), json!(1));
    acq.insert("ttl_ms".into(), json!(30_000));
    let lease = call_hw_action(&mut admin, "lease_acquire", acq)?;
    let lease_id = lease
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or("missing lease_id")?
        .to_owned();
    let lease_settle_deadline = std::time::Instant::now() + Duration::from_millis(500);
    while sim_bridge.frame_seq() == seq_before_lease
        && std::time::Instant::now() < lease_settle_deadline
    {
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        sim_bridge.frame_seq() > seq_before_lease,
        "lease_acquire must publish the active framebuffer transition over SHM"
    );

    // Draw known RGB565 fill + DrawText + Present; verify <50 ms delivery.
    let coral = rgb8_to_rgb565(240, 96, 64);
    let expected_coral = owo_hw_broker::rgb565_to_rgba8(coral);
    let seq_before_draw = sim_bridge.frame_seq();
    let mut draw_args = Map::new();
    draw_args.insert("lease_id".into(), json!(lease_id));
    draw_args.insert(
        "commands".into(),
        json!([
            { "op": "clear", "color_rgb565": coral },
            { "op": "draw_text", "x": 16, "y": 16, "text": "SHM ZERO COPY", "color_rgb565": 65535, "scale": 2 },
            { "op": "present" }
        ]),
    );
    let _ = call_hw_action(&mut admin, "draw", draw_args)?;
    let t0 = std::time::Instant::now();
    while sim_bridge.frame_seq() == seq_before_draw && t0.elapsed() < Duration::from_millis(500) {
        thread::sleep(Duration::from_millis(1));
    }
    let draw_latency = t0.elapsed();
    assert!(
        sim_bridge.frame_seq() > seq_before_draw,
        "hw.draw frame did not arrive over SHM within 500 ms"
    );
    let coral_rgba = sim_bridge
        .snapshot_rgba()
        .ok_or("expected coral snapshot over SHM")?;
    assert_eq!(
        &coral_rgba[0..4],
        &expected_coral,
        "expected coral pixel (0,0) over SHM"
    );
    assert!(
        draw_latency < Duration::from_millis(50),
        "SHM frame delivery latency {draw_latency:?} exceeded 50 ms budget"
    );

    // Release lease -> standby HUD returns over SHM within <50 ms.
    let expected_standby = owo_hw_broker::sim_window::render_standby_hud_rgba();
    let seq_before_rel = sim_bridge.frame_seq();
    let mut rel = Map::new();
    rel.insert("lease_id".into(), json!(lease_id));
    rel.insert("owner_id".into(), json!("ac1-owner"));
    let _ = call_hw_action(&mut admin, "lease_release", rel)?;
    let t_rel = std::time::Instant::now();
    while sim_bridge.frame_seq() == seq_before_rel && t_rel.elapsed() < Duration::from_millis(500) {
        thread::sleep(Duration::from_millis(1));
    }
    let release_latency = t_rel.elapsed();
    assert!(
        sim_bridge.frame_seq() > seq_before_rel,
        "lease_release standby HUD did not arrive over SHM within 500 ms"
    );
    let standby_rgba = sim_bridge
        .snapshot_rgba()
        .ok_or("expected standby HUD snapshot over SHM")?;
    assert_eq!(
        standby_rgba, expected_standby,
        "lease release must restore standby HUD over SHM"
    );
    assert!(
        release_latency < Duration::from_millis(50),
        "standby HUD return latency {release_latency:?} exceeded 50 ms budget"
    );

    // Zero /tmp/owo-hw-sim-attach-*.png files created, zero hw.status / hw.capture poll RPCs!
    assert_eq!(
        count_tmp_sim_attach_pngs(),
        tmp_pngs_before,
        "DisplayFrameStream SHM must create 0 /tmp/owo-hw-sim-attach-*.png files"
    );
    {
        let guard = broker_arc.lock().map_err(|_| "lock poisoned")?;
        assert_eq!(
            guard.status_rpc_count(),
            0,
            "steady-state --sim-attach must issue 0 hw.status poll RPCs"
        );
        assert_eq!(
            guard.capture_rpc_count(),
            0,
            "steady-state --sim-attach must issue 0 hw.capture poll RPCs"
        );
    }

    sim_stop.store(true, Ordering::Release);
    sim_waker.wake()?;
    sim_thread.join().map_err(|_| "sim thread panicked")??;
    broker_stop.store(true, Ordering::Release);
    broker_waker.wake()?;
    broker_thread
        .join()
        .map_err(|_| "broker thread panicked")??;
    drop(admin);
    server.stop();
    Ok(())
}

#[test]
fn zero_hz_idle_broker_and_sim_attach_wake_strictly_on_draw_and_key() -> TestResult {
    let tmp = unique_tmp_dir("shm-ac2")?;
    let _cleanup = DirCleanup(tmp.clone());
    let sock_path = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(owo_ctl::UptimeClock::new());
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker_inner.advance_ms(USB_SETTLE_DELAY_MS + 10);
    let broker_wakeups = broker_inner.session_wakeups_handle();
    let broker_arc = Arc::new(Mutex::new(broker_inner));

    let broker_wake = WakePipe::new()?;
    let broker_waker = broker_wake.waker();
    let broker_wake_fd = broker_wake.read_fd();
    let broker_stop = Arc::new(AtomicBool::new(false));
    let broker_thread = {
        let sock = sock_path.clone();
        let brk = Arc::clone(&broker_arc);
        let st = Arc::clone(&broker_stop);
        thread::spawn(move || run_owod_service_loop_with_wake(&sock, brk, &st, Some(broker_wake_fd)))
    };

    let mut admin = handshake_hw_client(&sock_path)?;
    let pid = std::process::id().max(1);
    let mut acq = Map::new();
    acq.insert("tier".into(), json!(0));
    acq.insert("owner_id".into(), json!("ac2-owner"));
    acq.insert("owner_pid".into(), json!(pid));
    acq.insert("pidversion".into(), json!(1));
    acq.insert("ttl_ms".into(), json!(30_000));
    let lease = call_hw_action(&mut admin, "lease_acquire", acq)?;
    let lease_id = lease
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or("missing lease_id")?
        .to_owned();

    let sim_wake = WakePipe::new()?;
    let sim_waker = sim_wake.waker();
    let sim_wake_fd = sim_wake.read_fd();
    let sim_stop = Arc::new(AtomicBool::new(false));
    let sim_wakeups = Arc::new(AtomicU64::new(0));
    let sim_bridge = Arc::new(SimWindowBridge::new_client());
    let sim_thread = {
        let sock = sock_path.clone();
        let br = Arc::clone(&sim_bridge);
        let st = Arc::clone(&sim_stop);
        let cnt = Arc::clone(&sim_wakeups);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(sim_wake_fd), Some(&cnt))
                .map(|_| ())
        })
    };

    let attach_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < attach_deadline {
        if sim_bridge.is_available() && sim_bridge.frame_seq() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(sim_bridge.is_available());
    assert!(
        sim_bridge.frame_seq() >= 2,
        "initial active frame must land over SHM on attach"
    );
    // Wait until initial attach notifications finish draining before sampling the 2-second idle window.
    let settle_deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        let b0 = broker_wakeups.load(Ordering::Acquire);
        let s0 = sim_wakeups.load(Ordering::Acquire);
        thread::sleep(Duration::from_millis(80));
        if (broker_wakeups.load(Ordering::Acquire) == b0
            && sim_wakeups.load(Ordering::Acquire) == s0)
            || std::time::Instant::now() >= settle_deadline
        {
            break;
        }
    }

    let broker_before = broker_wakeups.load(Ordering::Acquire);
    let sim_before = sim_wakeups.load(Ordering::Acquire);
    thread::sleep(Duration::from_secs(2));
    let broker_after = broker_wakeups.load(Ordering::Acquire);
    let sim_after = sim_wakeups.load(Ordering::Acquire);
    assert_eq!(
        broker_after - broker_before,
        0,
        "idle owo-hw-broker reactor must record 0 wakeups over 2-second idle window (before={broker_before}, after={broker_after})"
    );
    assert_eq!(
        sim_after - sim_before,
        0,
        "idle --sim-attach reactor must record 0 wakeups over 2-second idle window (before={sim_before}, after={sim_after})"
    );

    // 1. Single hw.draw wakes --sim-attach within <50 ms.
    let lime = rgb8_to_rgb565(80, 220, 120);
    let expected_lime = owo_hw_broker::rgb565_to_rgba8(lime);
    let seq_before_draw = sim_bridge.frame_seq();
    let mut draw_args = Map::new();
    draw_args.insert("lease_id".into(), json!(lease_id));
    draw_args.insert(
        "commands".into(),
        json!([
            { "op": "clear", "color_rgb565": lime },
            { "op": "present" }
        ]),
    );
    let _ = call_hw_action(&mut admin, "draw", draw_args)?;
    let t_draw = std::time::Instant::now();
    while sim_bridge.frame_seq() == seq_before_draw && t_draw.elapsed() < Duration::from_millis(500)
    {
        thread::sleep(Duration::from_millis(1));
    }
    let draw_wake_latency = t_draw.elapsed();
    let lime_rgba = sim_bridge
        .snapshot_rgba()
        .ok_or("expected lime snapshot over SHM")?;
    assert_eq!(
        &lime_rgba[0..4],
        &expected_lime,
        "hw.draw must wake idle --sim-attach over SHM"
    );
    assert!(
        draw_wake_latency < Duration::from_millis(50),
        "draw wakeup latency {draw_wake_latency:?} exceeded 50 ms budget"
    );

    // 2. K2 press + release wakes broker within <50 ms.
    let pad_before = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .pad()
        .events_emitted();
    let t_key = std::time::Instant::now();
    assert!(sim_bridge.push_key_event(PadKey::K2, true));
    assert!(sim_bridge.push_key_event(PadKey::K2, false));
    let mut key_latency = None;
    while t_key.elapsed() < Duration::from_millis(250) {
        let pad_now = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .pad()
            .events_emitted();
        if pad_now >= pad_before + 2 {
            key_latency = Some(t_key.elapsed());
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    let key_latency = key_latency.ok_or("K2 press/release must wake idle broker immediately")?;
    assert!(
        key_latency < Duration::from_millis(50),
        "K2 key wakeup latency {key_latency:?} exceeded 50 ms budget"
    );

    sim_stop.store(true, Ordering::Release);
    sim_waker.wake()?;
    sim_thread.join().map_err(|_| "sim thread panicked")??;
    broker_stop.store(true, Ordering::Release);
    broker_waker.wake()?;
    broker_thread
        .join()
        .map_err(|_| "broker thread panicked")??;
    drop(admin);
    server.stop();
    Ok(())
}

#[test]
fn malformed_and_non_shm_stream_open_drains_fds_and_disconnect_reconnect_resets_keys() -> TestResult {
    let tmp = unique_tmp_dir("shm-ac4")?;
    let _cleanup = DirCleanup(tmp.clone());
    let sock_path = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(owo_ctl::UptimeClock::new());
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker_inner.advance_ms(USB_SETTLE_DELAY_MS + 10);
    let broker_arc = Arc::new(Mutex::new(broker_inner));

    let broker_wake = WakePipe::new()?;
    let broker_waker = broker_wake.waker();
    let broker_wake_fd = broker_wake.read_fd();
    let broker_stop = Arc::new(AtomicBool::new(false));
    let broker_thread = {
        let sock = sock_path.clone();
        let brk = Arc::clone(&broker_arc);
        let st = Arc::clone(&broker_stop);
        thread::spawn(move || run_owod_service_loop_with_wake(&sock, brk, &st, Some(broker_wake_fd)))
    };

    let mut admin = handshake_hw_client(&sock_path)?;

    // Attach one legitimate simulator viewer.
    let sim_wake = WakePipe::new()?;
    let sim_wake_fd = sim_wake.read_fd();
    let sim_stop = Arc::new(AtomicBool::new(false));
    let sim_bridge = Arc::new(SimWindowBridge::new_client());
    let sim_thread = {
        let sock = sock_path.clone();
        let br = Arc::clone(&sim_bridge);
        let st = Arc::clone(&sim_stop);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(sim_wake_fd), None)
                .map(|_| ())
        })
    };
    let attach_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < attach_deadline {
        if sim_bridge.is_available()
            && broker_arc
                .lock()
                .map_err(|_| "lock poisoned")?
                .display_stream_count()
                == 1
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(sim_bridge.is_available());

    // Hold K1 down in the attached simulator viewer before sending malformed stream.open calls.
    assert!(sim_bridge.push_key_event(PadKey::K1, true));
    assert_eq!(sim_bridge.pressed_mask(), PadKey::K1.bit());
    let key_deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < key_deadline {
        if broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .pad()
            .events_emitted()
            >= 1
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    // Open a separate SCM_RIGHTS-capable client to send malformed/non-shm stream.open requests.
    let pid = std::process::id().max(1);
    let mut attacker = owo_ctl::DaemonHost::connect(
        &sock_path,
        Duration::from_secs(5),
        &owo_ctl::PeerAuthPolicy::default(),
        &HelloParams {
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
                instance_id: format!("ac4-probe-{pid}"),
            },
            capabilities: vec!["commands".into(), "streams".into()],
            features: vec![FEATURE_SCM_RIGHTS.into()],
            required_features: Vec::new(),
        },
        owo_ctl::SyncCursor::new(),
    )?;

    // Acquire a Tier 0 lease so we can verify hw.draw continuity after every rejected stream.open.
    let mut acq = Map::new();
    acq.insert("tier".into(), json!(0));
    acq.insert("owner_id".into(), json!("ac4-owner"));
    acq.insert("owner_pid".into(), json!(pid));
    acq.insert("pidversion".into(), json!(1));
    acq.insert("ttl_ms".into(), json!(30_000));
    let lease = call_hw_action(&mut admin, "lease_acquire", acq)?;
    let lease_id = lease
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or("missing lease_id")?
        .to_owned();

    let bad_requests = [
        // 1. Non-shm socketpair stream.open (requires draining S_IFSOCK SCM_RIGHTS FD).
        (
            StreamOpenParams {
                service_id: HW_SERVICE_ID.to_owned(),
                purpose: DISPLAY_STREAM_PURPOSE.to_owned(),
                transports: vec![StreamTransport::Fd],
                fd_kind: Some(StreamFdKind::Socket),
                max_bytes: None,
                host_id: None,
                extra: Map::new(),
            },
            Some(StreamFdKind::Socket),
        ),
        // 2. Wrong-purpose shm stream.open (requires draining S_IFREG unlinked SHM FD).
        (
            StreamOpenParams {
                service_id: HW_SERVICE_ID.to_owned(),
                purpose: "hw.wrong_purpose".to_owned(),
                transports: vec![StreamTransport::Shm],
                fd_kind: Some(StreamFdKind::Shm),
                max_bytes: Some(4_096),
                host_id: None,
                extra: Map::new(),
            },
            Some(StreamFdKind::Shm),
        ),
        // 3. Undersized shm stream.open with valid purpose (< 1,080,028 B).
        (
            StreamOpenParams {
                service_id: HW_SERVICE_ID.to_owned(),
                purpose: DISPLAY_STREAM_PURPOSE.to_owned(),
                transports: vec![StreamTransport::Shm],
                fd_kind: Some(StreamFdKind::Shm),
                max_bytes: Some(256),
                host_id: None,
                extra: Map::new(),
            },
            Some(StreamFdKind::Shm),
        ),
        // 4. Unsupported inband stream.open (no SCM_RIGHTS FD attached).
        (
            StreamOpenParams {
                service_id: HW_SERVICE_ID.to_owned(),
                purpose: DISPLAY_STREAM_PURPOSE.to_owned(),
                transports: vec![StreamTransport::Inband],
                fd_kind: None,
                max_bytes: None,
                host_id: None,
                extra: Map::new(),
            },
            None,
        ),
    ];

    for (idx, (req, expected_caller_fd)) in bad_requests.into_iter().enumerate() {
        let req_map: Map<String, Value> = serde_json::from_value(serde_json::to_value(&req)?)?;
        let _ = attacker.call("stream.open", req_map)?;
        if let Some(kind) = expected_caller_fd {
            let raw_fd = attacker.raw_fd().ok_or("missing attacker fd")?;
            let _ = owo_ctl::drain_stream_fd(raw_fd, kind)?;
        }
        // Subsequent hw.status and hw.draw MUST succeed cleanly with zero frame desync!
        let st = call_hw_action(&mut admin, "status", Map::new())?;
        assert_eq!(st.get("service_id").and_then(Value::as_str), Some("hw"));
        let mut draw_args = Map::new();
        draw_args.insert("lease_id".into(), json!(lease_id));
        draw_args.insert(
            "commands".into(),
            json!([
                { "op": "clear", "color_rgb565": (idx as u16).saturating_add(10) },
                { "op": "present" }
            ]),
        );
        let dr = call_hw_action(&mut admin, "draw", draw_args)?;
        assert_eq!(dr.get("visible").and_then(Value::as_bool), Some(true));
        assert_eq!(
            broker_arc
                .lock()
                .map_err(|_| "lock poisoned")?
                .display_stream_count(),
            1,
            "rejected stream.open #{idx} must not leak viewer slots"
        );
    }

    // Abruptly tear down `owod` hub while viewer holds K1 -> viewer clears pressed_mask,
    // drops queued keys, marks available = false, and broker clears viewers cleanly!
    drop(attacker);
    drop(admin);
    server.stop();

    sim_thread.join().map_err(|_| "sim thread panicked")??;
    assert!(!sim_bridge.is_available());
    assert_eq!(sim_bridge.pressed_mask(), 0);
    assert!(!sim_bridge.has_pending_keys());
    // Offline key presses are rejected and never queued for replay on reconnect.
    assert!(!sim_bridge.push_key_event(PadKey::K2, true));
    assert!(!sim_bridge.has_pending_keys());

    // Restart a fresh `owod` hub on the same socket -> broker & sim-attach reconnect cleanly
    // without replaying stale offline keys!
    let pad_before_reconnect = broker_arc
        .lock()
        .map_err(|_| "lock poisoned")?
        .pad()
        .events_emitted();
    let hub2 = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server2 = HubServer::bind(&sock_path, hub2)?;
    let mut admin2 = handshake_hw_client(&sock_path)?;

    let sim_wake2 = WakePipe::new()?;
    let sim_waker2 = sim_wake2.waker();
    let sim_wake_fd2 = sim_wake2.read_fd();
    let sim_stop2 = Arc::new(AtomicBool::new(false));
    let sim_thread2 = {
        let sock = sock_path.clone();
        let br = Arc::clone(&sim_bridge);
        let st = Arc::clone(&sim_stop2);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(sim_wake_fd2), None)
                .map(|_| ())
        })
    };
    let reconn_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < reconn_deadline {
        if sim_bridge.is_available()
            && broker_arc
                .lock()
                .map_err(|_| "lock poisoned")?
                .display_stream_count()
                == 1
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(sim_bridge.is_available());
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .pad()
            .events_emitted(),
        pad_before_reconnect,
        "reconnect must not replay stale offline keys"
    );
    let _ = call_hw_action(&mut admin2, "status", Map::new())?;

    sim_stop2.store(true, Ordering::Release);
    sim_waker2.wake()?;
    sim_thread2.join().map_err(|_| "sim2 thread panicked")??;
    broker_stop.store(true, Ordering::Release);
    broker_waker.wake()?;
    broker_thread
        .join()
        .map_err(|_| "broker thread panicked")??;
    drop(admin2);
    server2.stop();
    Ok(())
}

#[test]
fn soak_60fps_draw_burst_concurrent_viewers_and_owod_restart_reconnect() -> TestResult {
    let tmp = unique_tmp_dir("shm-soak")?;
    let _cleanup = DirCleanup(tmp.clone());
    let sock_path = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let clock = Arc::new(owo_ctl::UptimeClock::new());
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker_inner.advance_ms(USB_SETTLE_DELAY_MS + 10);
    let broker_arc = Arc::new(Mutex::new(broker_inner));

    let broker_wake = WakePipe::new()?;
    let broker_waker = broker_wake.waker();
    let broker_wake_fd = broker_wake.read_fd();
    let broker_stop = Arc::new(AtomicBool::new(false));
    let broker_thread = {
        let sock = sock_path.clone();
        let brk = Arc::clone(&broker_arc);
        let st = Arc::clone(&broker_stop);
        thread::spawn(move || run_owod_service_loop_with_wake(&sock, brk, &st, Some(broker_wake_fd)))
    };

    let mut admin = handshake_hw_client(&sock_path)?;
    let pid = std::process::id().max(1);
    let mut acq = Map::new();
    acq.insert("tier".into(), json!(0));
    acq.insert("owner_id".into(), json!("soak-owner"));
    acq.insert("owner_pid".into(), json!(pid));
    acq.insert("pidversion".into(), json!(1));
    acq.insert("ttl_ms".into(), json!(30_000));
    let lease = call_hw_action(&mut admin, "lease_acquire", acq)?;
    let lease_id = lease
        .get("lease_id")
        .and_then(Value::as_str)
        .ok_or("missing lease_id")?
        .to_owned();

    // Attach viewer 1 for the entire 60-frame burst.
    let v1_wake = WakePipe::new()?;
    let v1_waker = v1_wake.waker();
    let v1_wake_fd = v1_wake.read_fd();
    let v1_stop = Arc::new(AtomicBool::new(false));
    let v1_bridge = Arc::new(SimWindowBridge::new_client());
    let v1_thread = {
        let sock = sock_path.clone();
        let br = Arc::clone(&v1_bridge);
        let st = Arc::clone(&v1_stop);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(v1_wake_fd), None)
                .map(|_| ())
        })
    };
    let v1_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !v1_bridge.is_available() && std::time::Instant::now() < v1_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(v1_bridge.is_available());

    // Spawn viewer 2 mid-burst and detach it mid-burst to stress concurrent attach/detach.
    struct SoakViewer {
        stop: Arc<AtomicBool>,
        waker: owo_ctl::WakePipeWaker,
        _wake: WakePipe,
        bridge: Arc<SimWindowBridge>,
        handle: thread::JoinHandle<Result<(), HwError>>,
    }
    let mut v2_handle: Option<SoakViewer> = None;

    let mut last_color = 0u16;
    for frame_idx in 0..60u16 {
        if frame_idx == 15 {
            let w2 = WakePipe::new()?;
            let w2_waker = w2.waker();
            let w2_fd = w2.read_fd();
            let s2 = Arc::new(AtomicBool::new(false));
            let b2 = Arc::new(SimWindowBridge::new_client());
            let sock = sock_path.clone();
            let b2_bg = Arc::clone(&b2);
            let s2_bg = Arc::clone(&s2);
            let h2 = thread::spawn(move || {
                run_sim_attach_client_loop_with_wake(&sock, b2_bg, &s2_bg, Some(w2_fd), None)
                    .map(|_| ())
            });
            v2_handle = Some(SoakViewer {
                stop: s2,
                waker: w2_waker,
                _wake: w2,
                bridge: b2,
                handle: h2,
            });
        }
        if frame_idx == 45 {
            if let Some(v2) = v2_handle.take() {
                v2.stop.store(true, Ordering::Release);
                v2.waker.wake()?;
                v2.handle.join().map_err(|_| "v2 thread panicked")??;
                assert!(!v2.bridge.is_available());
            }
        }

        let r = ((frame_idx * 4) % 248) as u8;
        let g = ((frame_idx * 7 + 40) % 248) as u8;
        let b = ((frame_idx * 11 + 80) % 248) as u8;
        last_color = rgb8_to_rgb565(r, g, b);
        let mut draw_args = Map::new();
        draw_args.insert("lease_id".into(), json!(lease_id));
        draw_args.insert(
            "commands".into(),
            json!([
                { "op": "clear", "color_rgb565": last_color },
                { "op": "present" }
            ]),
        );
        let _ = call_hw_action(&mut admin, "draw", draw_args)?;

        // Every sampled frame from viewer 1 must be a completely uniform non-torn solid color!
        if let Some(rgba) = v1_bridge.snapshot_rgba() {
            let first = &rgba[0..4];
            let last = &rgba[rgba.len() - 4..];
            if rgba != owo_hw_broker::sim_window::render_standby_hud_rgba() {
                assert_eq!(
                    first, last,
                    "seqlock read at burst frame {frame_idx} must never tear between first and last pixel"
                );
            }
        }
    }

    // Final quiescent frame on viewer 1 must match exact final burst color.
    let expected_final = owo_hw_broker::rgb565_to_rgba8(last_color);
    let settle_deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut matched_final = false;
    while std::time::Instant::now() < settle_deadline {
        if let Some(rgba) = v1_bridge.snapshot_rgba() {
            if rgba[0..4] == expected_final && rgba[rgba.len() - 4..] == expected_final {
                matched_final = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(matched_final, "viewer 1 must converge to exact final burst frame");

    // Restart `owod` -> verify broker reclaims all SHM viewer mappings and viewer re-attaches cleanly.
    drop(admin);
    server.stop();
    v1_thread.join().map_err(|_| "v1 thread panicked")??;
    assert!(!v1_bridge.is_available());

    let clear_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < clear_deadline {
        if broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count()
            == 0
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count(),
        0,
        "hub restart must reclaim all SHM viewer slots cleanly"
    );

    let hub2 = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server2 = HubServer::bind(&sock_path, hub2)?;
    let _admin2 = handshake_hw_client(&sock_path)?;
    let v1_wake2 = WakePipe::new()?;
    let v1_waker2 = v1_wake2.waker();
    let v1_wake_fd2 = v1_wake2.read_fd();
    let v1_stop2 = Arc::new(AtomicBool::new(false));
    let v1_thread2 = {
        let sock = sock_path.clone();
        let br = Arc::clone(&v1_bridge);
        let st = Arc::clone(&v1_stop2);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(v1_wake_fd2), None)
                .map(|_| ())
        })
    };
    let reconn_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < reconn_deadline {
        let viewers = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count();
        if v1_bridge.is_available() && viewers == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(v1_bridge.is_available());
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count(),
        1
    );

    v1_stop2.store(true, Ordering::Release);
    v1_waker2.wake()?;
    v1_thread2.join().map_err(|_| "v1 reconn thread panicked")??;
    drop(v1_waker);
    drop(v1_wake);
    broker_stop.store(true, Ordering::Release);
    broker_waker.wake()?;
    broker_thread
        .join()
        .map_err(|_| "broker thread panicked")??;
    server2.stop();
    Ok(())
}

#[test]
fn sim_attach_tracks_hw_offline_online_lifecycle_and_enforces_viewer_cap_stream_close()
-> TestResult {
    let tmp = unique_tmp_dir("shm-lifecycle")?;
    let _cleanup = DirCleanup(tmp.clone());
    let sock_path = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // 1. Start `--sim-attach` BEFORE `hw` registers -> must stay unavailable at 0 Hz.
    let sim_wake = WakePipe::new()?;
    let sim_waker = sim_wake.waker();
    let sim_wake_fd = sim_wake.read_fd();
    let sim_stop = Arc::new(AtomicBool::new(false));
    let sim_bridge = Arc::new(SimWindowBridge::new_client());
    let sim_thread = {
        let sock = sock_path.clone();
        let br = Arc::clone(&sim_bridge);
        let st = Arc::clone(&sim_stop);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(sim_wake_fd), None)
                .map(|_| ())
        })
    };
    thread::sleep(Duration::from_millis(80));
    assert!(
        !sim_bridge.is_available(),
        "sim-attach started before hw must remain unavailable"
    );

    // 2. Start `hw` under the same `owod` -> `state.delta` must auto-attach sim-attach!
    let clock = Arc::new(owo_ctl::UptimeClock::new());
    let mut broker_inner = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(tmp.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: 256 * 1024,
            live_os_proc_watch: false,
        },
        clock,
    )?;
    let _ = broker_inner.advance_ms(USB_SETTLE_DELAY_MS + 10);
    // Fill 7 of the 8 viewer slots with in-memory viewers so the live viewer occupies slot 8,
    // and a 9th live viewer immediately hits the viewer cap and receives `stream.close`.
    let mut mem_streams = Vec::new();
    for sid in 1001..1008u32 {
        let ms = InMemoryDisplayFrameStream::new();
        broker_inner.attach_display_stream(sid, ms.sink())?;
        mem_streams.push(ms);
    }
    let broker_arc = Arc::new(Mutex::new(broker_inner));

    let broker_wake = WakePipe::new()?;
    let broker_waker = broker_wake.waker();
    let broker_wake_fd = broker_wake.read_fd();
    let broker_stop = Arc::new(AtomicBool::new(false));
    let broker_thread = {
        let sock = sock_path.clone();
        let brk = Arc::clone(&broker_arc);
        let st = Arc::clone(&broker_stop);
        thread::spawn(move || run_owod_service_loop_with_wake(&sock, brk, &st, Some(broker_wake_fd)))
    };

    let auto_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < auto_deadline {
        let count = broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count();
        if sim_bridge.is_available() && count == 8 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        sim_bridge.is_available(),
        "state.delta must auto-attach waiting sim-attach when hw comes online"
    );
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count(),
        8
    );

    // 3. A 9th viewer exceeds MAX_DISPLAY_STREAM_VIEWERS -> receives `stream.close` and becomes unavailable.
    let overflow_wake = WakePipe::new()?;
    let overflow_waker = overflow_wake.waker();
    let overflow_wake_fd = overflow_wake.read_fd();
    let overflow_stop = Arc::new(AtomicBool::new(false));
    let overflow_wakeups = Arc::new(AtomicU64::new(u64::MAX));
    let overflow_bridge = Arc::new(SimWindowBridge::new_client());
    let overflow_thread = {
        let sock = sock_path.clone();
        let br = Arc::clone(&overflow_bridge);
        let st = Arc::clone(&overflow_stop);
        let cnt = Arc::clone(&overflow_wakeups);
        thread::spawn(move || {
            run_sim_attach_client_loop_with_wake(&sock, br, &st, Some(overflow_wake_fd), Some(&cnt))
                .map(|_| ())
        })
    };
    let cap_deadline = std::time::Instant::now() + Duration::from_secs(2);
    // Wait until `overflow_thread` finishes `stream.open`, enters its reactor, and processes `stream.close`.
    let mut overflow_settled = false;
    while std::time::Instant::now() < cap_deadline {
        let wakes = overflow_wakeups.load(Ordering::Acquire);
        if wakes != u64::MAX && wakes >= 1 && !overflow_bridge.is_available() {
            overflow_settled = true;
            break;
        }
        if wakes == 0 {
            overflow_waker.wake()?;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        overflow_settled && !overflow_bridge.is_available(),
        "9th viewer exceeding cap must receive stream.close and drop availability"
    );
    assert_eq!(
        broker_arc
            .lock()
            .map_err(|_| "lock poisoned")?
            .display_stream_count(),
        8
    );
    overflow_stop.store(true, Ordering::Release);
    overflow_waker.wake()?;
    overflow_thread
        .join()
        .map_err(|_| "overflow thread panicked")??;

    // 4. Stop `hw` while `owod` stays running -> `state.delta { removed: true }` marks sim-attach unavailable!
    broker_stop.store(true, Ordering::Release);
    broker_waker.wake()?;
    broker_thread
        .join()
        .map_err(|_| "broker thread panicked")??;
    let offline_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while sim_bridge.is_available() && std::time::Instant::now() < offline_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !sim_bridge.is_available(),
        "stopping hw must mark attached sim-attach unavailable via state.delta removed=true"
    );

    sim_stop.store(true, Ordering::Release);
    sim_waker.wake()?;
    sim_thread.join().map_err(|_| "sim thread panicked")??;
    drop(mem_streams);
    server.stop();
    Ok(())
}
