//! Integration, GPU/CPU parity, idle-CPU pacing, Mux FPS, and Tier 5 Control parity tests
//! for the `Cmd+M x2` Wire Inspector Product Constellation (`OwO-Workshop/owo-core#392`).

mod common;

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_ctl::sim::SimClock;
use owo_ctl::{Clock, InjectBatchParams, InjectEvent, LayoutRect, UptimeClock};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::headless::encode_rgba_png;
use owo_mux::metal_renderer::MetalSceneRenderer;
use owo_mux::monitor_wire::{MonitorWireState, MuxFrameStats, MAX_WIRE_FRAMES};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    MuxRenderTarget, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, Z_MODAL,
};
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_mux::shell::BoringShell;
use owo_mux::wire_constellation::{
    PULSE_TRAVEL_MS, Z_CONSTELLATION_BASE, Z_CONSTELLATION_PULSE,
};
use owo_mux::{DisplayMode, MonitorOverlay};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
    rects.iter().find(|r| r.id == id)
}

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        events,
        surface: Some("mux".into()),
        extra: Map::new(),
    }
}

fn click_target(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.0,
        y: 0.0,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.into()),
                meta: false,
    }
}

fn open_wire_cmd_m_double() -> Vec<InjectEvent> {
    vec![InjectEvent::KeyTap {
        key: "m".into(),
        modifiers: vec!["cmd".into()],
        count: 2,
    }]
}

fn feed_constellation_burst(shell: &mut BoringShell, now_ms: u64) {
    let mw = shell.monitor_wire_mut();
    mw.set_constellation_clock_ms(now_ms);
    mw.record_wire_frame(
        now_ms,
        "owo-mux",
        "owod",
        "config.set",
        88,
        240,
        json!({ "key": "display.mode", "config_rev": 9 }),
    );
    mw.record_wire_frame(
        now_ms + 10,
        "owo-ptyd",
        "owo-mux",
        "stream.open",
        140,
        192,
        json!({ "session": "mux-dev", "transport": "SCM_RIGHTS" }),
    );
    mw.record_wire_frame(
        now_ms + 20,
        "owod",
        "owo-buddyd",
        "state.delta",
        64,
        160,
        json!({ "service_id": "buddy", "key": "pose" }),
    );
    mw.record_wire_frame(
        now_ms + 30,
        "owo-authd",
        "owod",
        "service.call",
        410,
        212,
        json!({ "error": { "code": "TIMEOUT", "message": "probe timeout" } }),
    );
    mw.record_wire_frame(
        now_ms + 40,
        "owo-speak",
        "owod",
        "log.record",
        45,
        128,
        json!({ "message": "metric.speak.rms" }),
    );
}

