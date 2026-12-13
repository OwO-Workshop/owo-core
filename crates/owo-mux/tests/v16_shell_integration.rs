//! Variant `#16` full shell integration tests (`OwO-Workshop/owo-core-v2#65`):
//! - Exact V16 layout geometry (`12px/14px` padding, `46px` top bar, `10px/12px` gaps, `288px` left rail, `316px` right panel)
//!   and strict §3.4 Boring vs Fun layout rect equality.
//! - Non-flat pixel richness & `SceneRasterTarget` pixel parity across `HeadlessMuxHost::capture_png`
//!   (both Boring and Fun modes, plus all interactive modals).
//! - Full interactive click, keyboard chord, `cmd_held`, and scrollback routing across every Wave B component.
//! - Real `512x256` PNG-32 buddy sheet loading (`owo_bot`, `pincer`, and `$OWO_HOME` override).
//! - Live `owo-ptyd` `zsh` PTY stream + `owod` `log.subscribe` (`metric.*` -> `MonitorWireState`) integration.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    ClientIdentity, Clock, CtlClient, HelloParams, InjectBatchParams, InjectEvent, LayoutRect,
    PeerAuthPolicy, PeerRole, UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_mux::atlas_cache::decode_png_rgba;
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::headless::{
    HeadlessMuxHost, LEFT_RAIL_WIDTH, RIGHT_PANEL_WIDTH, SHELL_GAP_X, SHELL_GAP_Y, SHELL_PAD_X,
    SHELL_PAD_Y, STATUS_STRIP_HEIGHT, TOP_BAR_HEIGHT,
};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{MuxRenderTarget, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH};
use owo_mux::right_panel::RightPanelTab;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_mux::shell::{
    compute_v16_layout, load_buddy_sprite_sheet, terminal_grid_for_viewport, BoringShell,
};
use owo_mux::terminal_pane::TelemetryStripData;
use owo_mux::DisplayMode;
use owo_mux::MonitorOverlay;
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, std::io::Error> {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/owov16-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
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

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    }
}

fn click_target(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.0,
        y: 0.0,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.to_owned()),
    }
}

fn key_tap(key: &str, mods: &[&str], count: u8) -> InjectEvent {
    InjectEvent::KeyTap {
        key: key.to_owned(),
        modifiers: mods.iter().map(|s| (*s).to_owned()).collect(),
        count,
    }
}

fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
    rects.iter().find(|r| r.id == id)
}

/// Computes `(distinct_rgb_count, horizontal_edge_transitions)` inside a region of decoded RGBA pixels.
fn region_richness(
    rgba: &[u8],
    img_w: u32,
    img_h: u32,
    rect: [f64; 4],
    scale: f64,
) -> (usize, usize) {
    let x0 = ((rect[0] * scale).floor().max(0.0) as u32).min(img_w);
    let y0 = ((rect[1] * scale).floor().max(0.0) as u32).min(img_h);
    let x1 = (((rect[0] + rect[2]) * scale).ceil().max(0.0) as u32).min(img_w);
    let y1 = (((rect[1] + rect[3]) * scale).ceil().max(0.0) as u32).min(img_h);
    let mut colors = HashSet::new();
    let mut edges = 0usize;

    for py in y0..y1 {
        let mut prev: Option<[u8; 3]> = None;
        for px in x0..x1 {
            let idx = ((py as usize) * (img_w as usize) + (px as usize)) * 4;
            let rgb = [rgba[idx], rgba[idx + 1], rgba[idx + 2]];
            colors.insert(rgb);
            if let Some(p) = prev {
                if p != rgb {
                    edges += 1;
                }
            }
            prev = Some(rgb);
        }
    }
    (colors.len(), edges)
}