#[test]
fn wire_constellation_modal_geometry_layering_and_figma_pixel_rules() -> TestResult {
    let clock = SimClock::new(1_000);
    let mut shell = BoringShell::new();
    shell.set_buddy_installed(true);
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.inject_batch_in_viewport(
        &batch(open_wire_cmd_m_double()),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;
    assert!(!shell.monitor_wire().has_tab_bar());
    assert_eq!(shell.monitor_wire().mode(), MonitorOverlay::WireInspector);
    feed_constellation_burst(&mut shell, clock.now_ms());

    // Advance 120ms so traveling pulses are mid-flight on Z_MODAL + 2.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::AdvanceMs { ms: 120 }]),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;

    for (mode, expected_tile_radius) in [(DisplayMode::Fun, 0.0), (DisplayMode::Boring, 2.0)] {
        let _ = shell.set_display_mode(mode);
        let (scene, rects) =
            shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, clock.now_ms())?;

        // Modal width locked at 680px; Wire Inspector height = min(max_modal_h, max(vh*0.83, 680.0)) = 747px.
        let modal = find_rect(&rects, "monitor_modal").ok_or("missing monitor_modal")?;
        assert!((modal.width - 680.0).abs() < 0.01);
        assert!((modal.height - 747.0).abs() < 0.01);

        // wire_constellation_sec is directly above wire_stream_sec and 164px tall on 900px viewport.
        let c_sec = scene
            .quads
            .iter()
            .find(|q| q.id == "wire_constellation_sec")
            .ok_or("missing wire_constellation_sec")?;
        let s_sec = scene
            .quads
            .iter()
            .find(|q| q.id == "wire_stream_sec")
            .ok_or("missing wire_stream_sec")?;
        assert!((c_sec.height - 164.0).abs() < 0.01);
        assert!(c_sec.y + c_sec.height < s_sec.y);
        assert_eq!(c_sec.corner_radius, 0.0);

        // Z-ordering & ZERO border-radius: 50% rule.
        let hub_q = scene
            .quads
            .iter()
            .find(|q| q.id == "wire_constellation_hub")
            .ok_or("missing wire_constellation_hub quad")?;
        assert_eq!(hub_q.z_layer, Z_CONSTELLATION_BASE);
        assert_eq!(hub_q.z_layer, Z_MODAL + 1);
        assert!((hub_q.width - 136.0).abs() < 0.01);
        assert!((hub_q.height - 62.0).abs() < 0.01);
        assert_eq!(hub_q.corner_radius, expected_tile_radius);

        let stage_q = scene
            .quads
            .iter()
            .find(|q| q.id == "wire_constellation_stage")
            .ok_or("missing wire_constellation_stage")?;
        assert_eq!(stage_q.corner_radius, 0.0);

        for svc in ["mux", "ptyd", "auth", "cli", "buddy", "hw", "speak", "macros"] {
            let tid = format!("wire_constellation_tile_{svc}");
            let tile_q = scene
                .quads
                .iter()
                .find(|q| q.id == tid)
                .ok_or_else(|| format!("missing {tid}"))?;
            assert_eq!(tile_q.z_layer, Z_CONSTELLATION_BASE);
            assert_eq!(tile_q.corner_radius, expected_tile_radius);
            assert!(find_rect(&rects, &tid).is_some(), "missing hit rect {tid}");
        }
        assert!(find_rect(&rects, "wire_constellation_hub").is_some());

        // Traces on Z_MODAL + 1 with 0px corners.
        assert!(scene
            .quads
            .iter()
            .filter(|q| q.id.starts_with("wire_constellation_trace_"))
            .all(|q| q.z_layer == Z_CONSTELLATION_BASE && q.corner_radius == 0.0));

        // Traveling 6×6 square pixel packets + 2×2 specular pips on Z_MODAL + 2 with 0px corners.
        let pulse_quads: Vec<_> = scene
            .quads
            .iter()
            .filter(|q| {
                q.id.starts_with("wire_constellation_pulse_")
                    && !q.id.starts_with("wire_constellation_pulse_pip_")
            })
            .collect();
        assert!(!pulse_quads.is_empty(), "expected active traveling pulses");
        for pq in &pulse_quads {
            assert_eq!(pq.z_layer, Z_CONSTELLATION_PULSE);
            assert_eq!(pq.z_layer, Z_MODAL + 2);
            assert_eq!(pq.width, 6.0);
            assert_eq!(pq.height, 6.0);
            assert_eq!(pq.corner_radius, 0.0);
        }
        let pip_quads: Vec<_> = scene
            .quads
            .iter()
            .filter(|q| q.id.starts_with("wire_constellation_pulse_pip_"))
            .collect();
        assert_eq!(pip_quads.len(), pulse_quads.len());
        for pip in &pip_quads {
            assert_eq!(pip.z_layer, Z_CONSTELLATION_PULSE);
            assert_eq!(pip.width, 2.0);
            assert_eq!(pip.height, 2.0);
            assert_eq!(pip.corner_radius, 0.0);
        }

        // Glows stay strictly above Z_MODAL (50): hub/tile glows at 51, pulse glows at 52.
        for g in scene
            .glows
            .iter()
            .filter(|g| g.id.starts_with("wire_constellation_"))
        {
            assert!(
                g.z_layer == Z_CONSTELLATION_BASE || g.z_layer == Z_CONSTELLATION_PULSE,
                "constellation glow {} on unexpected z_layer {}",
                g.id,
                g.z_layer
            );
        }

        // Header Mux FPS pill respects 0px (Fun) / 2px (Boring) corner rule.
        let fps_pill = scene
            .quads
            .iter()
            .find(|q| q.id == "wire_mux_fps_pill")
            .ok_or("missing wire_mux_fps_pill")?;
        assert_eq!(fps_pill.corner_radius, expected_tile_radius);
    }

    // Compact viewport (640px) -> 136px constellation; tiny viewport (400px < 420px) -> omitted.
    let (compact_scene, _) = shell.build_scene(1200, 640, 2.0, clock.now_ms())?;
    let compact_sec = compact_scene
        .quads
        .iter()
        .find(|q| q.id == "wire_constellation_sec")
        .ok_or("expected compact wire_constellation_sec")?;
    assert!((compact_sec.height - 136.0).abs() < 0.01);

    let (tiny_scene, _) = shell.build_scene(1200, 400, 2.0, clock.now_ms())?;
    assert!(
        !tiny_scene
            .quads
            .iter()
            .any(|q| q.id == "wire_constellation_sec"),
        "wire_constellation_sec must be omitted when viewport height < 420px"
    );

    Ok(())
}