#[test]
fn v16_layout_geometry_and_strict_boring_fun_invariance() -> TestResult {
    let layout_open = compute_v16_layout(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, true);
    assert_eq!(
        layout_open.top_bar,
        [SHELL_PAD_X, SHELL_PAD_Y, 1_412.0, TOP_BAR_HEIGHT]
    );
    assert_eq!(
        layout_open.left_rail,
        [
            SHELL_PAD_X,
            SHELL_PAD_Y + TOP_BAR_HEIGHT + SHELL_GAP_Y,
            LEFT_RAIL_WIDTH,
            820.0
        ]
    );
    assert_eq!(
        layout_open.habitat,
        [
            SHELL_PAD_X + 10.0,
            78.0,
            LEFT_RAIL_WIDTH - 20.0,
            STATUS_STRIP_HEIGHT
        ]
    );
    assert_eq!(
        layout_open.terminal,
        [
            SHELL_PAD_X + LEFT_RAIL_WIDTH + SHELL_GAP_X,
            68.0,
            784.0,
            820.0
        ]
    );
    assert_eq!(
        layout_open.right_panel,
        Some([
            1_440.0 - SHELL_PAD_X - RIGHT_PANEL_WIDTH,
            68.0,
            RIGHT_PANEL_WIDTH,
            820.0
        ])
    );

    // Closing right panel widens center terminal cleanly across the 316px + 12px gap.
    let layout_closed = compute_v16_layout(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, false);
    assert_eq!(layout_closed.right_panel, None);
    assert_eq!(
        layout_closed.terminal[2],
        784.0 + RIGHT_PANEL_WIDTH + SHELL_GAP_X
    );

    let (cols_open, rows_open) = terminal_grid_for_viewport(1_440, 900, true);
    let (cols_closed, rows_closed) = terminal_grid_for_viewport(1_440, 900, false);
    assert!(cols_closed > cols_open);
    assert_eq!(rows_open, rows_closed);

    // Verify §3.4 Strict Layout Invariance on BoringShell::build_scene across Boring & Fun.
    let mut shell = BoringShell::new();
    let (boring_scene, boring_rects) = shell.build_scene(1_440, 900, 1.0, 1_000)?;
    assert!(boring_scene.sprites.is_empty());
    assert_eq!(shell.fun_assets_loaded(), 0);

    shell.set_buddy_installed(true);
    assert_eq!(shell.set_display_mode(DisplayMode::Fun), DisplayMode::Fun);
    let (fun_scene, fun_rects) = shell.build_scene(1_440, 900, 1.0, 1_000)?;
    assert_eq!(
        boring_rects, fun_rects,
        "§3.4 Strict Layout Invariant: Boring and Fun canonical layout_rects MUST match bit-for-bit"
    );
    assert!(
        !fun_scene.sprites.is_empty(),
        "Fun mode must emit real 64x64 pixel-art buddy sprites on habitat & session cards"
    );
    assert!(
        !boring_scene.texts.is_empty() && !fun_scene.texts.is_empty(),
        "Both modes must emit rich 0xProto text primitives"
    );

    // Verify exact V16 rects are exported in canonical_rects.
    let tb = find_rect(&boring_rects, "top_bar").ok_or("missing top_bar")?;
    let lr = find_rect(&boring_rects, "left_rail").ok_or("missing left_rail")?;
    let hs = find_rect(&boring_rects, "habitat_stage").ok_or("missing habitat_stage")?;
    let tp = find_rect(&boring_rects, "terminal_pane").ok_or("missing terminal_pane")?;
    let rp = find_rect(&boring_rects, "right_panel").ok_or("missing right_panel")?;
    assert_eq!([tb.x, tb.y, tb.width, tb.height], layout_open.top_bar);
    assert_eq!([lr.x, lr.y, lr.width, lr.height], layout_open.left_rail);
    assert_eq!([hs.x, hs.y, hs.width, hs.height], layout_open.habitat);
    assert_eq!([tp.x, tp.y, tp.width, tp.height], layout_open.terminal);
    assert_eq!(
        Some([rp.x, rp.y, rp.width, rp.height]),
        layout_open.right_panel
    );
    Ok(())
}