#[test]
fn new_live_emits_zero_synthetic_pulses_and_parks_idle_cpu() -> TestResult {
    let live_mw = MonitorWireState::new_live();
    assert!(live_mw.wire_frames().is_empty());
    assert!(live_mw.constellation().pulses().is_empty());
    assert_eq!(live_mw.constellation().hub_frame_count(), 0);

    let clock = SimClock::new(10_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let _ = shell.inject_batch_in_viewport(
        &batch(open_wire_cmd_m_double()),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;
    assert!(shell.monitor_wire().wire_frames().is_empty());
    assert!(shell.monitor_wire().constellation().pulses().is_empty());

    // Advance past the Cmd+M keycap tap flash window; quiet open Wire Inspector MUST return
    // fast_motion == false (0.0% idle CPU).
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::AdvanceMs { ms: 500 }]),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;
    assert!(!shell.tick_animations(clock.now_ms()));

    // Updating Mux FPS stats MUST NEVER wake CVDisplayLink / fast_motion.
    shell.monitor_wire_mut().set_mux_frame_stats(MuxFrameStats {
        fps: Some(120.0),
        render_ms: Some(1.3),
        display_hz: 120,
        target_hz: Some(120),
    });
    assert!(!shell.tick_animations(clock.now_ms()));

    // Live frame arrives -> fast_motion becomes true while pulse & error flash are active.
    let t0 = clock.now_ms();
    shell.monitor_wire_mut().set_constellation_clock_ms(t0);
    shell.monitor_wire_mut().record_wire_frame(
        t0,
        "owo-ptyd",
        "owod",
        "service.call",
        110,
        96,
        json!({ "error": "transient" }),
    );
    assert!(shell.tick_animations(t0 + 100));
    assert!(shell.tick_animations(t0 + 600)); // pulse expired (480ms), error flash active (<900ms)
    assert!(!shell.tick_animations(t0 + 950)); // both expired -> parked at 0.0% idle CPU!

    // Closing Wire Inspector immediately stops fast_motion even mid-pulse.
    let t1 = t0 + 1_000;
    shell.monitor_wire_mut().set_constellation_clock_ms(t1);
    shell.monitor_wire_mut().record_wire_frame(
        t1,
        "owo-mux",
        "owod",
        "config.get",
        50,
        80,
        json!({}),
    );
    assert!(shell.tick_animations(t1 + 50));
    shell.monitor_wire_mut().close();
    assert!(!shell.tick_animations(t1 + 60));

    Ok(())
}