#[test]
fn headless_capture_png_renders_non_flat_rich_pixels_in_boring_fun_and_modals() -> TestResult {
    let mut host = HeadlessMuxHost::new_raster(ManualClock::new(2_000))?;
    let mut shell = BoringShell::new();
    shell.terminal_mut().screen_mut().feed_bytes(
        b"\x1b[1;32mowo@mac\x1b[0m \x1b[38;2;245;158;11m~/owo-core-v2\x1b[0m $ cargo test --workspace\r\nrunning 65 tests ... ok\r\n",
    );
    shell.set_telemetry(TelemetryStripData {
        ctx_pct: Some(42),
        five_h_pct: Some(18),
        seven_d_pct: Some(33),
        cpu_pct: 27,
        ram_pct: 61,
        ssd_pct: 54,
        link_offline: false,
    });

    let layout = compute_v16_layout(1_440, 900, true);
    let right_rect = layout.right_panel.ok_or("right panel expected open")?;

    // 1. Boring capture_png pixel richness across all 4 quadrants.
    let (boring_scene, _) = shell.build_scene(1_440, 900, 1.0, 2_000)?;
    let boring_png = host.capture_png(&boring_scene)?;
    let (bw, bh, boring_rgba) = decode_png_rgba(&boring_png)?;
    assert_eq!((bw, bh), (1_440, 900));

    // Also prove 100% pixel parity with a fresh SceneRasterTarget (same rasterizer as live OwoMuxView).
    let mut direct_raster = SceneRasterTarget::new()?;
    let direct_frame = direct_raster.render_frame(&boring_scene)?;
    assert_eq!(
        boring_rgba, direct_frame.rgba_pixels,
        "HeadlessMuxHost::capture_png and direct SceneRasterTarget MUST be 100% pixel-identical"
    );

    for (name, rect) in [
        ("top_bar", layout.top_bar),
        ("left_rail", layout.left_rail),
        ("terminal", layout.terminal),
        ("right_panel", right_rect),
    ] {
        let (colors, edges) = region_richness(&boring_rgba, bw, bh, rect, 1.0);
        assert!(
            colors >= 8 && edges >= 200,
            "Boring {name} must render rich non-flat 0xProto glyphs & chrome (colors={colors}, edges={edges})"
        );
    }

    // 2. Fun mode capture_png pixel richness including real 64x64 buddy sprites in habitat + session tiles.
    shell.set_buddy_installed(true);
    shell.set_display_mode(DisplayMode::Fun);
    let (fun_scene, _) = shell.build_scene(1_440, 900, 1.0, 2_180)?;
    let fun_png = host.capture_png(&fun_scene)?;
    let (fw, fh, fun_rgba) = decode_png_rgba(&fun_png)?;
    assert_eq!((fw, fh), (1_440, 900));
    assert_ne!(boring_png, fun_png);

    let (hab_colors, hab_edges) = region_richness(&fun_rgba, fw, fh, layout.habitat, 1.0);
    assert!(
        hab_colors >= 16 && hab_edges >= 150,
        "Fun habitat diorama with 64x64 buddy sprite must be visually rich (colors={hab_colors}, edges={hab_edges})"
    );

    // 3. Verify Command Palette, Helper, and Session Picker modals emit rich 0xProto text (zero flat boxes).
    let clock = ManualClock::new(3_000);
    for chord in [
        key_tap("k", &["cmd"], 1),
        key_tap("?", &["cmd", "shift"], 1),
        key_tap("p", &["cmd"], 1),
    ] {
        let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1), chord]), &clock)?;
        let (modal_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
        assert!(
            modal_scene.texts.len() > fun_scene.texts.len() + 4,
            "Modal must render rich 0xProto title & rows rather than a flat unlabeled box"
        );
        let modal_png = host.capture_png(&modal_scene)?;
        assert_ne!(modal_png, fun_png);
    }
    Ok(())
}

#[test]
fn interactive_clicks_chords_cmd_held_and_scrollback_routing() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::new();
    shell.set_buddy_installed(true);

    // Seed enough terminal lines to populate scrollback history.
    for i in 0..48 {
        shell
            .terminal_mut()
            .screen_mut()
            .feed_bytes(format!("line {i:02}\r\n").as_bytes());
    }
    assert_eq!(shell.terminal().scroll_offset(), 0);

    // 1. Live cmd_held flag tracks Cmd key down / up.
    assert!(!shell.cmd_held());
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyDown {
            key: "cmd".into(),
            modifiers: vec!["cmd".into()],
        }]),
        &clock,
    )?;
    assert!(shell.cmd_held());
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyUp {
            key: "cmd".into(),
            modifiers: vec![],
        }]),
        &clock,
    )?;
    assert!(!shell.cmd_held());

    // 2. Top bar brand click toggles Boring <-> Fun, palette next/prev cycles biomes.
    let _ = shell.inject_batch(&batch(vec![click_target("top_bar_brand")]), &clock)?;
    assert_eq!(shell.effective_display_mode(), DisplayMode::Fun);
    let biome0 = shell.palette_id().to_owned();
    let _ = shell.inject_batch(&batch(vec![click_target("top_bar_palette_next")]), &clock)?;
    let biome1 = shell.palette_id().to_owned();
    assert_ne!(biome0, biome1);
    let _ = shell.inject_batch(&batch(vec![click_target("top_bar_palette_prev")]), &clock)?;
    assert_eq!(shell.palette_id(), biome0);

    // 3. Auth popover click -> select provider -> Tier 2 handoff -> confirm -> close.
    let res = shell.inject_batch(&batch(vec![click_target("top_bar_auth")]), &clock)?;
    assert!(res.auth_popover_open);
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("auth_tab_claude"),
            click_target("auth_profile_claude_team-pro"),
        ]),
        &clock,
    )?;
    assert!(shell.top_bar().pending_handoff.is_some());
    let _ = shell.inject_batch(&batch(vec![click_target("auth_handoff_confirm")]), &clock)?;
    assert!(shell.top_bar().pending_handoff.is_none());

    // 4. Right panel tabs (Tickets / Speak / Files) + Speak dictation insert + Cmd+\ toggle.
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("Escape", &[], 1),
            click_target("right_tab_speak"),
            click_target("right_speak_insert_0"),
            click_target("right_tab_files"),
        ]),
        &clock,
    )?;
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Files);
    assert!(!shell.terminal().composer_draft().is_empty());
    let res = shell.inject_batch(&batch(vec![key_tap("\\", &["cmd"], 1)]), &clock)?;
    assert!(!res.right_panel_open);
    let res = shell.inject_batch(&batch(vec![key_tap("b", &["cmd"], 1)]), &clock)?;
    assert!(res.right_panel_open);

    // 5. Monitor (Cmd+M) -> Wire Inspector (Cmd+M x2) -> add frame / pause / replay / close click.
    let res = shell.inject_batch(&batch(vec![key_tap("m", &["cmd"], 1)]), &clock)?;
    assert_eq!(res.monitor_overlay, MonitorOverlay::Monitor);
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::AdvanceMs { ms: 80 },
            key_tap("m", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(res.monitor_overlay, MonitorOverlay::WireInspector);
    let frames_before = shell.monitor_wire().wire_frames().len();
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("wire_add_frame"),
            click_target("wire_replay_prev"),
            click_target("wire_replay_live"),
            click_target("monitor_close"),
        ]),
        &clock,
    )?;
    assert_eq!(shell.monitor_wire().mode(), MonitorOverlay::Closed);
    assert!(shell.monitor_wire().wire_frames().len() > frames_before);

    // 6. Settings (Cmd+/) -> category click -> undo -> close click.
    let res = shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert!(res.settings_open);
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("settings_cat_mux"),
            click_target("settings_close"),
        ]),
        &clock,
    )?;
    assert!(!shell.settings().is_open);

    // 7. Left-rail session switching via Cmd+2 + terminal scrollback via InjectEvent::Scroll.
    let second_id = shell.left_rail().sessions()[1].id.clone();
    let _ = shell.inject_batch(&batch(vec![key_tap("2", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.left_rail().active_session_id(), second_id);
    assert_eq!(shell.terminal().session_id(), second_id);

    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: 600.0,
            y: 400.0,
            dx: 0.0,
            dy: 6.0,
        }]),
        &clock,
    )?;
    assert!(shell.terminal().scroll_offset() > 0);
    shell.scroll_terminal(-100);
    assert_eq!(shell.terminal().scroll_offset(), 0);

    // 8. Command Palette click executes action cleanly, and modal scrim click dismisses modal.
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("k", &["cmd"], 1),
            click_target("cmd_palette_item_open_session_picker"),
        ]),
        &clock,
    )?;
    let (picker_scene, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let picker_rect = find_rect(&rects, "session_picker").ok_or("missing session_picker")?;
    // Verify occluded base terminal texts inside modal rect were pruned (zero bleed-through).
    assert!(
        !picker_scene.texts.iter().any(|t| {
            t.id.starts_with("term_")
                && t.x < picker_rect.x + picker_rect.width
                && t.x + t.width > picker_rect.x
                && t.y < picker_rect.y + picker_rect.height
                && t.y + t.height > picker_rect.y
        }),
        "modal panel must prune occluded underlying terminal texts"
    );
    // Clicking outside modal (top-left corner) hits modal_scrim and closes session_picker.
    let res = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: 6.0,
            y: 6.0,
            button: Some("left".into()),
            count: 1,
            target_id: None,
        }]),
        &clock,
    )?;
    assert!(
        !res.session_picker_open,
        "clicking modal scrim must dismiss active modal"
    );

    // 9. Clicking `habitat_bubble` in Fun mode hits bubble (not shadowed by habitat_stage)
    //    and jumps directly to the session needing attention (`spec-ci`).
    let _ = shell.inject_batch(&batch(vec![click_target("session_tile_mux-dev")]), &clock)?;
    assert_eq!(shell.left_rail().active_session_id(), "mux-dev");
    let bubble_res = shell.inject_batch(&batch(vec![click_target("habitat_bubble")]), &clock)?;
    assert_eq!(
        bubble_res.dispatched[0].hit_target_id.as_deref(),
        Some("habitat_bubble")
    );
    assert_eq!(shell.left_rail().active_session_id(), "spec-ci");

    // 10. WiredHabitatSlotBridge in Fun mode renders real 64x64 buddy sprite with zero fallback quad
    //     and zero duplicate `habitat_buddy_sprite`.
    let target = SceneRasterTarget::new()?;
    let mut rt = MuxRuntime::new(
        ManualClock::new(1_000),
        target,
        MockAudioBackend::new(),
        true,
    )?;
    let _ = rt.apply_config_map(json!({ "display.mode": "fun" }).as_object().ok_or("obj")?)?;
    let (rt_fun_scene, _) = rt.build_scene(1_440, 900, 1.0)?;
    assert!(
        !rt_fun_scene
            .quads
            .iter()
            .any(|q| q.kind.starts_with("slot_sprite_frame_")),
        "WiredHabitatSlotBridge must decode real 512x256 buddy atlas (zero fallback quad)"
    );
    assert!(
        !rt_fun_scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite")
            && rt_fun_scene
                .sprites
                .iter()
                .any(|s| s.id == "buddy_ambient_sprite" && s.tex_w == 64 && s.tex_h == 64),
        "Live SlotCanvas ambient sprite must replace static left_rail buddy sprite cleanly"
    );
    Ok(())
}