#[test]
fn wire_constellation_click_to_filter_fun_boring_and_light_modes() -> TestResult {
    let clock = SimClock::new(2_000);
    let mut shell = BoringShell::new();
    shell.set_buddy_installed(true);
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.inject_batch_in_viewport(
        &batch(open_wire_cmd_m_double()),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;

    for (mode, palette) in [
        (DisplayMode::Fun, "slate-dark"),
        (DisplayMode::Boring, "slate-dark"),
        (DisplayMode::Boring, "paper-light"),
    ] {
        let _ = shell.set_display_mode(mode);
        let _ = shell.select_boring_palette(palette);
        let total_frames = shell.monitor_wire().filtered_frames().len();
        assert!(total_frames >= 6);

        // Click ptyd tile -> filters stream to ptyd.
        let _ = shell.inject_batch_in_viewport(
            &batch(vec![click_target("wire_constellation_tile_ptyd")]),
            &clock,
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
        )?;
        assert_eq!(shell.monitor_wire().wire_filter(), "ptyd");
        let filtered = shell.monitor_wire().filtered_frames();
        assert!(!filtered.is_empty() && filtered.len() < total_frames);
        assert!(filtered.iter().all(|f| {
            f.src.to_ascii_lowercase().contains("ptyd")
                || f.dst.to_ascii_lowercase().contains("ptyd")
                || f.method.to_ascii_lowercase().contains("ptyd")
        }));

        // Clicking the same tile again toggles filter off.
        let _ = shell.inject_batch_in_viewport(
            &batch(vec![click_target("wire_constellation_tile_ptyd")]),
            &clock,
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
        )?;
        assert_eq!(shell.monitor_wire().wire_filter(), "");
        assert_eq!(shell.monitor_wire().filtered_frames().len(), total_frames);

        // Click auth tile then click central hub -> clears filter.
        let _ = shell.inject_batch_in_viewport(
            &batch(vec![
                click_target("wire_constellation_tile_auth"),
                click_target("wire_constellation_hub"),
            ]),
            &clock,
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
        )?;
        assert_eq!(shell.monitor_wire().wire_filter(), "");
    }

    Ok(())
}

#[test]
fn wire_constellation_reduce_motion_and_replay_scrub_sync() -> TestResult {
    let clock = SimClock::new(3_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    shell.set_reduce_motion(true, clock.now_ms());
    let _ = shell.inject_batch_in_viewport(
        &batch(open_wire_cmd_m_double()),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;
    feed_constellation_burst(&mut shell, clock.now_ms());

    let (scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, clock.now_ms())?;
    let theme = shell.resolved_theme();

    // Zero moving pulses (Z_MODAL + 2) and zero constellation glows under reduce_motion.
    assert!(!scene.quads.iter().any(|q| q.z_layer == Z_CONSTELLATION_PULSE));
    assert!(!scene
        .glows
        .iter()
        .any(|g| g.id.starts_with("wire_constellation_")));

    // Static 4×4 midpoint marker emitted for active nodes.
    let mid = scene
        .quads
        .iter()
        .find(|q| q.id == "wire_constellation_static_mid_ptyd")
        .ok_or("missing static midpoint marker for ptyd")?;
    assert_eq!(mid.width, 4.0);
    assert_eq!(mid.height, 4.0);
    assert_eq!(mid.corner_radius, 0.0);

    // Static 2px t.err border on errored auth node.
    let auth_tile = scene
        .quads
        .iter()
        .find(|q| q.id == "wire_constellation_tile_auth")
        .ok_or("missing auth tile")?;
    assert_eq!(auth_tile.border_color, Some(theme.tokens.err));
    assert_eq!(auth_tile.border_width, 2.0);

    // Replay scrubbing syncs constellation deterministically.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![click_target("wire_replay_prev")]),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;
    assert_eq!(shell.monitor_wire().constellation().scrubbed_seq(), Some(4));
    assert_eq!(shell.monitor_wire().constellation().hub_frame_count(), 4);

    let _ = shell.inject_batch_in_viewport(
        &batch(vec![click_target("wire_replay_live")]),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;
    assert_eq!(shell.monitor_wire().constellation().scrubbed_seq(), None);
    assert_eq!(shell.monitor_wire().constellation().hub_frame_count(), 5);

    Ok(())
}

#[test]
fn wire_constellation_mux_fps_readout_and_headless_capture_determinism() -> TestResult {
    let clock = SimClock::new(4_000);
    let mut shell = BoringShell::new();
    let _ = shell.inject_batch_in_viewport(
        &batch(open_wire_cmd_m_double()),
        &clock,
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    )?;

    // Deterministic headless capture default -> MUX IDLE (t.muted), identical pixels across runs.
    let mut raster = SceneRasterTarget::new()?;
    let (scene_a, _) = shell.build_scene(1440, 900, 1.0, clock.now_ms())?;
    let (scene_b, _) = shell.build_scene(1440, 900, 1.0, clock.now_ms())?;
    let frame_a = raster.render_frame(&scene_a)?;
    let frame_b = raster.render_frame(&scene_b)?;
    assert_eq!(frame_a.rgba_pixels, frame_b.rgba_pixels);

    let t = shell.resolved_theme().tokens;
    let hdr_idle = scene_a
        .texts
        .iter()
        .find(|txt| txt.id == "wire_mux_fps_text")
        .ok_or("missing wire_mux_fps_text")?;
    assert_eq!(hdr_idle.text, "MUX IDLE");
    assert_eq!(hdr_idle.color, t.muted);
    let tile_idle = scene_a
        .texts
        .iter()
        .find(|txt| txt.id == "wire_constellation_metric_mux")
        .ok_or("missing wire_constellation_metric_mux")?;
    assert_eq!(tile_idle.text, "IDLE");
    assert_eq!(tile_idle.color, t.muted);

    for (fps, render_ms, target_hz, expected_hdr, expected_tile, expected_col) in [
        (120.0, 1.6, Some(120), "MUX 120 FPS", "120 FPS", t.ok),
        (42.0, 1.6, Some(120), "MUX 42 FPS", "42 FPS", t.warn),
        (24.0, 1.6, Some(120), "MUX 24 FPS", "24 FPS", t.err),
        (8.0, 1.8, Some(8), "MUX 8 Hz · 2ms", "8 Hz", t.ok),
        (2.0, 1.6, Some(2), "MUX 2 Hz · 2ms", "2 Hz", t.ok),
        (8.0, 12.0, Some(8), "MUX 8 Hz · 12ms", "12ms", t.warn),
        (8.0, 21.0, Some(8), "MUX 8 Hz · 21ms", "21ms", t.err),
    ] {
        shell.monitor_wire_mut().set_mux_frame_stats(MuxFrameStats {
            fps: Some(fps),
            render_ms: Some(render_ms),
            display_hz: 120,
            target_hz,
        });
        let (scene, _) = shell.build_scene(1440, 900, 1.0, clock.now_ms())?;
        let hdr = scene
            .texts
            .iter()
            .find(|txt| txt.id == "wire_mux_fps_text")
            .ok_or("missing wire_mux_fps_text")?;
        assert_eq!(hdr.text, expected_hdr);
        assert_eq!(hdr.color, expected_col);
        let tile = scene
            .texts
            .iter()
            .find(|txt| txt.id == "wire_constellation_metric_mux")
            .ok_or("missing wire_constellation_metric_mux")?;
        assert_eq!(tile.text, expected_tile);
        assert_eq!(tile.color, expected_col);
    }

    Ok(())
}

fn mean_abs_channel_diff(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return f64::INFINITY;
    }
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    sum as f64 / a.len() as f64
}

fn count_changed_pixels(a: &[u8], b: &[u8]) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0.iter())
        .filter(|(pa, pb)| pa != pb)
        .count()
}

#[test]
fn wire_constellation_gpu_cpu_parity_and_active_pulse_snapshots() -> TestResult {
    let mut cpu = SceneRasterTarget::new()?;
    let mut gpu = MetalSceneRenderer::new()?;

    for mode in [DisplayMode::Fun, DisplayMode::Boring] {
        let clock = SimClock::new(5_000);
        let mut shell = BoringShell::new();
        shell.set_buddy_installed(true);
        common::load_shipped_packs_into_shell(&mut shell);
        let _ = shell.set_display_mode(mode);
        let _ = shell.inject_batch_in_viewport(
            &batch(open_wire_cmd_m_double()),
            &clock,
            1440,
            900,
        )?;
        shell.monitor_wire_mut().set_mux_frame_stats(MuxFrameStats {
            fps: Some(120.0),
            render_ms: Some(1.4),
            display_hz: 120,
            target_hz: Some(120),
        });
        feed_constellation_burst(&mut shell, clock.now_ms());

        // Mid-flight active pulse snapshot via AdvanceMs.
        let _ = shell.inject_batch_in_viewport(
            &batch(vec![InjectEvent::AdvanceMs { ms: 180 }]),
            &clock,
            1440,
            900,
        )?;
        let (active_scene, _) = shell.build_scene(1440, 900, 1.0, clock.now_ms())?;
        let cpu_active = cpu.render_frame(&active_scene)?;
        let gpu_active = gpu.render_frame(&active_scene)?;
        assert_eq!(cpu_active.width, gpu_active.width);
        assert_eq!(cpu_active.height, gpu_active.height);
        let diff = mean_abs_channel_diff(&cpu_active.rgba_pixels, &gpu_active.rgba_pixels);
        assert!(
            diff < 4.5,
            "GPU/CPU divergence too large in {mode:?}: mean_abs_diff={diff:.3}"
        );

        if let Ok(proof_dir) = std::env::var("OWO_392_PROOF_DIR") {
            let dir = Path::new(&proof_dir);
            fs::create_dir_all(dir)?;
            let name = match mode {
                DisplayMode::Fun => "wire-constellation-fun-active.png",
                DisplayMode::Boring => "wire-constellation-boring-active.png",
            };
            let png = encode_rgba_png(gpu_active.width, gpu_active.height, &gpu_active.rgba_pixels)?;
            fs::write(dir.join(name), png)?;
        }

        // Advance past pulse & error flash expiry -> visible pixel change on stage.
        let _ = shell.inject_batch_in_viewport(
            &batch(vec![InjectEvent::AdvanceMs { ms: 1_000 }]),
            &clock,
            1440,
            900,
        )?;
        let (settled_scene, _) = shell.build_scene(1440, 900, 1.0, clock.now_ms())?;
        let cpu_settled = cpu.render_frame(&settled_scene)?;
        assert!(
            count_changed_pixels(&cpu_active.rgba_pixels, &cpu_settled.rgba_pixels) > 100,
            "active pulse snapshot must visibly differ from settled frame in {mode:?}"
        );
    }

    Ok(())
}

fn until(mut ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !ready()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for owod/mux readiness".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn mcp_call(socket: &Path, tool: &str, args: Value) -> TestResult<Value> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let mut input = Cursor::new(format!("{req}\n").into_bytes());
    let mut output = Vec::new();
    let rpc = RpcClient::connect(socket, Duration::from_secs(4))?;
    let mut server = McpServer::new(rpc);
    server.serve_stdio(&mut input, &mut output)?;
    let line = String::from_utf8(output)?;
    let parsed: Value = serde_json::from_str(line.trim())?;
    let text = parsed["result"]["content"][0]["text"]
        .as_str()
        .ok_or("missing MCP tool content text")?;
    Ok(serde_json::from_str(text)?)
}

#[test]
fn wire_constellation_tier5_human_cli_mcp_parity_through_owod() -> TestResult {
    let root = std::env::temp_dir().join(format!("owo-392-parity-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let socket = root.join("owod.sock");

    let run = (|| -> TestResult {
        let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
        let woke = Arc::new(AtomicBool::new(false));
        let woke_cb = woke.clone();
        let mut rt = MuxRuntime::new_live(
            UptimeClock::new(),
            SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(root.clone()),
        )?
        .with_owo_home(root.clone());
        rt.set_host_wake_callback(Arc::new(move || {
            woke_cb.store(true, Ordering::Release);
        }));
        let mux = Arc::new(Mutex::new(rt));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let path = socket.clone();
            let rt_ref = mux.clone();
            let sig = stop.clone();
            thread::spawn(move || run_owod_mux_loop(&path, rt_ref, sig))
        };

        let inner = (|| -> TestResult {
            let mut cli = RpcClient::connect(&socket, Duration::from_secs(4))?;
            until(|| {
                Ok(cli
                    .service_discover(Some("mux"), true)?
                    .products
                    .iter()
                    .any(|p| p.online))
            })?;

            // Open Wire Inspector via Human entry & verify notify_host_wake on live log.emit.
            {
                let mut g = mux.lock().map_err(|_| "mux lock")?;
                let _ = g.inject_in_viewport(&batch(open_wire_cmd_m_double()), 1440, 900)?;
                woke.store(false, Ordering::Release);
            }
            // Wait for lazy log.subscribe to engage, then verify live log.record wakes the host.
            until(|| {
                let _ = cli.call_raw(
                    "log.emit",
                    serde_json::from_value(json!({
                        "service": "ptyd",
                        "level": "info",
                        "kind": "event",
                        "message": "stream.open",
                        "payload": { "session": "mux-dev" }
                    }))?,
                )?;
                let g = mux.lock().map_err(|_| "mux lock")?;
                let ingested = g
                    .shell()
                    .monitor_wire()
                    .wire_frames()
                    .iter()
                    .any(|f| f.method == "stream.open");
                Ok(ingested && woke.load(Ordering::Acquire))
            })?;

            // 1. Human entry click-to-filter: ptyd -> clear via hub.
            {
                let mut g = mux.lock().map_err(|_| "mux lock")?;
                let _ = g.inject_in_viewport(
                    &batch(vec![click_target("wire_constellation_tile_ptyd")]),
                    1440,
                    900,
                )?;
                assert_eq!(g.shell().monitor_wire().wire_filter(), "ptyd");
                let _ = g.inject_in_viewport(
                    &batch(vec![click_target("wire_constellation_hub")]),
                    1440,
                    900,
                )?;
                assert_eq!(g.shell().monitor_wire().wire_filter(), "");
            }

            // 2. CLI entry (RpcClient -> mux.inject + mux.capture through owod).
            let cli_click_args: Map<String, Value> = serde_json::from_value(json!({
                "surface": "mux",
                "events": [{
                    "kind": "pointer_click",
                    "x": 0.0,
                    "y": 0.0,
                    "button": "left",
                    "count": 1,
                    "target_id": "wire_constellation_tile_ptyd"
                }]
            }))?;
            let _ = cli.dispatch_dynamic("mux", "inject", cli_click_args, None)?;
            assert_eq!(
                mux.lock()
                    .map_err(|_| "mux lock")?
                    .shell()
                    .monitor_wire()
                    .wire_filter(),
                "ptyd"
            );
            let cli_cap = cli.dispatch_dynamic(
                "mux",
                "capture",
                serde_json::from_value(json!({ "include_layout_rects": true }))?,
                None,
            )?;
            let cli_rects = cli_cap["layout_rects"]
                .as_array()
                .ok_or("CLI mux.capture missing layout_rects")?;
            assert!(cli_rects
                .iter()
                .any(|r| r["id"] == "wire_constellation_tile_ptyd"));
            assert!(cli_rects.iter().any(|r| r["id"] == "wire_constellation_hub"));

            // 3. MCP entry (McpServer -> owo_mux_inject hub clear + owo_mux_capture).
            let _ = mcp_call(
                &socket,
                "owo_mux_inject",
                json!({
                    "surface": "mux",
                    "events": [{
                        "kind": "pointer_click",
                        "x": 0.0,
                        "y": 0.0,
                        "button": "left",
                        "count": 1,
                        "target_id": "wire_constellation_hub"
                    }]
                }),
            )?;
            assert_eq!(
                mux.lock()
                    .map_err(|_| "mux lock")?
                    .shell()
                    .monitor_wire()
                    .wire_filter(),
                ""
            );
            let mcp_cap = mcp_call(
                &socket,
                "owo_mux_capture",
                json!({ "include_layout_rects": true }),
            )?;
            let mcp_rects = mcp_cap["layout_rects"]
                .as_array()
                .ok_or("MCP owo_mux_capture missing layout_rects")?;
            assert!(mcp_rects.iter().any(|r| r["id"] == "wire_constellation_hub"));
            assert!(mcp_rects
                .iter()
                .any(|r| r["id"] == "wire_constellation_tile_mux"));

            Ok(())
        })();

        stop.store(true, Ordering::Release);
        worker
            .join()
            .map_err(|_| "run_owod_mux_loop worker thread panicked")??;
        inner
    })();

    let _ = fs::remove_dir_all(&root);
    run
}

#[test]
fn wire_constellation_step4_review_ratchet_regressions() -> TestResult {
    // 1. Non-error frame settles completely on the exact frame tick_animations parks (no frozen glow/2px trace).
    let clock = SimClock::new(20_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let _ = shell.inject_batch_in_viewport(&batch(open_wire_cmd_m_double()), &clock, 1440, 900)?;
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::AdvanceMs { ms: 500 }]),
        &clock,
        1440,
        900,
    )?;
    let t0 = clock.now_ms();
    shell.monitor_wire_mut().set_constellation_clock_ms(t0);
    shell.monitor_wire_mut().record_wire_frame(
        t0,
        "owo-ptyd",
        "owod",
        "stream.open",
        90,
        120,
        json!({}),
    );
    assert!(shell.tick_animations(t0 + 100));
    assert!(!shell.tick_animations(t0 + PULSE_TRAVEL_MS));
    let (settled_scene, _) = shell.build_scene(1440, 900, 1.0, t0 + PULSE_TRAVEL_MS)?;
    assert!(!settled_scene
        .glows
        .iter()
        .any(|g| g.id.starts_with("wire_constellation_")));
    let t = shell.resolved_theme().tokens;
    for tr in settled_scene
        .quads
        .iter()
        .filter(|q| q.id.starts_with("wire_constellation_trace_"))
    {
        assert_eq!(tr.color, t.border);
        assert!(tr.width.min(tr.height) <= 1.0);
    }

    // 2. Reduce-motion hub error border stays 2.0px even with active wire_filter, and clears on healthy frame.
    shell.set_reduce_motion(true, t0 + 1_000);
    shell.monitor_wire_mut().set_wire_filter("ptyd");
    shell.monitor_wire_mut().set_constellation_clock_ms(t0 + 1_000);
    shell.monitor_wire_mut().record_wire_frame(
        t0 + 1_000,
        "owo-authd",
        "owod",
        "service.call",
        200,
        96,
        json!({ "error": "boom" }),
    );
    let (err_scene, _) = shell.build_scene(1440, 900, 1.0, t0 + 1_000)?;
    let hub_err = err_scene
        .quads
        .iter()
        .find(|q| q.id == "wire_constellation_hub")
        .ok_or("missing hub")?;
    assert_eq!(hub_err.border_color, Some(t.err));
    assert_eq!(hub_err.border_width, 2.0);
    shell.monitor_wire_mut().record_wire_frame(
        t0 + 1_100,
        "owo-authd",
        "owod",
        "log.record",
        40,
        80,
        json!({}),
    );
    let (ok_scene, _) = shell.build_scene(1440, 900, 1.0, t0 + 1_100)?;
    let hub_ok = ok_scene
        .quads
        .iter()
        .find(|q| q.id == "wire_constellation_hub")
        .ok_or("missing hub")?;
    assert_ne!(hub_ok.border_color, Some(t.err));
    shell.set_reduce_motion(false, t0 + 1_200);
    shell.monitor_wire_mut().clear_constellation_filter();

    // 3. Ring overflow while scrubbed re-syncs constellation scrubbed_seq to clamped replay_seq.
    let mut mw = MonitorWireState::new_live();
    mw.set_constellation_clock_ms(1_000);
    for i in 0..5u64 {
        mw.record_wire_frame(1_000 + i, "owo-mux", "owod", "config.get", 20, 64, json!({}));
    }
    mw.scrub_to(1);
    assert_eq!(mw.constellation().scrubbed_seq(), Some(1));
    for i in 0..=(MAX_WIRE_FRAMES as u64) {
        mw.record_wire_frame(2_000 + i, "owo-ptyd", "owod", "log.record", 20, 64, json!({}));
    }
    assert_eq!(mw.constellation().scrubbed_seq(), mw.replay_seq());

    // 4. Viewport height & width sweep: wire_list_box renders, zero tile/hub overlap, all rects inside modal.
    let mut sweep_shell = BoringShell::new();
    let _ = sweep_shell.inject_batch_in_viewport(&batch(open_wire_cmd_m_double()), &clock, 1440, 900)?;
    for &(vw, vh) in &[
        (1440u32, 900u32),
        (1200, 760),
        (1200, 600),
        (1200, 500),
        (1200, 420),
        (1200, 419),
        (340, 600),
        (480, 600),
    ] {
        let (sc, rects) = sweep_shell.build_scene(vw, vh, 1.0, clock.now_ms())?;
        let modal = find_rect(&rects, "monitor_modal").ok_or("missing monitor_modal")?;
        assert!(
            sc.quads.iter().any(|q| q.id == "wire_list_box"),
            "wire_list_box missing at {vw}x{vh}"
        );
        if let Some(hub) = find_rect(&rects, "wire_constellation_hub") {
            assert!(hub.x >= modal.x && hub.x + hub.width <= modal.x + modal.width + 0.5);
            for tile in rects
                .iter()
                .filter(|r| r.id.starts_with("wire_constellation_tile_"))
            {
                let overlaps_x = tile.x < hub.x + hub.width && tile.x + tile.width > hub.x;
                let overlaps_y = tile.y < hub.y + hub.height && tile.y + tile.height > hub.y;
                assert!(
                    !(overlaps_x && overlaps_y),
                    "tile {} overlaps hub at {vw}x{vh}",
                    tile.id
                );
                assert!(tile.x >= modal.x && tile.x + tile.width <= modal.x + modal.width + 0.5);
            }
        }
    }

    // 5. Rounded FPS threshold consistency: 54.7 rounds to "MUX 55 FPS" and colors t.ok.
    let stats_54_7 = MuxFrameStats {
        fps: Some(54.7),
        render_ms: Some(1.5),
        display_hz: 120,
        target_hz: Some(120),
    };
    assert_eq!(stats_54_7.header_label(), "MUX 55 FPS");
    assert_eq!(stats_54_7.color(&t), t.ok);

    Ok(())
}