#[test]
fn real_512x256_png32_buddy_sheet_loads_embedded_and_owo_home_override() -> TestResult {
    let owo_bot = load_buddy_sprite_sheet(None, "owo_bot", 1)?;
    assert_eq!((owo_bot.width(), owo_bot.height()), (512, 256));
    assert_eq!((owo_bot.cols(), owo_bot.rows()), (8, 4));
    let frame0 = owo_bot.extract_frame_rgba(0);
    assert_eq!(frame0.len(), 64 * 64 * 4);
    assert!(
        frame0.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
        "owo_bot frame 0 must contain visible non-transparent pixel-art pixels"
    );

    let pincer = load_buddy_sprite_sheet(None, "pincer", 2)?;
    assert_eq!((pincer.width(), pincer.height()), (512, 256));
    assert_ne!(owo_bot.extract_frame_rgba(0), pincer.extract_frame_rgba(0));

    // Verify `$OWO_HOME/buddy/global/buddies/<id>/sheet.png` override takes precedence cleanly.
    let tmp = TempDir::new("buddy-sheet")?;
    let override_dir = tmp
        .path()
        .join("buddy")
        .join("global")
        .join("buddies")
        .join("custom_crab");
    fs::create_dir_all(&override_dir)?;
    let spec_pincer = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("spec")
        .join("buddies")
        .join("pincer")
        .join("sheet.png");
    fs::copy(&spec_pincer, override_dir.join("sheet.png"))?;

    let custom = load_buddy_sprite_sheet(Some(tmp.path()), "custom_crab", 3)?;
    assert_eq!((custom.width(), custom.height()), (512, 256));
    assert_eq!(custom.extract_frame_rgba(0), pincer.extract_frame_rgba(0));
    Ok(())
}

#[test]
fn live_ptyd_zsh_shell_and_owod_log_subscribe_metric_stream() -> TestResult {
    let tmp = TempDir::new("live-ptyd-log")?;
    let sock_path = tmp.path().join("owod.sock");

    // 1. Start live `owod` microkernel hub with `owo-log.db` enabled so `log.subscribe` emits real records.
    let hub_dir = tmp.path().join("hub");
    fs::create_dir_all(&hub_dir)?;
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    // 2. Start live `owo-ptyd` daemon connected to `owod.sock`.
    let ptyd_cfg = PtydConfig::in_dir(&tmp.path().join("ptyd"));
    let ptyd_service = PtydService::open(ptyd_cfg)?;
    let mut ptyd_daemon = PtydDaemon::start(sock_path.clone(), ptyd_service)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ptyd_daemon.is_connected() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        ptyd_daemon.is_connected(),
        "owo-ptyd failed to connect to owod"
    );

    // 3. Start `MuxRuntime` connected to `owod.sock` via `run_owod_mux_loop`.
    let target = SceneRasterTarget::new()?;
    let rt = Arc::new(Mutex::new(
        MuxRuntime::new(UptimeClock::new(), target, MockAudioBackend::new(), false)?
            .with_owo_home(tmp.path().to_path_buf()),
    ));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_rt = Arc::clone(&rt);
    let mux_stop_clone = Arc::clone(&mux_stop);
    let mux_sock = sock_path.clone();
    let mux_thread = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_stop_clone));

    // Wait for `run_owod_mux_loop` to auto-create the live PTY session and attach `socketpair` FD.
    let attach_deadline = Instant::now() + Duration::from_secs(6);
    let mut attached = false;
    while Instant::now() < attach_deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().terminal().is_attached() && guard.live_pty_session_id().is_some() {
                attached = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        attached,
        "owo-mux must auto-create & attach a live owo-ptyd socketpair PTY stream"
    );

    // 4. Write an echo command into the live PTY and verify output arrives in TerminalPane!
    {
        let mut guard = rt.lock().map_err(|_| "rt lock poisoned")?;
        let _ = guard.write_active_terminal(b"echo OWO_V16_LIVE_PTY_OK\r")?;
    }
    let echo_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_echo = false;
    while Instant::now() < echo_deadline {
        if let Ok(mut guard) = rt.lock() {
            let _ = guard.poll_active_terminal();
            let screen_text = guard.shell().terminal().screen().visible_lines().join("\n");
            if screen_text.contains("OWO_V16_LIVE_PTY_OK") {
                saw_echo = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_echo,
        "Live owo-ptyd PTY echo output must stream directly into TerminalPane::screen"
    );

    // 5. Emit a live `metric.v16_test` log record via `owod` and verify `log.subscribe` feeds MonitorWireState!
    let mut log_client = CtlClient::connect_with_policy(
        &sock_path,
        Duration::from_secs(3),
        &PeerAuthPolicy::default(),
    )?;
    let _ = log_client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: Some("test-emitter".into()),
            version: "2.0.0".into(),
            pid: std::process::id(),
            instance_id: "v16-metric-test".into(),
        },
        capabilities: vec![],
        features: vec![FEATURE_SCM_RIGHTS.into()],
        required_features: vec![],
    })?;
    let mut log_params = Map::new();
    log_params.insert("level".into(), Value::String("debug".into()));
    log_params.insert("kind".into(), Value::String("event".into()));
    log_params.insert("service".into(), Value::String("ptyd".into()));
    log_params.insert("message".into(), Value::String("metric.ptyd_frame".into()));
    log_params.insert(
        "payload".into(),
        json!({ "duration_us": 420, "phase": "pty_write" }),
    );
    let _ = log_client.call("log.emit", log_params)?;

    let log_deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_metric = false;
    while Instant::now() < log_deadline {
        if let Ok(guard) = rt.lock() {
            if guard
                .shell()
                .monitor_wire()
                .wire_frames()
                .iter()
                .any(|f| f.method == "metric.ptyd_frame" && f.latency_us == 420)
            {
                saw_metric = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_metric,
        "Live owod log.subscribe must deliver metric.* debug timings into MonitorWireState"
    );

    // Clean teardown
    mux_stop.store(true, Ordering::Release);
    let _ = mux_thread.join();
    ptyd_daemon.stop();
    server.stop();
    Ok(())
}
