//! Variant `#16` full shell integration tests (`OwO-Workshop/owo-core-v2#65`):
//! - Exact V16 layout geometry (`12px/14px` padding, `46px` top bar, `10px/12px` gaps, `288px` left rail, `316px` right panel)
//!   and strict §3.4 Boring vs Fun layout rect equality.
//! - Non-flat pixel richness & `SceneRasterTarget` pixel parity across `HeadlessMuxHost::capture_png`
//!   (both Boring and Fun modes, plus all interactive modals).
//! - Full interactive click, keyboard chord, `cmd_held`, and scrollback routing across every Wave B component.
//! - Real `512x256` PNG-32 buddy sheet loading (`owo_bot`, `pincer`, and `$OWO_HOME` override).
//! - Live `owo-ptyd` `zsh` PTY stream + `owod` `log.subscribe` (`metric.*` -> `MonitorWireState`) integration.

mod common;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    ClientIdentity, Clock, CtlClient, FEATURE_SCM_RIGHTS, HelloParams, InjectBatchParams,
    InjectEvent, LayoutRect, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR, PeerAuthPolicy, PeerRole, UptimeClock,
};
use owo_mux::ChromeStyle;
use owo_mux::MonitorOverlay;
use owo_mux::atlas_cache::{ALL_BUDDIES, decode_png_rgba};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::headless::DOUBLE_TAP_WINDOW_MS;
use owo_mux::headless::{
    CaptureModal, CapturePopover, HeadlessCaptureState, HeadlessMuxHost, LEFT_RAIL_WIDTH,
    RIGHT_PANEL_WIDTH, SHELL_GAP_X, SHELL_GAP_Y, SHELL_PAD_X, SHELL_PAD_Y, STATUS_STRIP_HEIGHT,
    TOP_BAR_HEIGHT,
};
use owo_mux::px_icon::{BuddyAccessory, BuddyHat};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, MuxRenderTarget, Z_BACKDROP, Z_CHROME_ORNAMENT,
    Z_MODAL, Z_MODAL_ORNAMENT,
};
use owo_mux::right_panel::RightPanelTab;
use owo_mux::runtime_bridge::{MuxRuntime, run_owod_mux_loop};
use owo_mux::shell::{
    BoringShell, BuddyPickerTab, PanelFocus, compute_v16_layout, load_buddy_sprite_sheet,
    terminal_grid_for_viewport,
};
use owo_mux::terminal_workspace::TelemetryStripData;
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{Map, Value, json};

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
        meta: false,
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
    assert_eq!(rows_open, 35);
    assert_eq!(rows_open, rows_closed);

    // Verify §3.4 Strict Layout Invariance on BoringShell::build_scene across Boring & Fun.
    let mut shell = BoringShell::new();
    common::load_shipped_packs_into_shell(&mut shell);
    let (boring_scene, boring_rects) = shell.build_scene(1_440, 900, 1.0, 1_000)?;
    assert!(
        !boring_scene.sprites.iter().any(|s| {
            (s.tex_w == 64 && s.tex_h == 64)
                || s.id.contains("buddy")
                || s.id.starts_with("hab_")
                || s.z_layer == Z_BACKDROP
                || s.z_layer == Z_CHROME_ORNAMENT
                || s.z_layer == Z_MODAL_ORNAMENT
        }),
        "Boring mode must emit ZERO buddy, habitat, backdrop, or ornament sprites"
    );
    assert!(
        !boring_scene.quads.iter().any(|q| {
            q.z_layer == Z_BACKDROP
                || q.z_layer == Z_CHROME_ORNAMENT
                || q.z_layer == Z_MODAL_ORNAMENT
        }) && boring_scene.glows.is_empty(),
        "Boring mode must emit ZERO Z_BACKDROP / Z_CHROME_ORNAMENT / Z_MODAL_ORNAMENT art"
    );
    assert_eq!(shell.fun_assets_loaded(), 0);
    assert!(shell.select_biome("ancient-temple"));
    let (fun_scene, fun_rects) = shell.build_scene(1_440, 900, 1.0, 1_000)?;
    assert_eq!(
        boring_rects, fun_rects,
        "§3.4 Strict Layout Invariant: Boring and Fun canonical layout_rects MUST match bit-for-bit"
    );
    assert!(
        fun_scene
            .sprites
            .iter()
            .any(|s| s.tex_w == 64 && s.tex_h == 64),
        "Fun mode must emit real 64x64 pixel-art buddy sprites on habitat & session cards"
    );
    assert!(
        fun_scene.quads.iter().any(|q| q.z_layer == Z_BACKDROP)
            || fun_scene.glows.iter().any(|g| g.z_layer == Z_BACKDROP),
        "Fun mode must emit living biome backdrop art at Z_BACKDROP"
    );
    assert!(
        fun_scene
            .sprites
            .iter()
            .any(|s| s.z_layer == Z_CHROME_ORNAMENT)
            || fun_scene
                .quads
                .iter()
                .any(|q| q.z_layer == Z_CHROME_ORNAMENT),
        "Fun mode must emit biome frame ornaments at Z_CHROME_ORNAMENT"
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
    shell.terminal_mut().feed_bytes(
        b"\x1b[1;32mowo@mac\x1b[0m \x1b[38;2;245;158;11m~/owo-core-v2\x1b[0m $ cargo test --workspace\r\nrunning 65 tests ... ok\r\n",
    );
    shell.set_telemetry(TelemetryStripData {
        ctx_pct: Some(42),
        five_h_pct: Some(18),
        seven_d_pct: Some(33),
        pace_delta_pct: None,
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
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome("ancient-temple");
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
        let modal_text_count = modal_scene
            .texts
            .iter()
            .filter(|t| t.z_layer >= Z_MODAL)
            .count();
        assert!(
            modal_text_count >= 10,
            "Modal must render rich 0xProto title & rows rather than a flat unlabeled box (got {modal_text_count})"
        );
        assert!(
            modal_scene
                .sprites
                .iter()
                .any(|s| s.z_layer == Z_MODAL_ORNAMENT)
                || modal_scene
                    .quads
                    .iter()
                    .any(|q| q.z_layer == Z_MODAL_ORNAMENT),
            "Fun-mode modal must mount biome ornaments at Z_MODAL_ORNAMENT"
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
    common::load_shipped_packs_into_shell(&mut shell);

    // Seed enough terminal lines to populate scrollback history.
    for i in 0..48 {
        shell
            .terminal_mut()
            .feed_bytes(format!("line {i:02}\r\n").as_bytes());
    }
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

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

    // 2. Select pixel biome `ancient-temple`, then palette next/prev cycles unified biomes.
    assert!(shell.select_biome("ancient-temple"));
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

    // 4. Right panel tabs (Tickets / Speak / Files) + Speak dictation insert to PTY + Cmd+\ toggle.
    let (speak_pty_client, mut speak_pty_peer) = std::os::unix::net::UnixStream::pair()?;
    speak_pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(speak_pty_client)?;
    for idx in 0..48 {
        shell
            .terminal_mut()
            .feed_bytes(format!("scrollback line {idx}\r\n").as_bytes());
    }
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
    let inserted = drain_pty_nonblocking(&mut speak_pty_peer)?;
    assert!(
        !inserted.is_empty() && !inserted.ends_with(b"\r"),
        "Speak insert must paste transcript directly to PTY without trailing CR"
    );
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
            click_target("wire_replay_prev"),
            click_target("wire_replay_live"),
            click_target("monitor_close"),
        ]),
        &clock,
    )?;
    assert_eq!(shell.monitor_wire().mode(), MonitorOverlay::Closed);
    assert_eq!(shell.monitor_wire().wire_frames().len(), frames_before);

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

    // 7. Left-rail session switching isolates per-session terminals; returning to mux-dev
    //    restores its 48-line scrollback cleanly and scrolls via InjectEvent::Scroll.
    let first_id = shell.left_rail().sessions()[0].id.clone();
    let second_id = shell.left_rail().sessions()[1].id.clone();
    let _ = shell.inject_batch(
        &batch(vec![click_target(&format!("session_tile_{second_id}"))]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), second_id);
    assert_eq!(shell.terminal().session_id(), second_id);

    let _ = shell.inject_batch(
        &batch(vec![click_target(&format!("session_tile_{first_id}"))]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), first_id);
    assert_eq!(shell.terminal().session_id(), first_id);

    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: 600.0,
            y: 400.0,
            dx: 0.0,
            dy: 6.0,
        }]),
        &clock,
    )?;
    assert!(shell.terminal().with_vt(|vt| vt.scroll_offset()) > 0);
    shell.scroll_terminal(-100);
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    // 8. Command Palette search + click executes action cleanly, and modal scrim click dismisses modal.
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("k", &["cmd"], 1),
            InjectEvent::Text {
                text: "session picker".into(),
            },
            click_target("cmd_palette_item_open_session_picker"),
        ]),
        &clock,
    )?;
    let (picker_scene, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let picker_rect = find_rect(&rects, "session_picker").ok_or("missing session_picker")?;
    // Verify strict z-layer ordering prevents underlying Z_PANEL terminal text from bleeding
    // above the Z_MODAL picker panel (while still letting dimmed lines peek around modal margins).
    let picker_quad = picker_scene
        .quads
        .iter()
        .find(|q| q.id == "session_picker")
        .ok_or("missing session_picker quad")?;
    assert_eq!(picker_quad.z_layer, Z_MODAL);
    assert!(picker_rect.width >= 240.0);
    assert!(
        picker_scene
            .texts
            .iter()
            .filter(|t| t.id.starts_with("term_"))
            .all(|t| t.z_layer < Z_MODAL),
        "underlying terminal texts must remain strictly below Z_MODAL"
    );
    // Clicking outside modal (top-left corner) hits modal_scrim and closes session_picker.
    let res = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: 6.0,
            y: 6.0,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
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
    let tmp = TempDir::new("interactive-wired-habitat")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;
    let target = SceneRasterTarget::new()?;
    let mut rt = MuxRuntime::new(ManualClock::new(1_000), target, MockAudioBackend::new())?
        .with_owo_home(tmp.path().to_path_buf());
    let _ = rt.apply_config_map(
        json!({ "display.biome": "ancient-temple" })
            .as_object()
            .ok_or("obj")?,
    )?;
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
    let tmp = TempDir::new("buddy-sheet")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;

    let owo_bot = load_buddy_sprite_sheet(Some(tmp.path()), "owo_bot", 1)?;
    assert_eq!((owo_bot.width(), owo_bot.height()), (512, 256));
    assert_eq!((owo_bot.cols(), owo_bot.rows()), (8, 4));
    let frame0 = owo_bot.extract_frame_rgba(0);
    assert_eq!(frame0.len(), 64 * 64 * 4);
    assert!(
        frame0.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
        "owo_bot frame 0 must contain visible non-transparent pixel-art pixels"
    );

    let pincer = load_buddy_sprite_sheet(Some(tmp.path()), "pincer", 2)?;
    assert_eq!((pincer.width(), pincer.height()), (512, 256));
    assert_ne!(owo_bot.extract_frame_rgba(0), pincer.extract_frame_rgba(0));

    // Verify `$OWO_HOME/buddy/global/buddies/<id>/sheet.png` override takes precedence cleanly.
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
        MuxRuntime::new(UptimeClock::new(), target, MockAudioBackend::new())?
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
            let screen_text = guard
                .shell()
                .terminal()
                .with_vt(|vt| vt.visible_lines())
                .join("\n");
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

    // 5. Open Wire Inspector (`log.subscribe` is lazy per #144), emit a live `metric.ptyd_frame`
    //    log record via `owod`, and verify `log.subscribe` feeds MonitorWireState!
    {
        let mut guard = rt.lock().map_err(|_| "rt lock poisoned")?;
        let _ = guard.shell_mut().monitor_wire_mut().on_cmd_m(true);
    }
    let sub_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < sub_deadline {
        if let Ok(guard) = rt.lock() {
            if guard
                .shell()
                .monitor_wire()
                .wire_frames()
                .iter()
                .any(|f| f.method == "log.subscribe")
            {
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }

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

#[test]
fn wave3_overgrown_modals_helper_hallway_session_picker_buddy_customizer_and_ticket_detail()
-> TestResult {
    let clock = ManualClock::new(50_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome_recorded("ancient-temple", clock.now_ms());

    // 1. Overgrown Command Palette: search, arrow navigation, Enter execute, Z_MODAL_ORNAMENT.
    let res = shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 1)]), &clock)?;
    assert!(res.command_palette_open);
    let (pal_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        pal_scene
            .texts
            .iter()
            .any(|t| t.text == "COMMAND PALETTE" && t.z_layer == Z_MODAL)
    );
    assert!(
        pal_scene
            .texts
            .iter()
            .any(|t| t.text == "navigate" && t.z_layer == Z_MODAL)
    );
    assert!(
        pal_scene
            .sprites
            .iter()
            .any(|s| s.z_layer == Z_MODAL_ORNAMENT)
    );

    // Filter to Helper and press Enter -> opens Master OwO Helper Hallway!
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "master owo helper".into(),
            },
            key_tap("enter", &[], 1),
        ]),
        &clock,
    )?;
    assert!(!res.command_palette_open);
    assert!(res.helper_modal_open);

    // 2. Master OwO Helper Hallway: quick chips + commands + click-to-walk + celebrate/coffee_sip.
    let (helper_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        helper_scene
            .sprites
            .iter()
            .any(|s| s.id == "helper_hallway_bg")
    );
    assert!(
        helper_scene
            .sprites
            .iter()
            .any(|s| s.id == "helper_hallway_buddy")
    );
    assert!(
        helper_scene
            .texts
            .iter()
            .any(|t| t.text == "MASTER OWO HELPER")
    );

    let _ = shell.inject_batch(
        &batch(vec![
            click_target("helper_chip_status"),
            click_target("helper_chip_celebrate"),
            click_target("helper_chip_coffee_sip"),
            InjectEvent::Text {
                text: "/biome space".into(),
            },
            key_tap("enter", &[], 1),
            InjectEvent::Text {
                text: "/buddy neko".into(),
            },
            key_tap("enter", &[], 1),
            click_target("helper_hallway_stage"),
        ]),
        &clock,
    )?;
    assert_eq!(shell.palette_id(), "space");
    assert_eq!(shell.left_rail().habitat().helper_buddy_id(), "neko");
    assert!(
        shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("owod 0.0% idle"))
    );
    assert!(
        shell
            .monitor_wire()
            .wire_frames()
            .iter()
            .any(|f| f.method == "buddy.animate")
    );

    // 3. New OwO Session Picker (Core v2 ONLY — 6 built-in sessions, zero parked plugin studios).
    let res = shell.inject_batch(
        &batch(vec![key_tap("escape", &[], 1), key_tap("n", &["cmd"], 2)]),
        &clock,
    )?;
    assert!(res.session_picker_open);
    let (picker_scene, picker_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        picker_scene
            .texts
            .iter()
            .any(|t| t.text == "NEW OWO SESSION")
    );
    assert!(
        picker_scene
            .texts
            .iter()
            .any(|t| t.text == "CORE V2 SESSIONS")
    );
    let core_cards: Vec<_> = picker_rects
        .iter()
        .filter(|r| r.id.starts_with("session_picker_core_"))
        .collect();
    assert_eq!(
        core_cards.len(),
        6,
        "must render strictly 6 Core v2 sessions"
    );
    for parked in ["owo-pixel", "owo-engine", "owo-print", "owo-maker"] {
        assert!(
            !picker_scene.texts.iter().any(|t| t.text.contains(parked)),
            "parked plugin studio '{parked}' must NOT appear in Core v2 Session Picker"
        );
    }
    let _ = shell.inject_batch(
        &batch(vec![click_target("session_picker_core_prod-api")]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), "prod-api");

    // 4. 456px Buddy Customizer: clicking inactive session_avatar_<id> selects it first (#399),
    //    then clicking the active session's avatar opens the Buddy Customizer (16 buddies + 13 hats + 12 accessories).
    let select_res =
        shell.inject_batch(&batch(vec![click_target("session_avatar_mux-dev")]), &clock)?;
    assert_eq!(shell.left_rail().active_session_id(), "mux-dev");
    assert!(!select_res.buddy_picker_open);
    let res = shell.inject_batch(&batch(vec![click_target("session_avatar_mux-dev")]), &clock)?;
    assert!(res.buddy_picker_open);
    assert_eq!(shell.buddy_picker_tab(), BuddyPickerTab::Buddy);
    let (bp_scene, bp_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        bp_scene
            .sprites
            .iter()
            .any(|s| s.id == "buddy_dressing_room")
    );
    let buddy_opts: Vec<_> = bp_rects
        .iter()
        .filter(|r| r.id.starts_with("buddy_opt_"))
        .collect();
    assert_eq!(buddy_opts.len(), ALL_BUDDIES.len());

    // Pick 'moth', switch to HAT tab (13 hats) and pick 'crown', switch to ACCESSORY tab (12) and pick 'shades'.
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("buddy_opt_moth"),
            click_target("buddy_tab_hat"),
        ]),
        &clock,
    )?;
    let (_, hat_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_eq!(
        hat_rects
            .iter()
            .filter(|r| r.id.starts_with("buddy_hat_"))
            .count(),
        BuddyHat::ALL.len()
    );
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("buddy_hat_crown"),
            click_target("buddy_tab_accessory"),
        ]),
        &clock,
    )?;
    let (_, acc_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_eq!(
        acc_rects
            .iter()
            .filter(|r| r.id.starts_with("buddy_acc_"))
            .count(),
        BuddyAccessory::ALL.len()
    );
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("buddy_acc_shades"),
            click_target("buddy_picker_close"),
        ]),
        &clock,
    )?;
    assert!(!shell.buddy_picker_open());
    let updated = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "mux-dev")
        .ok_or("missing mux-dev")?;
    assert_eq!(updated.buddy_id, "moth");
    assert_eq!(updated.hat, BuddyHat::Crown);
    assert_eq!(updated.accessory, BuddyAccessory::Shades);

    // 5. Ticket Detail Modal: clicking right_ticket_140 opens overgrown modal; close dismisses it.
    let res = shell.inject_batch(&batch(vec![click_target("right_ticket_140")]), &clock)?;
    assert!(res.ticket_modal_open);
    let (ticket_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        ticket_scene
            .quads
            .iter()
            .any(|q| q.id == "ticket_detail_modal" && q.z_layer == Z_MODAL)
    );
    let res = shell.inject_batch(&batch(vec![click_target("ticket_modal_close")]), &clock)?;
    assert!(!res.ticket_modal_open);
    Ok(())
}

#[test]
fn wave3_double_tap_260ms_chords_pending_cmd_n_cancel_and_panel_focus_ring() -> TestResult {
    let clock = ManualClock::new(80_000);
    let mut shell = BoringShell::new();
    let count0 = shell.left_rail().sessions().len();

    // 1. Single Cmd+N defers spawn for 260ms; Cmd+N tap-2 within 260ms cancels with zero orphan session!
    let _ = shell.inject_batch(&batch(vec![key_tap("n", &["cmd"], 1)]), &clock)?;
    assert!(shell.has_pending_chords());
    assert_eq!(shell.left_rail().sessions().len(), count0);
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::AdvanceMs { ms: 180 },
            key_tap("n", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert!(res.session_picker_open);
    assert!(!shell.has_pending_chords());
    assert_eq!(shell.left_rail().sessions().len(), count0);
    assert!(shell.take_pty_actions().is_empty());

    // 2. Single Cmd+N followed by >= 260ms wait fires poll_pending_chords and spawns one quick session!
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("escape", &[], 1),
            InjectEvent::AdvanceMs { ms: 400 },
            key_tap("n", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().sessions().len(), count0);
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::AdvanceMs {
            ms: DOUBLE_TAP_WINDOW_MS + 10,
        }]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().sessions().len(), count0 + 1);
    assert!(!shell.has_pending_chords());

    // 3. First Cmd+Arrow enters LeftRail; Cmd+ArrowLeft/Right x2 switches panels; mouse click clears it!
    let _ = shell.inject_batch(&batch(vec![key_tap("arrowleft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));
    let (focus_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        focus_scene
            .quads
            .iter()
            .any(|q| q.id == "panel_focus_ring_top")
    );

    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("arrowright", &["cmd"], 2)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("arrowleft", &["cmd"], 2)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));

    // Clicking any non-popover target clears focus ring AND dismisses open Auth / Palette popovers!
    let _ = shell.inject_batch(&batch(vec![click_target("top_bar_auth")]), &clock)?;
    assert!(shell.top_bar().auth_popover_open);
    assert_eq!(shell.focused_panel(), None);
    let _ = shell.inject_batch(&batch(vec![click_target("right_tab_files")]), &clock)?;
    assert!(!shell.top_bar().auth_popover_open);
    Ok(())
}

#[test]
fn wave3_habitat_settings_bidirectional_sync_pty_speak_and_drag_to_folder() -> TestResult {
    let clock = ManualClock::new(90_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome_recorded("ancient-temple", clock.now_ms());

    // 1. Habitat buddy single-click opens Buddy Picker WITHOUT cycling species (#148); close it, then ground click walks!
    let b0 = shell.left_rail().habitat().helper_buddy_id().to_owned();
    let _ = shell.inject_batch(&batch(vec![click_target("habitat_buddy")]), &clock)?;
    assert_eq!(shell.left_rail().habitat().helper_buddy_id(), b0);
    assert!(shell.buddy_picker_open());
    let _ = shell.inject_batch(&batch(vec![click_target("buddy_picker_close")]), &clock)?;
    assert!(!shell.buddy_picker_open());
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: 44.0,
                y: 120.0,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            InjectEvent::AdvanceMs { ms: 200 },
        ]),
        &clock,
    )?;
    assert!(shell.left_rail().habitat().target_x < 60.0);

    // 2. Clicking `session_reconnect_prod-api` clears DISCONNECTED cleanly.
    let _ = shell.inject_batch(
        &batch(vec![click_target("session_reconnect_prod-api")]),
        &clock,
    )?;
    let prod = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "prod-api")
        .ok_or("missing prod-api")?;
    assert!(!prod.is_disconnected());

    // 3. Bidirectional Settings sync + config_rev + Undo & rev rollback + top-bar sync.
    let rev0 = shell.settings().config_rev();
    let _ = shell.inject_batch(&batch(vec![click_target("top_bar_palette_next")]), &clock)?;
    let biome_after_next = shell.palette_id().to_owned();
    assert!(shell.settings().config_rev() > rev0);
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("/", &["cmd"], 1),
            click_target("settings_toggle_display.reduce_motion"),
        ]),
        &clock,
    )?;
    assert!(shell.reduce_motion());
    let _ = shell.inject_batch(
        &batch(vec![click_target("settings_val_display.biome_cycle")]),
        &clock,
    )?;
    let biome_after_cycle = shell.palette_id().to_owned();
    assert_ne!(biome_after_cycle, biome_after_next);

    // Undo restores previous biome!
    let _ = shell.inject_batch(&batch(vec![click_target("settings_undo")]), &clock)?;
    assert_eq!(shell.palette_id(), biome_after_next);
    let _ = shell.inject_batch(&batch(vec![click_target("settings_close")]), &clock)?;

    // 4. Direct PTY typing + Speak insert directly to PTY (bracketed when ?2004h, no trailing CR).
    let (pty_client, mut pty_peer) = std::os::unix::net::UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(pty_client)?;
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("terminal_viewport"),
            InjectEvent::Text {
                text: "echo line1".into(),
            },
            key_tap("enter", &[], 1),
        ]),
        &clock,
    )?;
    assert_eq!(drain_pty_nonblocking(&mut pty_peer)?, b"echo line1\r");

    shell.terminal_mut().feed_bytes(b"\x1b[?2004h");
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("right_tab_speak"),
            click_target("speak_insert_0"),
        ]),
        &clock,
    )?;
    let speak_bytes = drain_pty_nonblocking(&mut pty_peer)?;
    let speak_str = std::str::from_utf8(&speak_bytes)?;
    assert!(
        speak_str.starts_with("\x1b[200~")
            && speak_str.contains("cargo test -p owo-mux-core")
            && speak_str.ends_with("\x1b[201~"),
        "Speak insert under ?2004h must frame transcript with bracketed paste and no trailing CR, got {speak_str:?}"
    );

    // 5. Drag session card onto another folder header moves it cleanly.
    let (_, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let remote_hdr = find_rect(&rects, "folder_hdr_Remote").ok_or("missing folder_hdr_Remote")?;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                target_id: Some("session_tile_mini-shell".into()),
            },
            InjectEvent::PointerMove {
                x: remote_hdr.x + 12.0,
                y: remote_hdr.y + 8.0,
            },
            InjectEvent::PointerUp {
                x: remote_hdr.x + 12.0,
                y: remote_hdr.y + 8.0,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    let moved = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "mini-shell")
        .ok_or("missing mini-shell")?;
    assert_eq!(moved.folder, "Remote");
    Ok(())
}

#[test]
fn wave3_headless_capture_state_presets_and_multi_session_live_pty_map() -> TestResult {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    // 1. Multi-session live PTY map preserves independent VT100 screens across switches.
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let (mux_a, mut pty_a) = UnixStream::pair()?;
    let (mux_b, mut pty_b) = UnixStream::pair()?;
    shell.attach_pty_stream_for_session("mux-dev", mux_a)?;
    shell.attach_pty_stream_for_session("mini-shell", mux_b)?;

    pty_a.write_all(b"SESSION_A_MARKER\r\n")?;
    pty_b.write_all(b"SESSION_B_MARKER\r\n")?;
    pty_a.flush()?;
    pty_b.flush()?;
    let _ = shell.poll_active_terminal()?;

    assert!(
        shell
            .terminal()
            .with_vt(|vt| vt.visible_lines())
            .join("\n")
            .contains("SESSION_A_MARKER")
    );

    let clock = ManualClock::new(10_000);
    let _ = shell.inject_batch(
        &batch(vec![click_target("session_tile_mini-shell")]),
        &clock,
    )?;
    let _ = shell.poll_active_terminal()?;
    assert!(
        shell
            .terminal()
            .with_vt(|vt| vt.visible_lines())
            .join("\n")
            .contains("SESSION_B_MARKER")
    );
    assert!(
        !shell
            .terminal()
            .with_vt(|vt| vt.visible_lines())
            .join("\n")
            .contains("SESSION_A_MARKER")
    );

    // 2. HeadlessCaptureState presets switch biomes, palettes, popovers, modals, tabs, collapse-right.
    let state = HeadlessCaptureState {
        biome: Some(HeadlessCaptureState::validate_biome("christmas")?),
        palette: None,
        popover: Some(CapturePopover::Biome),
        modal: Some(CaptureModal::Settings),
        tab: Some(HeadlessCaptureState::parse_tab("speak")?),
        collapse_right: true,
    };
    shell.apply_capture_state(&state, 2_000);
    assert_eq!(shell.chrome_style(), ChromeStyle::Pixel);
    assert_eq!(shell.palette_id(), "christmas");
    assert!(shell.settings().is_open);
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Speak);
    assert!(!shell.right_panel().is_open);
    Ok(())
}

#[test]
fn round2_polish_hats_wire_scrub_buddy_focus_cmd_b_resize_and_biome_chrome() -> TestResult {
    use owo_mux::left_rail::HabitatState;
    use owo_mux::px_icon::BuddyHat;
    use owo_mux::shell::PtyShellAction;

    // 1. Demo terminal starts sized for default 1440px viewport (~92 cols), never splitting "online".
    let mut shell = BoringShell::with_v16_demo_workspace();
    assert!(
        shell.terminal().with_vt(|vt| vt.cols()) >= 90,
        "seeded demo terminal must fit >=90 cols, got {}",
        shell.terminal().with_vt(|vt| vt.cols())
    );
    let demo_lines = shell.terminal().with_vt(|vt| vt.visible_lines()).join("\n");
    assert!(
        demo_lines.contains("speak: online"),
        "speak: online must not wrap mid-word:\n{demo_lines}"
    );

    // 2. Cmd+B toggles right panel AND immediately resizes active PTY/VT100 columns.
    let cols_before = shell.terminal().with_vt(|vt| vt.cols());
    let _ = shell.take_pty_actions();
    let clock = ManualClock::new(20_000);
    let _ = shell.inject_batch(&batch(vec![key_tap("b", &["cmd"], 1)]), &clock)?;
    assert!(!shell.right_panel().is_open);
    let cols_collapsed = shell.terminal().with_vt(|vt| vt.cols());
    assert!(
        cols_collapsed > cols_before + 20,
        "Cmd+B collapse must expand terminal columns ({cols_before} -> {cols_collapsed})"
    );
    let pty_actions = shell.take_pty_actions();
    assert!(
        pty_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::ResizeSession { cols, .. } if *cols == cols_collapsed
        )),
        "Cmd+B must queue PtyShellAction::ResizeSession for live PTY"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("b", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.terminal().with_vt(|vt| vt.cols()), cols_before);

    // 3. Christmas Santa + Deep Ocean Scuba auto-hats apply both in HabitatState and under live
    //    WiredHabitatSlotBridge ambient rendering.
    let hab = HabitatState::default();
    assert_eq!(hab.effective_hat("christmas"), BuddyHat::Santa);
    assert_eq!(hab.effective_hat("deep-ocean"), BuddyHat::Scuba);
    assert_eq!(hab.effective_hat("ancient-temple"), BuddyHat::None);

    let target = SceneRasterTarget::new()?;
    let mut rt = MuxRuntime::new_demo(ManualClock::new(1_000), target, MockAudioBackend::new())?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    for biome in ["christmas", "deep-ocean"] {
        let _ = rt.apply_config_map(json!({ "display.biome": biome }).as_object().ok_or("obj")?)?;
        let (scene, _) = rt.build_scene(1_440, 900, 1.0)?;
        assert!(
            scene
                .sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_hat"),
            "{biome} under WiredHabitatSlotBridge must still render habitat_buddy_sprite_hat"
        );
    }

    // 4. Space top bar keeps §3.4 strict layout invariance (no inline LED shift), elevates
    //    controls above corner PCB traces, and retains non-layout-shifting frame LED ornaments;
    //    Sakura Shrine renders shoji texture across top bar/left/right/telemetry + gutter petals;
    //    Christmas garland and 4th of July bunting space out to <= 10 swags.
    let _ = rt.apply_config_map(
        json!({ "display.biome": "space" })
            .as_object()
            .ok_or("obj")?,
    )?;
    let (space_scene, _) = rt.build_scene(1_440, 900, 1.0)?;
    assert!(
        !space_scene
            .quads
            .iter()
            .any(|q| q.id == "top_bar_space_leds"),
        "Space top bar must not insert inline top_bar_space_leds (§3.4 Strict Layout Invariant)"
    );
    assert!(
        space_scene.quads.iter().any(|q| q.id == "orn_led_main")
            && space_scene.quads.iter().any(|q| q.id == "orn_led_right"),
        "Space biome must retain non-layout-shifting frame LED ornaments (orn_led_main, orn_led_right)"
    );
    let pcb_l_z = space_scene
        .sprites
        .iter()
        .find(|s| s.id == "orn_pcb_top_l")
        .map(|s| s.z_layer)
        .ok_or("missing orn_pcb_top_l")?;
    let pcb_r_z = space_scene
        .sprites
        .iter()
        .find(|s| s.id == "orn_pcb_top_r")
        .map(|s| s.z_layer)
        .ok_or("missing orn_pcb_top_r")?;
    let brand_z = space_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_brand")
        .map(|q| q.z_layer)
        .ok_or("missing top_bar_brand")?;
    assert!(
        brand_z > pcb_l_z && brand_z > pcb_r_z,
        "Space top-bar controls ({brand_z}) must render above corner PCB traces ({pcb_l_z}, {pcb_r_z})"
    );

    let _ = rt.apply_config_map(
        json!({ "display.biome": "sakura-shrine" })
            .as_object()
            .ok_or("obj")?,
    )?;
    let (sakura_scene, _) = rt.build_scene(1_440, 900, 1.0)?;
    assert!(
        sakura_scene
            .quads
            .iter()
            .any(|q| q.id == "orn_sakura_petal_0" && q.z_layer == Z_CHROME_ORNAMENT)
    );
    let sakura_tex_count = sakura_scene
        .quads
        .iter()
        .filter(|q| q.id.starts_with("ftex_sakura_"))
        .count();
    assert!(
        sakura_tex_count > 60,
        "Sakura shoji lattice must cover top bar, left rail, right panel, and telemetry strip"
    );

    let _ = rt.apply_config_map(
        json!({ "display.biome": "fourth-of-july" })
            .as_object()
            .ok_or("obj")?,
    )?;
    let (july_scene, _) = rt.build_scene(1_440, 900, 1.0)?;
    let bunting_swags = july_scene
        .sprites
        .iter()
        .filter(|s| s.id.starts_with("orn_july_bunting_sw_"))
        .count();
    assert!(
        (8..=10).contains(&bunting_swags),
        "4th of July bunting should space ~10 swags, got {bunting_swags}"
    );

    // 5. Wire Inspector `wire_replay_track` click AND pointer drag scrub replay_seq deterministically.
    let _ = shell.inject_batch(
        &batch(vec![key_tap("m", &["cmd"], 1), key_tap("m", &["cmd"], 1)]),
        &clock,
    )?;
    assert_eq!(shell.monitor_wire().mode(), MonitorOverlay::WireInspector);
    let (_, wire_rects) = shell.build_scene(1_440, 900, 1.0, 20_000)?;
    let track = find_rect(&wire_rects, "wire_replay_track").ok_or("missing wire_replay_track")?;
    let click_left_x = track.x + track.width * 0.1;
    let click_mid_y = track.y + track.height * 0.5;
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: click_left_x,
            y: click_mid_y,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        &clock,
    )?;
    let seq_after_click = shell
        .monitor_wire()
        .replay_seq()
        .ok_or("clicking left of wire_replay_track must enter replay mode")?;
    let drag_mid_x = track.x + track.width * 0.55;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: click_left_x,
                y: click_mid_y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: drag_mid_x,
                y: click_mid_y,
            },
            InjectEvent::PointerUp {
                x: drag_mid_x,
                y: click_mid_y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    let seq_after_drag = shell
        .monitor_wire()
        .replay_seq()
        .ok_or("dragging mid wire_replay_track must keep replay mode")?;
    assert!(
        seq_after_drag > seq_after_click,
        "dragging wire_replay_track right must advance replay_seq ({seq_after_click} -> {seq_after_drag})"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 6. Buddy Customizer keyboard focus ring moves cleanly on ArrowRight across Buddy/Hat/Accessory tabs.
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome("ancient-temple");
    let _ = shell.inject_batch(&batch(vec![click_target("session_avatar_mux-dev")]), &clock)?;
    let (s0, _) = shell.build_scene(1_440, 900, 1.0, 21_000)?;
    let ring0_x = s0
        .quads
        .iter()
        .find(|q| q.id == "buddy_picker_focus_ring_top")
        .map(|q| q.x)
        .ok_or("missing buddy_picker_focus_ring_top")?;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &[], 1)]), &clock)?;
    let (s1, _) = shell.build_scene(1_440, 900, 1.0, 21_050)?;
    let ring1_x = s1
        .quads
        .iter()
        .find(|q| q.id == "buddy_picker_focus_ring_top")
        .map(|q| q.x)
        .ok_or("missing moved buddy_picker_focus_ring_top")?;
    assert!(
        (ring1_x - ring0_x).abs() > 10.0,
        "ArrowRight must visibly move Buddy Customizer keyboard focus ring ({ring0_x} -> {ring1_x})"
    );
    Ok(())
}

#[test]
fn ticket_86_wired_habitat_roams_cycles_customizes_and_helper_hallway_walks() -> TestResult {
    let tmp = TempDir::new("ticket-86-wired-habitat")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;
    let target = SceneRasterTarget::new()?;
    let mut rt = MuxRuntime::new_demo(ManualClock::new(0), target, MockAudioBackend::new())?
        .with_owo_home(tmp.path().to_path_buf());
    let _ = rt.apply_config_map(
        json!({ "display.biome": "ancient-temple" })
            .as_object()
            .ok_or("obj")?,
    )?;

    // 1. Even with WiredHabitatSlotBridge mounted, autonomous roaming moves `buddy_ambient_sprite.x`!
    let (s0, _) = rt.build_scene(1_440, 900, 1.0)?;
    let amb0 = s0
        .sprites
        .iter()
        .find(|s| s.id == "buddy_ambient_sprite")
        .ok_or("missing initial buddy_ambient_sprite")?;
    let x0 = amb0.x;
    let pixels0 = amb0.rgba_pixels.clone();

    let mut now = 0u64;
    for _ in 0..30 {
        now += 100;
        let _ = rt.shell_mut().tick_animations(now);
    }
    let (s1, _) = rt.build_scene(1_440, 900, 1.0)?;
    let amb1 = s1
        .sprites
        .iter()
        .find(|s| s.id == "buddy_ambient_sprite")
        .ok_or("missing roaming buddy_ambient_sprite")?;
    assert!(
        (amb1.x - x0).abs() > 2.0,
        "WiredHabitatSlotBridge must let habitat pet roam autonomously ({x0} -> {})",
        amb1.x
    );

    // Clicking the live moving sprite coordinate directly hits `habitat_buddy` (tracking live x/y)!
    let live_click_res = rt.inject_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: amb1.x + 20.0,
            y: amb1.y + 20.0,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        1_440,
        900,
    )?;
    assert_eq!(
        live_click_res.dispatched[0].hit_target_id.as_deref(),
        Some("habitat_buddy"),
        "clicking live moving buddy_ambient_sprite coordinates must hit habitat_buddy"
    );
    assert!(
        rt.shell().buddy_picker_open(),
        "single-clicking live moving habitat_buddy must open Buddy Customizer"
    );
    let _ = rt.inject_in_viewport(&batch(vec![key_tap("Escape", &[], 1)]), 1_440, 900)?;

    // 2. Clicking ground walks the wired pet toward clicked X and updates facing flip.
    let stage = s1
        .quads
        .iter()
        .find(|q| q.id == "habitat_stage")
        .ok_or("missing habitat_stage quad")?;
    let click_right_x = stage.x + stage.width - 28.0;
    let click_y = stage.y + stage.height - 10.0;
    let _ = rt.inject_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: click_right_x,
            y: click_y,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        1_440,
        900,
    )?;
    for _ in 0..45 {
        now += 60;
        let _ = rt.shell_mut().tick_animations(now);
    }
    let (s_walk, _) = rt.build_scene(1_440, 900, 1.0)?;
    let amb_walk = s_walk
        .sprites
        .iter()
        .find(|s| s.id == "buddy_ambient_sprite")
        .ok_or("missing walked buddy_ambient_sprite")?;
    assert!(
        amb_walk.x > stage.x + 120.0,
        "ground click right must walk wired pet right (got {})",
        amb_walk.x
    );
    assert!(!amb_walk.flip_x, "walking right must face right");

    // 3. Single-click buddy opens Buddy Customizer WITHOUT cycling species; picking a buddy
    //    option updates species AND rendered `buddy_ambient_sprite` pixels.
    let before_species = rt
        .shell()
        .left_rail()
        .habitat()
        .helper_buddy_id()
        .to_owned();
    let _ = rt.inject_in_viewport(&batch(vec![click_target("habitat_buddy")]), 1_440, 900)?;
    let after_open_species = rt
        .shell()
        .left_rail()
        .habitat()
        .helper_buddy_id()
        .to_owned();
    assert_eq!(
        before_species, after_open_species,
        "single-clicking habitat_buddy must open Buddy Customizer without cycling species"
    );
    assert!(
        rt.shell().buddy_picker_open(),
        "single-clicking habitat_buddy must open Buddy Customizer"
    );
    let _ = rt.inject_in_viewport(&batch(vec![click_target("buddy_opt_moth")]), 1_440, 900)?;
    assert_eq!(rt.shell().left_rail().habitat().helper_buddy_id(), "moth");
    let (s_cycled, _) = rt.build_scene(1_440, 900, 1.0)?;
    let amb_cycled = s_cycled
        .sprites
        .iter()
        .find(|s| s.id == "buddy_ambient_sprite")
        .ok_or("missing cycled buddy_ambient_sprite")?;
    assert_ne!(
        amb_cycled.rgba_pixels, pixels0,
        "selecting a buddy species must update live buddy_ambient_sprite pixels"
    );
    let _ = rt.inject_in_viewport(&batch(vec![key_tap("Escape", &[], 1)]), 1_440, 900)?;

    // 4. Clicking alert bubble jumps to disconnected `prod-api`.
    assert_eq!(rt.shell().left_rail().active_session_id(), "mux-dev");
    let _ = rt.inject_in_viewport(&batch(vec![click_target("habitat_bubble")]), 1_440, 900)?;
    assert_eq!(rt.shell().left_rail().active_session_id(), "prod-api");

    // 5. Master OwO Helper Hallway (`Cmd+K x2`) buddy walks & hops smoothly when clicking floor.
    let _ = rt.inject_in_viewport(&batch(vec![key_tap("k", &["cmd"], 2)]), 1_440, 900)?;
    let (h0, _) = rt.build_scene(1_440, 900, 1.0)?;
    let hx0 = h0
        .sprites
        .iter()
        .find(|s| s.id == "helper_hallway_buddy")
        .map(|s| s.x)
        .ok_or("missing helper_hallway_buddy")?;
    let hrule = h0
        .quads
        .iter()
        .find(|q| q.id == "helper_hallway_rule")
        .ok_or("missing helper_hallway_rule quad")?;
    let _ = rt.inject_in_viewport(
        &batch(vec![InjectEvent::PointerClick {
            x: hrule.x + 60.0,
            y: hrule.y - 12.0,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        1_440,
        900,
    )?;
    let mut saw_fast = false;
    for _ in 0..10 {
        now += 20;
        if rt.shell_mut().tick_animations(now) {
            saw_fast = true;
        }
    }
    assert!(saw_fast, "helper hallway walk must demand 60Hz fast motion");
    let (h1, _) = rt.build_scene(1_440, 900, 1.0)?;
    let hx1 = h1
        .sprites
        .iter()
        .find(|s| s.id == "helper_hallway_buddy")
        .map(|s| s.x)
        .ok_or("missing walked helper_hallway_buddy")?;
    assert!(
        hx1 < hx0 - 15.0,
        "clicking left side of hallway floor must walk helper buddy left ({hx0} -> {hx1})"
    );
    Ok(())
}

#[test]
fn ticket_86_universal_cmd_arrow_enter_and_double_tap_intra_menu_navigation() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome("ancient-temple");

    // 1. Primary panels: Cmd+Right x2 opens closed RightPanel, Cmd+Down steps ticket focus ring,
    //    Enter opens Ticket Detail Modal, Cmd+Arrow cycles tickets, Enter closes.
    shell.right_panel_mut().is_open = false;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 2)]), &clock)?;
    assert!(shell.right_panel().is_open);
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    assert_eq!(shell.right_panel().focused_item_idx, Some(0));
    assert_eq!(
        shell.left_rail().pressed_key,
        Some(owo_mux::left_rail::KeybarKeyId::CmdNav),
        "Cmd+Arrow must flash keycap_nav"
    );

    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.right_panel().focused_item_idx, Some(1));
    let (rp_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        rp_scene
            .quads
            .iter()
            .any(|q| q.id == "right_ticket_141_kb_glow"),
        "focused Right Panel ticket card must render visible accent glow"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert_eq!(shell.right_panel().open_ticket_idx, Some(1));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.right_panel().open_ticket_idx, Some(2));
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(shell.right_panel().open_ticket_idx.is_none());

    // 2. Double-tap arrow intra-menu navigation on Right Panel: plain ArrowRight x2 AND Cmd+ArrowLeft x2.
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Tickets);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &[], 2)]), &clock)?;
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Speak);

    // Enter on Speak tab pastes focused transcript directly into attached PTY & focuses terminal!
    let (speak_client, mut speak_peer) = std::os::unix::net::UnixStream::pair()?;
    speak_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(speak_client)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    let pasted = drain_pty_nonblocking(&mut speak_peer)?;
    assert!(
        !pasted.is_empty() && !pasted.ends_with(b"\r"),
        "Enter on Speak tab must paste transcript to PTY without trailing CR"
    );
    assert_eq!(shell.focused_panel(), None);

    // Re-focus RightPanel via Cmd+ArrowRight x2 and test single Cmd+ArrowRight -> Files,
    // Enter toggles preview, single Cmd+ArrowLeft -> Speak.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 2)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Files);
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert_eq!(shell.right_panel().preview_artifact_idx, Some(0));

    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Speak);

    // 3. Left Rail: Cmd+ArrowLeft x2 switches to LeftRail, Cmd+Down cycles session,
    //    double-tap plain Left toggles folder collapse, Enter focuses Center.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 2)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));
    let before_sid = shell.left_rail().active_session_id().to_owned();
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &clock)?;
    assert_ne!(shell.left_rail().active_session_id(), before_sid);
    let active_folder = shell
        .left_rail()
        .active_session()
        .map(|s| s.folder.clone())
        .ok_or("active session missing")?;
    let was_collapsed = shell
        .left_rail()
        .folders()
        .iter()
        .find(|f| f.name == active_folder)
        .map(|f| f.collapsed)
        .unwrap_or(false);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &[], 2)]), &clock)?;
    let now_collapsed = shell
        .left_rail()
        .folders()
        .iter()
        .find(|f| f.name == active_folder)
        .map(|f| f.collapsed)
        .unwrap_or(false);
    assert_ne!(was_collapsed, now_collapsed);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &[], 2)]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), None);

    // 4. Command Palette (`Cmd+K`): Cmd+Down navigates rows, Enter executes.
    let _ = shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 1)]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &clock)?;
    let cp_res = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(!cp_res.command_palette_open);

    // 5. Auth Popover (`Cmd+U`): Cmd+Down focuses profiles & footer actions, Cmd+Right cycles providers, Enter activates.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("u", &["cmd"], 1)]), &clock)?;
    assert!(shell.top_bar().auth_popover_open);
    let prov0 = shell.top_bar().active_auth_provider_id.clone();
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert_ne!(shell.top_bar().active_auth_provider_id, prov0);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &clock)?;
    let (auth_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        auth_scene.quads.iter().any(|q| q.id.ends_with("_kb_glow")),
        "Auth Popover keyboard focus must render visible accent glow"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 6. Biome Popover: Cmd+Arrow navigates 2x5 biome grid with glow, Enter selects & closes.
    let _ = shell.inject_batch(&batch(vec![click_target("top_bar_palette_picker")]), &clock)?;
    assert!(shell.top_bar().palette_popover_open);
    let biome_before = shell.resolved_theme().palette_id;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    let (bio_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        bio_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("palette_opt_") && q.id.ends_with("_kb_glow")),
        "Biome Popover must render visible focus glow on focused card"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(!shell.top_bar().palette_popover_open);
    assert_ne!(shell.resolved_theme().palette_id, biome_before);

    // 7. Session Picker (`Cmd+N x2`): Cmd+Right + Enter opens focused session.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("n", &["cmd"], 2)]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;

    // 8. Buddy Customizer: Cmd+Right moves grid, double-tap ArrowRight x2 switches BUDDY -> HAT -> ACCESSORY, Enter equips.
    let _ = shell.inject_batch(&batch(vec![click_target("session_avatar_mux-dev")]), &clock)?;
    assert!(shell.buddy_picker_open());
    assert_eq!(
        shell.buddy_picker_tab(),
        owo_mux::shell::BuddyPickerTab::Buddy
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &[], 2)]), &clock)?;
    assert_eq!(
        shell.buddy_picker_tab(),
        owo_mux::shell::BuddyPickerTab::Hat
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 2)]), &clock)?;
    assert_eq!(
        shell.buddy_picker_tab(),
        owo_mux::shell::BuddyPickerTab::Accessory
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(!shell.buddy_picker_open());

    // 9. Unified Settings (`Cmd+/`): Cmd+Down navigates categories, Cmd+Right enters cards with glow, Enter toggles/cycles setting.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert!(shell.settings().is_open);
    let cat0 = shell.settings().active_category().to_owned();
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &clock)?;
    assert_ne!(shell.settings().active_category(), cat0);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert!(shell.settings().focus_in_cards());
    let (set_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        set_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("settings_row_") && q.id.ends_with("_kb_glow")),
        "Unified Settings focused card must render visible accent glow"
    );
    let rev_before = shell.settings().config_rev();
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(
        shell.settings().config_rev() > rev_before,
        "Enter on focused Settings card must mutate config & bump config_rev"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 10. System Monitor (`Cmd+M`) & Wire Inspector: double-tap flips Monitor <-> Wire, Cmd+Up/Down selects frame, Cmd+Left scrubs replay, Enter toggles pause.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("m", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        shell.monitor_wire().mode(),
        owo_mux::MonitorOverlay::Monitor
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &[], 2)]), &clock)?;
    assert_eq!(shell.monitor_wire().mode(), MonitorOverlay::WireInspector);
    let seq0 = shell.monitor_wire().selected_seq();
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowUp", &["cmd"], 1)]), &clock)?;
    assert_ne!(shell.monitor_wire().selected_seq(), seq0);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert!(shell.monitor_wire().replay_seq().is_some());
    assert!(!shell.monitor_wire().wire_paused());
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(shell.monitor_wire().wire_paused());
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 11. Master OwO Helper (`Cmd+K x2`): Cmd+Right steps quick chips with glow, Enter executes chip!
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 2)]), &clock)?;
    let lines_before = shell.helper_lines().len();
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    let (hlp_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        hlp_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("helper_chip_") && q.id.ends_with("_kb_glow")),
        "Master OwO Helper focused chip must render visible accent glow"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(
        shell.helper_lines().len() > lines_before,
        "Enter on focused Helper chip must execute quick command"
    );
    Ok(())
}

#[test]
fn ticket_87_stuck_keycap_regression_clears_after_modal_close_and_flash_expiry() -> TestResult {
    let clock = ManualClock::new(20_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");
    let accent = shell.resolved_theme().tokens.accent;

    // 1. Open Settings via Cmd+/ -> keycap_slash is lit accent.
    let _ = shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert!(shell.settings().is_open);
    let (s_open, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let kc_open = s_open
        .quads
        .iter()
        .find(|q| q.id == "keycap_slash")
        .ok_or("missing keycap_slash while Settings open")?;
    assert_eq!(kc_open.color, accent);

    // 2. Close Settings via clicking × -> keycap_slash immediately unlit (even without KeyUp!).
    let _ = shell.inject_batch(&batch(vec![click_target("settings_close")]), &clock)?;
    assert!(!shell.settings().is_open);
    assert_eq!(shell.left_rail().pressed_key, None);
    let (s_closed, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let kc_closed = s_closed
        .quads
        .iter()
        .find(|q| q.id == "keycap_slash")
        .ok_or("missing keycap_slash after settings_close")?;
    assert_ne!(
        kc_closed.color, accent,
        "keycap_slash must never stay lit amber after closing Settings"
    );

    // 3. Open Settings via clicking keycap_slash, then close via Cmd+/ toggle and Escape.
    let _ = shell.inject_batch(&batch(vec![click_target("keycap_slash")]), &clock)?;
    assert!(shell.settings().is_open);
    let _ = shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert!(!shell.settings().is_open);
    assert_eq!(shell.left_rail().pressed_key, None);
    let (s_toggle, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_ne!(
        s_toggle
            .quads
            .iter()
            .find(|q| q.id == "keycap_slash")
            .ok_or("missing keycap_slash after toggle")?
            .color,
        accent
    );

    let _ = shell.inject_batch(&batch(vec![click_target("keycap_slash")]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(!shell.settings().is_open);
    assert_eq!(shell.left_rail().pressed_key, None);

    // 4. Flash keycap (Cmd+R) lights briefly (<220ms) and auto-expires cleanly at >=220ms.
    let _ = shell.inject_batch(&batch(vec![key_tap("r", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        shell.left_rail().pressed_key,
        Some(owo_mux::left_rail::KeybarKeyId::CmdR)
    );
    assert!(shell.tick_animations(clock.now_ms() + 100));
    let _ = shell.tick_animations(clock.now_ms() + 225);
    assert_eq!(shell.left_rail().pressed_key, None);
    assert!(shell.take_animation_dirty());

    // 5. Window blur clears stuck cmd_held cleanly.
    shell.set_cmd_held(true);
    assert!(shell.on_window_blur());
    assert!(!shell.cmd_held());
    Ok(())
}

#[test]
fn ticket_87_all_10_biomes_hold_to_delete_cancel_complete_and_reduce_motion() -> TestResult {
    let clock = ManualClock::new(30_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");
    let initial_count = shell.left_rail().sessions().len();
    assert!(initial_count >= 3);

    // 1. Hold close button for 800ms then release -> instant zero-side-effect cancel!
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                target_id: Some("session_close_mini-shell".into()),
            },
            InjectEvent::AdvanceMs { ms: 800 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_some());
    assert!(
        shell.tick_animations(clock.now_ms()),
        "active hold-to-delete must demand 60Hz fast motion"
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerUp {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
        }]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert_eq!(
        shell.left_rail().sessions().len(),
        initial_count,
        "releasing hold-to-delete at 800ms must delete zero sessions"
    );

    // 2. Focus LeftRail, hold Escape for 800ms then KeyUp("Escape") -> instant cancel!
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("ArrowLeft", &["cmd"], 1),
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 800 },
        ]),
        &clock,
    )?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));
    assert!(shell.active_hold_delete().is_some());
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyUp {
            key: "Escape".into(),
            modifiers: Vec::new(),
        }]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert_eq!(shell.left_rail().sessions().len(), initial_count);

    // 3. All 10 Fun biomes produce pairwise-distinct 140x31 pixel-art delete_fx overlays,
    //    and Boring / reduce_motion produces static linear bar with zero shake!
    let mut biome_buffers: Vec<(&str, Vec<u8>)> = Vec::new();
    let card_rect = owo_mux::render_target::Rect::new(24.0, 180.0, 268.0, 62.0);
    let reg = common::registry_with_shipped_biomes();
    for &biome_id in &common::SHIPPED_BIOME_IDS {
        let fx = owo_mux::biome_art::build_delete_fx_overlay(
            "mini-shell",
            reg.biome_art(biome_id),
            ChromeStyle::Pixel,
            false,
            1_300,
            card_rect,
            0xBEEF,
        );
        assert_eq!(fx.sprite.tex_w, owo_mux::biome_art::DELETE_FX_WIDTH);
        assert_eq!(fx.sprite.tex_h, owo_mux::biome_art::DELETE_FX_HEIGHT);
        assert_eq!(fx.sprite.z_layer, owo_mux::render_target::Z_PANEL + 2);
        assert!(
            fx.sprite.rgba_pixels.iter().any(|&b| b != 0),
            "biome '{biome_id}' delete_fx must draw non-empty pixels"
        );
        biome_buffers.push((biome_id, (*fx.sprite.rgba_pixels).clone()));
    }
    for i in 0..biome_buffers.len() {
        for j in (i + 1)..biome_buffers.len() {
            assert_ne!(
                biome_buffers[i].1, biome_buffers[j].1,
                "biomes '{}' and '{}' must have distinct delete_fx visuals",
                biome_buffers[i].0, biome_buffers[j].0
            );
        }
    }
    let boring_fx = owo_mux::biome_art::build_delete_fx_overlay(
        "mini-shell",
        reg.biome_art("ancient-temple"),
        ChromeStyle::Minimal,
        false,
        1_300,
        card_rect,
        0xBEEF,
    );
    let rm_fx = owo_mux::biome_art::build_delete_fx_overlay(
        "mini-shell",
        reg.biome_art("ancient-temple"),
        ChromeStyle::Pixel,
        true,
        1_300,
        card_rect,
        0xBEEF,
    );
    assert_eq!(boring_fx.shake_dx, 0.0);
    assert_eq!(boring_fx.shake_dy, 0.0);
    assert_eq!(rm_fx.shake_dx, 0.0);
    assert_eq!(rm_fx.shake_dy, 0.0);
    assert_eq!(boring_fx.sprite.rgba_pixels, rm_fx.sprite.rgba_pixels);

    // 4. Holding close button to 1600ms emits delete_fx sprite mid-hold and deletes at 1600ms!
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                target_id: Some("session_close_mini-shell".into()),
            },
            InjectEvent::AdvanceMs { ms: 1_200 },
        ]),
        &clock,
    )?;
    let (mid_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        mid_scene
            .sprites
            .iter()
            .any(|s| s.id == "delete_fx_mini-shell" && s.tex_w == 140 && s.tex_h == 31),
        "live hold at 1200ms must render 140x31 delete_fx_mini-shell sprite"
    );
    let _ = shell.inject_batch(&batch(vec![InjectEvent::AdvanceMs { ms: 450 }]), &clock)?;
    assert!(shell.active_hold_delete().is_none());
    assert_eq!(shell.left_rail().sessions().len(), initial_count - 1);
    assert!(
        !shell
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == "mini-shell")
    );

    // 5. Focus LeftRail, hold Escape on active session to 1600ms -> deletes active session and switches cleanly!
    let doomed_active = shell.left_rail().active_session_id().to_owned();
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("ArrowLeft", &["cmd"], 1),
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 1_650 },
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().sessions().len(), initial_count - 2);
    assert_ne!(shell.left_rail().active_session_id(), doomed_active);
    Ok(())
}

#[test]
fn ticket_87_click_bounce_depresses_clicked_element_only_and_honors_reduce_motion() -> TestResult {
    let clock = ManualClock::new(40_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");

    let (base_scene, base_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let quad_y = |scene: &owo_mux::render_target::RenderScene, id: &str| -> Result<f64, String> {
        scene
            .quads
            .iter()
            .find(|q| q.id == id)
            .map(|q| q.y)
            .ok_or_else(|| format!("missing quad {id}"))
    };
    let base_y_clicked = quad_y(&base_scene, "session_tile_mux-dev")?;
    let base_y_below = quad_y(&base_scene, "session_tile_mini-shell")?;
    let base_y_rail = quad_y(&base_scene, "left_rail")?;
    let base_y_tab_clicked = quad_y(&base_scene, "right_tab_tickets")?;
    let base_y_tab_adjacent = quad_y(&base_scene, "right_tab_speak")?;
    let base_y_right_panel = quad_y(&base_scene, "right_panel")?;

    // Click session_tile_mux-dev -> ONLY the clicked tile depresses downward; tile below stays still.
    let _ = shell.inject_batch(&batch(vec![click_target("session_tile_mux-dev")]), &clock)?;
    for dt_ms in [40_u64, 70_u64] {
        clock.sleep(Duration::from_millis(dt_ms));
        assert!(
            shell.tick_animations(clock.now_ms()),
            "active click-depress must demand 60Hz fast motion"
        );
        let (depress_scene, depress_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
        let dy_clicked = quad_y(&depress_scene, "session_tile_mux-dev")? - base_y_clicked;
        let dy_below = quad_y(&depress_scene, "session_tile_mini-shell")? - base_y_below;
        let dy_rail = quad_y(&depress_scene, "left_rail")? - base_y_rail;
        assert!(
            dy_clicked > 0.0 && dy_clicked <= 2.5,
            "clicked tile must depress downward in (0, 2.5]px, got dy={dy_clicked}"
        );
        assert_eq!(
            dy_below, 0.0,
            "tile directly below clicked tile must not move (dy={dy_below})"
        );
        assert_eq!(
            dy_rail, 0.0,
            "parent container left_rail must not move (dy={dy_rail})"
        );
        assert_eq!(
            base_rects, depress_rects,
            "click-depress must not mutate canonical LayoutRects (§3.4 invariance)"
        );
    }

    // Once duration expires (t+180ms total), clicked tile returns to exact baseline y.
    clock.sleep(Duration::from_millis(70));
    let _ = shell.tick_animations(clock.now_ms());
    assert!(
        shell.active_click_bounces().is_empty(),
        "click-depress must expire cleanly without a trailing cascade window"
    );
    let (settled_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_eq!(
        quad_y(&settled_scene, "session_tile_mux-dev")?,
        base_y_clicked
    );
    assert_eq!(
        quad_y(&settled_scene, "session_tile_mini-shell")?,
        base_y_below
    );

    // Clicking a same-row button depresses only that button; adjacent button and container stay at dy == 0.0.
    let _ = shell.inject_batch(&batch(vec![click_target("right_tab_tickets")]), &clock)?;
    clock.sleep(Duration::from_millis(40));
    let _ = shell.tick_animations(clock.now_ms());
    let (tab_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let dy_tab_clicked = quad_y(&tab_scene, "right_tab_tickets")? - base_y_tab_clicked;
    let dy_tab_adjacent = quad_y(&tab_scene, "right_tab_speak")? - base_y_tab_adjacent;
    let dy_right_panel = quad_y(&tab_scene, "right_panel")? - base_y_right_panel;
    assert!(
        dy_tab_clicked > 0.0 && dy_tab_clicked <= 2.5,
        "clicked tab must depress downward in (0, 2.5]px, got dy={dy_tab_clicked}"
    );
    assert_eq!(
        dy_tab_adjacent, 0.0,
        "adjacent button in the same row must not move (dy={dy_tab_adjacent})"
    );
    assert_eq!(
        dy_right_panel, 0.0,
        "parent container right_panel must not move (dy={dy_right_panel})"
    );
    clock.sleep(Duration::from_millis(140));
    let _ = shell.tick_animations(clock.now_ms());
    let (tab_settled_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_eq!(
        quad_y(&tab_settled_scene, "right_tab_tickets")?,
        base_y_tab_clicked
    );

    // With reduce_motion = true, clicking produces exact 0.0 depress displacement.
    shell.set_reduce_motion(true, clock.now_ms());
    let _ = shell.inject_batch(&batch(vec![click_target("session_tile_mux-dev")]), &clock)?;
    clock.sleep(Duration::from_millis(40));
    let (rm_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_eq!(quad_y(&rm_scene, "session_tile_mux-dev")?, base_y_clicked);
    assert_eq!(quad_y(&rm_scene, "session_tile_mini-shell")?, base_y_below);
    Ok(())
}

#[test]
fn ticket_87_universal_hover_sets_clears_and_highlights_tiles() -> TestResult {
    let clock = ManualClock::new(50_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");
    let accent = shell.resolved_theme().tokens.accent;

    let (base_scene, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let picker =
        find_rect(&rects, "top_bar_palette_picker").ok_or("missing top_bar_palette_picker")?;
    let base_picker_color = base_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_palette_picker")
        .map(|q| q.color);

    // Move pointer over top_bar_palette_picker -> sets hovered_id and renders surface lift + accent border.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerMove {
            x: picker.x + 8.0,
            y: picker.y + 8.0,
        }]),
        &clock,
    )?;
    assert_eq!(shell.hovered_id(), Some("top_bar_palette_picker"));
    let (hov_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let hov_picker = hov_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_palette_picker")
        .ok_or("missing hovered top_bar_palette_picker")?;
    assert_eq!(hov_picker.border_color, Some(accent));
    assert_ne!(Some(hov_picker.color), base_picker_color);

    // Move pointer over session tile -> hovered_id updates and highlights border + lifts surface.
    let base_tile_border = base_scene
        .quads
        .iter()
        .find(|q| q.id == "session_tile_mini-shell")
        .and_then(|q| q.border_color);
    let tile =
        find_rect(&rects, "session_tile_mini-shell").ok_or("missing session_tile_mini-shell")?;
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerMove {
            x: tile.x + 80.0,
            y: tile.y + 30.0,
        }]),
        &clock,
    )?;
    assert_eq!(shell.hovered_id(), Some("session_tile_mini-shell"));
    let (tile_hov_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let tile_quad = tile_hov_scene
        .quads
        .iter()
        .find(|q| q.id == "session_tile_mini-shell")
        .ok_or("missing session_tile_mini-shell quad")?;
    assert_eq!(tile_quad.border_color, Some(accent));
    assert_ne!(tile_quad.border_color, base_tile_border);

    // Pointer exit clears hovered_id cleanly.
    assert!(shell.clear_hover());
    assert_eq!(shell.hovered_id(), None);
    assert!(!shell.clear_hover());
    Ok(())
}

#[test]
fn ticket_87_drag_to_reorder_within_folder_and_across_folders_respects_6px_threshold() -> TestResult
{
    let clock = ManualClock::new(60_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (_, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let mux_rect = find_rect(&rects, "session_tile_mux-dev").ok_or("missing mux-dev")?;
    let hw_rect = find_rect(&rects, "session_tile_hw-lab").ok_or("missing hw-lab")?;
    let remote_hdr = find_rect(&rects, "folder_hdr_Remote").ok_or("missing folder_hdr_Remote")?;

    // 1. Movement <= 6px does NOT promote to drag or reorder.
    let before_ids: Vec<String> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.clone())
        .collect();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: mux_rect.x + 60.0,
                y: mux_rect.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: mux_rect.x + 63.0,
                y: mux_rect.y + 32.0,
            },
            InjectEvent::PointerUp {
                x: mux_rect.x + 63.0,
                y: mux_rect.y + 32.0,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert!(shell.left_rail().dragged_session_id().is_none());
    let after_jitter: Vec<String> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.clone())
        .collect();
    assert_eq!(before_ids, after_jitter);

    // 2. Drag `mux-dev` (`owo-mux`) below `hw-lab` (`owo-hardware`) within `OwO` folder!
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: mux_rect.x + 60.0,
                y: mux_rect.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: hw_rect.x + 60.0,
                y: hw_rect.y + hw_rect.height * 0.80,
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().dragged_session_id(), Some("mux-dev"));
    let (drag_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        drag_scene.quads.iter().any(|q| q.id == "session_drop_line"),
        "active session drag must render crisp horizontal insertion drop line"
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerUp {
            x: hw_rect.x + 60.0,
            y: hw_rect.y + hw_rect.height * 0.80,
            button: Some("left".into()),
        }]),
        &clock,
    )?;
    let owo_ids: Vec<&str> = shell
        .left_rail()
        .sessions()
        .iter()
        .filter(|s| s.folder == "OwO")
        .map(|s| s.id.as_str())
        .collect();
    let hw_pos = owo_ids
        .iter()
        .position(|&id| id == "hw-lab")
        .ok_or("hw-lab missing")?;
    let mux_pos = owo_ids
        .iter()
        .position(|&id| id == "mux-dev")
        .ok_or("mux-dev missing")?;
    assert_eq!(
        mux_pos,
        hw_pos + 1,
        "mux-dev must be reordered directly below hw-lab in OwO (got {owo_ids:?})"
    );

    // 3. Drag `mux-dev` into `Remote` folder moves it across folders!
    let (_, rects2) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let mux_rect2 = find_rect(&rects2, "session_tile_mux-dev").ok_or("missing moved mux-dev")?;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: mux_rect2.x + 60.0,
                y: mux_rect2.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: remote_hdr.x + 20.0,
                y: remote_hdr.y + 10.0,
            },
            InjectEvent::PointerUp {
                x: remote_hdr.x + 20.0,
                y: remote_hdr.y + 10.0,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    let moved_folder = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "mux-dev")
        .map(|s| s.folder.as_str());
    assert_eq!(moved_folder, Some("Remote"));
    Ok(())
}

#[test]
fn ticket_87_seeded_animation_desynchronizes_elements_and_freezes_on_reduce_motion() -> TestResult {
    use owo_mux::anim::{OrganicAnim, SeededAnimation, derive_anim_seed};

    let anim = OrganicAnim::new(450, 12);
    let seed_l = derive_anim_seed(0x1234_5678, "torch_top_l");
    let seed_r = derive_anim_seed(0x1234_5678, "torch_top_r");
    assert_ne!(
        anim.start_tick_offset_ms(seed_l),
        anim.start_tick_offset_ms(seed_r)
    );
    assert_ne!(
        anim.phase_ms(5_000, seed_l, false),
        anim.phase_ms(5_000, seed_r, false)
    );
    assert_eq!(anim.phase_ms(5_000, seed_l, true), 0);
    assert_eq!(anim.phase_ms(5_000, seed_r, true), 0);

    // Verify live Fun scene torches desynchronize across time samples and freeze on reduce_motion.
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome("ancient-temple");
    shell.set_anim_boot_seed(0xCAFE_BABE);

    let mut saw_desynced_torches = false;
    for t in (0u64..1_000).step_by(60) {
        let (sc, _) = shell.build_scene(1_440, 900, 1.0, t)?;
        let tl = sc
            .sprites
            .iter()
            .find(|s| s.id == "orn_torch_top_l")
            .ok_or("missing orn_torch_top_l")?;
        let tr = sc
            .sprites
            .iter()
            .find(|s| s.id == "orn_torch_top_r")
            .ok_or("missing orn_torch_top_r")?;
        if tl.rgba_pixels != tr.rgba_pixels {
            saw_desynced_torches = true;
            break;
        }
    }
    assert!(
        saw_desynced_torches,
        "orn_torch_top_l and orn_torch_top_r must tick organically out of lockstep"
    );

    shell.set_reduce_motion(true, 1_000);
    let (rm0, _) = shell.build_scene(1_440, 900, 1.0, 0)?;
    let (rm1, _) = shell.build_scene(1_440, 900, 1.0, 7_777)?;
    let tl0 = rm0
        .sprites
        .iter()
        .find(|s| s.id == "orn_torch_top_l")
        .ok_or("missing rm0 torch")?;
    let tl1 = rm1
        .sprites
        .iter()
        .find(|s| s.id == "orn_torch_top_l")
        .ok_or("missing rm1 torch")?;
    assert_eq!(
        tl0.rgba_pixels, tl1.rgba_pixels,
        "reduce_motion must freeze torch animation identically across timestamps"
    );
    Ok(())
}

#[test]
fn ticket_107_single_click_habitat_buddy_opens_buddy_picker_in_fun_mode_only() -> TestResult {
    let clock = ManualClock::new(107_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);

    // 1. In Minimal biome (show_habitat = false), habitat_buddy and session_avatar_* hit targets do not exist,
    //    and clicking them or the habitat area keeps Buddy Picker closed.
    assert!(shell.select_biome_recorded("slate-dark", clock.now_ms()));
    let boring_buddy_before = shell.left_rail().habitat().helper_buddy_id().to_owned();
    assert!(
        shell
            .inject_batch(&batch(vec![click_target("habitat_buddy")]), &clock)
            .is_err(),
        "Minimal biome must not expose habitat_buddy hit target"
    );
    assert!(
        shell
            .inject_batch(&batch(vec![click_target("session_avatar_mux-dev")]), &clock)
            .is_err(),
        "Minimal biome must not expose session_avatar_* hit target"
    );
    assert!(
        !shell.buddy_picker_open(),
        "Minimal biome must keep Buddy Picker closed"
    );
    assert_eq!(
        shell.left_rail().habitat().helper_buddy_id(),
        boring_buddy_before,
        "Minimal biome must not mutate habitat helper buddy"
    );

    // 2. In Pixel biome (show_habitat = true), a single click on habitat_buddy opens Buddy Picker targeting the current
    //    habitat helper buddy on the Buddy tab WITHOUT cycling species (#148).
    assert!(shell.select_biome_recorded("ancient-temple", clock.now_ms()));
    let before_id = shell.left_rail().habitat().helper_buddy_id().to_owned();
    let _ = shell.inject_batch(&batch(vec![click_target("habitat_buddy")]), &clock)?;
    assert!(
        shell.buddy_picker_open(),
        "single-clicking habitat_buddy in Fun mode must immediately open Buddy Picker"
    );
    assert_eq!(shell.buddy_picker_tab(), BuddyPickerTab::Buddy);
    assert_eq!(
        shell.left_rail().habitat().helper_buddy_id(),
        before_id,
        "single-clicking habitat_buddy must NOT cycle species (#148)"
    );

    let (scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let title = scene
        .texts
        .iter()
        .find(|t| t.id == "buddy_picker_title")
        .map(|t| t.text.as_str());
    assert_eq!(
        title,
        Some("CUSTOMIZE PET BUDDY"),
        "Buddy Picker opened via habitat_buddy must target Helper"
    );

    // Selecting a buddy option updates the habitat helper buddy.
    let _ = shell.inject_batch(&batch(vec![click_target("buddy_opt_moth")]), &clock)?;
    assert_eq!(shell.left_rail().habitat().helper_buddy_id(), "moth");
    Ok(())
}

#[test]
fn ticket_114_apple_style_drag_to_group_edge_reorder_and_dissolve() -> TestResult {
    use owo_mux::left_rail::{DropTarget, InlineRenameTarget};

    let tmp = TempDir::new("ticket-114")?;
    let clock = ManualClock::new(114_000);
    let mut shell = BoringShell::with_v16_live_workspace(
        Some(tmp.path().to_path_buf()),
        Some("macbook".into()),
    );

    // 1. Live mode boots with zero folders and 1 ungrouped top-level session tile.
    assert!(shell.left_rail().folders().is_empty());
    assert_eq!(shell.left_rail().sessions().len(), 1);
    assert_eq!(shell.left_rail().sessions()[0].folder_id(), None);

    // Spawn a second live session via Cmd+N (deferred 260ms) -> joins ungrouped at top level.
    let id_a = shell.left_rail().sessions()[0].id.clone();
    let id_b = shell
        .left_rail_mut()
        .create_live_shell_session(None, "shell-b", "macbook", "shell-b");
    assert!(shell.left_rail().folders().is_empty());
    assert_eq!(shell.left_rail().sessions().len(), 2);

    // 2. Dragging session A onto the bottom ~25% edge of ungrouped session B reorders without creating a folder.
    let (_, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let rect_a = find_rect(&rects, &format!("session_tile_{id_a}")).ok_or("missing tile A")?;
    let rect_b = find_rect(&rects, &format!("session_tile_{id_b}")).ok_or("missing tile B")?;
    let edge_y = rect_b.y + rect_b.height * 0.88;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: rect_a.x + 60.0,
                y: rect_a.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: rect_b.x + 60.0,
                y: edge_y,
            },
        ]),
        &clock,
    )?;
    assert!(matches!(
        shell.left_rail().drop_target(),
        Some(DropTarget::ReorderSlot { folder: None, .. })
    ));
    let (edge_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        edge_scene.quads.iter().any(|q| q.id == "session_drop_line"),
        "hovering bottom 25% edge must show horizontal reorder insertion line"
    );
    assert!(
        !edge_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("session_group_ring_")),
        "hovering edge must NOT show folder-group ring"
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerUp {
            x: rect_b.x + 60.0,
            y: edge_y,
            button: Some("left".into()),
        }]),
        &clock,
    )?;
    assert!(
        shell.left_rail().folders().is_empty(),
        "edge drop must reorder without creating a folder"
    );
    let order_after_edge: Vec<&str> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(order_after_edge, vec![id_b.as_str(), id_a.as_str()]);

    // 3. Dragging session A onto the top ~25% edge of session B reorders back to [A, B] without a folder.
    let (_, rects2) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let rect_a2 = find_rect(&rects2, &format!("session_tile_{id_a}")).ok_or("missing tile A2")?;
    let rect_b2 = find_rect(&rects2, &format!("session_tile_{id_b}")).ok_or("missing tile B2")?;
    let top_edge_y = rect_b2.y + rect_b2.height * 0.12;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: rect_a2.x + 60.0,
                y: rect_a2.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: rect_b2.x + 60.0,
                y: top_edge_y,
            },
            InjectEvent::PointerUp {
                x: rect_b2.x + 60.0,
                y: top_edge_y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert!(shell.left_rail().folders().is_empty());
    let order_after_top: Vec<&str> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(order_after_top, vec![id_a.as_str(), id_b.as_str()]);

    // 4. Dragging session A onto the CENTER (~50%) of ungrouped session B shows group ring
    //    and on release creates "Group 1" containing [B, A] with inline folder rename active.
    let (_, rects3) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let rect_a3 = find_rect(&rects3, &format!("session_tile_{id_a}")).ok_or("missing tile A3")?;
    let rect_b3 = find_rect(&rects3, &format!("session_tile_{id_b}")).ok_or("missing tile B3")?;
    let center_y = rect_b3.y + rect_b3.height * 0.50;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: rect_a3.x + 60.0,
                y: rect_a3.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: rect_b3.x + 60.0,
                y: center_y,
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().drop_target(),
        Some(&DropTarget::GroupWithSession(id_b.clone()))
    );
    let (group_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        group_scene
            .quads
            .iter()
            .any(|q| q.id == format!("session_group_ring_{id_b}")),
        "center hover on ungrouped tile must render crisp folder-group ring quad"
    );
    assert!(
        !group_scene
            .quads
            .iter()
            .any(|q| q.id == "session_drop_line"),
        "center group hover must not render horizontal reorder line"
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerUp {
            x: rect_b3.x + 60.0,
            y: center_y,
            button: Some("left".into()),
        }]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().folders().len(), 1);
    assert_eq!(shell.left_rail().folders()[0].name, "Group 1");
    assert_eq!(
        shell.left_rail().inline_rename_target(),
        Some(InlineRenameTarget::Folder("Group 1".into()))
    );
    let grouped_ids: Vec<&str> = shell
        .left_rail()
        .sessions()
        .iter()
        .filter(|s| s.folder_id() == Some("Group 1"))
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(grouped_ids, vec![id_b.as_str(), id_a.as_str()]);

    // Pressing Enter keeps "Group 1" and exits inline rename cleanly.
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(shell.left_rail().inline_rename_target().is_none());
    assert_eq!(shell.left_rail().folders()[0].name, "Group 1");

    // 4b. Spawning a 3rd ungrouped session and dragging it onto the top half of member B inside "Group 1"
    //     moves it into "Group 1" directly before B (never creates a nested folder).
    let id_c = shell
        .left_rail_mut()
        .create_live_shell_session(None, "shell-c", "macbook", "shell-c");
    assert!(
        shell
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == id_c && s.folder_id().is_none())
    );
    let (_, rects3b) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let rect_c = find_rect(&rects3b, &format!("session_tile_{id_c}")).ok_or("missing tile C")?;
    let rect_b_in =
        find_rect(&rects3b, &format!("session_tile_{id_b}")).ok_or("missing tile B in folder")?;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: rect_c.x + 60.0,
                y: rect_c.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: rect_b_in.x + 60.0,
                y: rect_b_in.y + rect_b_in.height * 0.20,
            },
            InjectEvent::PointerUp {
                x: rect_b_in.x + 60.0,
                y: rect_b_in.y + rect_b_in.height * 0.20,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().folders().len(), 1);
    let grouped_three: Vec<&str> = shell
        .left_rail()
        .sessions()
        .iter()
        .filter(|s| s.folder_id() == Some("Group 1"))
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(
        grouped_three,
        vec![id_c.as_str(), id_b.as_str(), id_a.as_str()]
    );

    // 5. Dragging every session out of "Group 1" onto the open root area below the folder
    //    ungroups them and automatically dissolves the empty folder when the last one leaves!
    for sid in [&id_c, &id_a] {
        let (_, rects_loop) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
        let rail_r = find_rect(&rects_loop, "left_rail").ok_or("missing left_rail")?;
        let tile_r =
            find_rect(&rects_loop, &format!("session_tile_{sid}")).ok_or("missing member tile")?;
        let last_r = find_rect(&rects_loop, &format!("session_tile_{id_a}"))
            .or_else(|| find_rect(&rects_loop, &format!("session_tile_{id_b}")))
            .ok_or("missing last member tile")?;
        let root_y = last_r.y + last_r.height + 60.0;
        let _ = shell.inject_batch(
            &batch(vec![
                InjectEvent::PointerDown {
                    x: tile_r.x + 60.0,
                    y: tile_r.y + 30.0,
                    button: Some("left".into()),
                    target_id: None,
                },
                InjectEvent::PointerMove {
                    x: rail_r.x + 80.0,
                    y: root_y,
                },
                InjectEvent::PointerUp {
                    x: rail_r.x + 80.0,
                    y: root_y,
                    button: Some("left".into()),
                },
            ]),
            &clock,
        )?;
        assert_eq!(shell.left_rail().folders().len(), 1);
        assert!(
            shell
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == *sid && s.folder_id().is_none())
        );
    }

    // Drag the final remaining session (B) out of "Group 1" -> dissolves "Group 1" cleanly!
    let (_, rects5) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let rail_rect = find_rect(&rects5, "left_rail").ok_or("missing left_rail")?;
    let rect_b5 = find_rect(&rects5, &format!("session_tile_{id_b}")).ok_or("missing tile B5")?;
    let root_drop_y2 = rect_b5.y + rect_b5.height + 60.0;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: rect_b5.x + 60.0,
                y: rect_b5.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: rail_rect.x + 80.0,
                y: root_drop_y2,
            },
            InjectEvent::PointerUp {
                x: rail_rect.x + 80.0,
                y: root_drop_y2,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert!(
        shell.left_rail().folders().is_empty(),
        "dragging the last session out of a folder must auto-dissolve the empty folder"
    );
    assert!(
        shell
            .left_rail()
            .sessions()
            .iter()
            .all(|s| s.folder_id().is_none())
    );
    Ok(())
}

#[test]
fn top_bar_and_layout_rects_invariant_across_all_ten_fun_biomes() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let pixel_biomes: Vec<_> = registry
        .all_biomes()
        .into_iter()
        .filter(|b| b.chrome_style == ChromeStyle::Pixel)
        .collect();
    assert_eq!(
        pixel_biomes.len(),
        10,
        "expected all 10 Pixel biomes in PaletteRegistry"
    );
    assert!(
        pixel_biomes.iter().any(|b| b.id == "space"),
        "expected space biome in PaletteRegistry::all_biomes()"
    );

    let top_bar_ids = [
        "top_bar_brand",
        "top_bar_auth",
        "top_bar_palette_prev",
        "top_bar_palette_picker",
        "top_bar_palette_next",
    ];

    // Check both desktop (1440x900) and narrow boundary (460x900) viewports.
    for (viewport_w, viewport_h) in [(1_440_u32, 900_u32), (460_u32, 900_u32)] {
        let mut shell = BoringShell::new();
        common::load_shipped_packs_into_shell(&mut shell);
        assert!(shell.select_biome("slate-dark"));
        assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);
        let (_, boring_rects) = shell.build_scene(viewport_w, viewport_h, 1.0, 1_000)?;
        let boring_auth =
            find_rect(&boring_rects, "top_bar_auth").ok_or("missing Minimal top_bar_auth")?;

        // Capture Minimal auth_popover geometry as well.
        shell.top_bar_mut().toggle_auth_popover();
        let (boring_pop_scene, boring_pop_rects) =
            shell.build_scene(viewport_w, viewport_h, 1.0, 1_000)?;
        let boring_pop_quad = boring_pop_scene
            .quads
            .iter()
            .find(|q| q.id == "auth_popover")
            .ok_or("missing Minimal auth_popover quad")?;
        let boring_pop_geo = (
            boring_pop_quad.x,
            boring_pop_quad.y,
            boring_pop_quad.width,
            boring_pop_quad.height,
        );
        shell.top_bar_mut().toggle_auth_popover();

        for biome in &pixel_biomes {
            assert!(
                shell.select_biome(&biome.id),
                "failed to select Pixel biome {}",
                biome.id
            );
            let (fun_scene, fun_rects) = shell.build_scene(viewport_w, viewport_h, 1.0, 1_000)?;

            let fun_auth =
                find_rect(&fun_rects, "top_bar_auth").ok_or("missing Fun top_bar_auth")?;
            assert_eq!(
                (fun_auth.x, fun_auth.y, fun_auth.width, fun_auth.height),
                (
                    boring_auth.x,
                    boring_auth.y,
                    boring_auth.width,
                    boring_auth.height
                ),
                "§3.4 Strict Layout Invariant: top_bar_auth drifted in biome '{}' at {}x{}",
                biome.id,
                viewport_w,
                viewport_h
            );

            for id in top_bar_ids {
                let expected = find_rect(&boring_rects, id).ok_or("missing Boring top bar rect")?;
                let actual = find_rect(&fun_rects, id).ok_or("missing Fun top bar rect")?;
                assert_eq!(
                    actual, expected,
                    "§3.4 Strict Layout Invariant: {id} drifted in biome '{}' at {}x{}",
                    biome.id, viewport_w, viewport_h
                );
            }

            assert_eq!(
                fun_rects, boring_rects,
                "§3.4 Strict Layout Invariant: canonical_rects drifted in biome '{}' at {}x{}",
                biome.id, viewport_w, viewport_h
            );

            if biome.id == "space" {
                assert!(
                    !fun_scene.quads.iter().any(|q| q.id == "top_bar_space_leds"),
                    "space biome must not emit inline top_bar_space_leds at {}x{}",
                    viewport_w,
                    viewport_h
                );
            }

            // Open auth_popover and assert bit-for-bit anchor + hit rect parity.
            shell.top_bar_mut().toggle_auth_popover();
            let (fun_pop_scene, fun_pop_rects) =
                shell.build_scene(viewport_w, viewport_h, 1.0, 1_000)?;
            let fun_pop_quad = fun_pop_scene
                .quads
                .iter()
                .find(|q| q.id == "auth_popover")
                .ok_or("missing Fun auth_popover quad")?;
            assert_eq!(
                (
                    fun_pop_quad.x,
                    fun_pop_quad.y,
                    fun_pop_quad.width,
                    fun_pop_quad.height
                ),
                boring_pop_geo,
                "§3.4 Strict Layout Invariant: auth_popover drifted in biome '{}' at {}x{}",
                biome.id,
                viewport_w,
                viewport_h
            );
            assert_eq!(
                fun_pop_rects, boring_pop_rects,
                "§3.4 Strict Layout Invariant: auth_popover canonical_rects drifted in biome '{}' at {}x{}",
                biome.id, viewport_w, viewport_h
            );
            shell.top_bar_mut().toggle_auth_popover();
        }
    }

    Ok(())
}

#[test]
fn ticket_117_cmd_down_highlights_all_8_keycap_borders_without_depressing_and_clears_on_release_or_blur()
-> TestResult {
    let clock = ManualClock::new(40_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");
    let theme = shell.resolved_theme();
    let accent = theme.tokens.accent;
    let border = theme.tokens.border;

    let (base_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let all_ids = [
        "keycap_k",
        "keycap_n",
        "keycap_m",
        "keycap_u",
        "keycap_nav",
        "keycap_b",
        "keycap_r",
        "keycap_slash",
    ];
    let mut base_ys = Vec::new();
    for id in all_ids {
        let q = base_scene
            .quads
            .iter()
            .find(|q| q.id == id)
            .ok_or_else(|| format!("missing baseline {id}"))?;
        assert_eq!(
            q.border_color,
            Some(border),
            "{id} idle border must be muted"
        );
        assert_ne!(q.color, accent, "{id} idle fill must not be accent");
        base_ys.push((id, q.y));
    }

    // 1. Holding Cmd highlights ALL 8 keycap borders in theme accent WITHOUT depressing or solid-filling them.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyDown {
            key: "cmd".into(),
            modifiers: vec!["cmd".into()],
        }]),
        &clock,
    )?;
    assert!(shell.cmd_held());
    let (held_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    for (id, base_y) in &base_ys {
        let q = held_scene
            .quads
            .iter()
            .find(|q| q.id == *id)
            .ok_or_else(|| format!("missing held {id}"))?;
        assert_eq!(
            q.border_color,
            Some(accent),
            "{id} border must highlight in accent while Cmd is held"
        );
        assert_ne!(
            q.color, accent,
            "{id} fill must stay surface color (border highlight only) while Cmd is held alone"
        );
        assert!(
            (q.y - *base_y).abs() < f64::EPSILON,
            "{id} must NOT depress when only Cmd is held (dy={})",
            q.y - *base_y
        );
        assert!(
            held_scene
                .quads
                .iter()
                .any(|lip| lip.id == format!("{id}_lip")),
            "{id} bottom lip must remain visible when not depressed"
        );
    }

    // 2. Releasing Cmd clears all 8 borders immediately.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyUp {
            key: "cmd".into(),
            modifiers: vec!["cmd".into()],
        }]),
        &clock,
    )?;
    assert!(!shell.cmd_held());
    let (released_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    for id in all_ids {
        let q = released_scene
            .quads
            .iter()
            .find(|q| q.id == id)
            .ok_or_else(|| format!("missing released {id}"))?;
        assert_eq!(
            q.border_color,
            Some(border),
            "{id} border must clear on Cmd release"
        );
    }

    // 3. Window resign-key / blur clears held Cmd so borders never stick lit.
    shell.set_cmd_held(true);
    assert!(shell.cmd_held());
    assert!(shell.on_window_blur());
    assert!(!shell.cmd_held());
    let (blur_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    for id in all_ids {
        let q = blur_scene
            .quads
            .iter()
            .find(|q| q.id == id)
            .ok_or_else(|| format!("missing blurred {id}"))?;
        assert_eq!(
            q.border_color,
            Some(border),
            "{id} border must clear on window blur"
        );
    }
    Ok(())
}

#[test]
fn ticket_117_cmd_chord_and_click_depress_only_triggered_keycap_and_return_cleanly() -> TestResult {
    let clock = ManualClock::new(50_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");
    let accent = shell.resolved_theme().tokens.accent;

    let all_ids = [
        "keycap_k",
        "keycap_n",
        "keycap_m",
        "keycap_u",
        "keycap_nav",
        "keycap_b",
        "keycap_r",
        "keycap_slash",
    ];
    let (base_scene, base_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let base_y = |scene: &owo_mux::render_target::RenderScene, id: &str| -> Result<f64, String> {
        scene
            .quads
            .iter()
            .find(|q| q.id == id)
            .map(|q| q.y)
            .ok_or_else(|| format!("missing quad {id}"))
    };
    let sprite_y = |scene: &owo_mux::render_target::RenderScene, id: &str| -> Result<f64, String> {
        scene
            .sprites
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.y)
            .ok_or_else(|| format!("missing sprite {id}"))
    };
    let mut baseline_ys = Vec::new();
    for id in all_ids {
        baseline_ys.push((id, base_y(&base_scene, id)?));
    }
    let base_r_icon_y = sprite_y(&base_scene, "keycap_r_cmd_icon")?;
    let base_nav_icon_y = sprite_y(&base_scene, "keycap_nav_cmd_icon")?;

    // 1. Hold Cmd and press Cmd+R -> ONLY keycap_r depresses by +2.0px; other 7 stay at 0.0px with accent borders.
    shell.set_cmd_held(true);
    let _ = shell.inject_batch(&batch(vec![key_tap("r", &["cmd"], 1)]), &clock)?;
    let (chord_scene, chord_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    for (id, by) in &baseline_ys {
        let q = chord_scene
            .quads
            .iter()
            .find(|q| q.id == *id)
            .ok_or_else(|| format!("missing {id}"))?;
        let dy = q.y - *by;
        if *id == "keycap_r" {
            assert!(
                (dy - 2.0).abs() < f64::EPSILON,
                "triggered keycap_r must depress by +2.0px, got dy={dy}"
            );
            assert_eq!(q.color, accent);
            assert!(!chord_scene.quads.iter().any(|lip| lip.id == "keycap_r_lip"));
        } else {
            assert!(
                dy.abs() < f64::EPSILON,
                "adjacent {id} must NOT depress when Cmd+R fires, got dy={dy}"
            );
            assert_eq!(
                q.border_color,
                Some(accent),
                "other {id} keeps accent border while Cmd is held"
            );
        }
    }
    assert!(
        ((sprite_y(&chord_scene, "keycap_r_cmd_icon")? - base_r_icon_y) - 2.0).abs() < f64::EPSILON,
        "keycap_r icon must depress in lockstep (+2.0px)"
    );
    assert_eq!(
        base_rects, chord_rects,
        "keycap depress must not mutate canonical LayoutRects"
    );

    // After flash expiry (>= 220ms), keycap_r returns cleanly to 0.0px.
    let _ = shell.tick_animations(clock.now_ms() + 225);
    let (settled_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms() + 225)?;
    assert!(
        (base_y(&settled_scene, "keycap_r")? - base_y(&base_scene, "keycap_r")?).abs()
            < f64::EPSILON,
        "keycap_r must return cleanly to 0.0px after flash expires"
    );
    shell.set_cmd_held(false);

    // 2. Clicking keycap_nav depresses ONLY keycap_nav by exact +2.0px (zero double-shift on inner icon!).
    let click_t = clock.now_ms() + 400;
    let click_clock = ManualClock::new(click_t);
    let _ = shell.inject_batch(&batch(vec![click_target("keycap_nav")]), &click_clock)?;
    let mid_t = click_t + 80;
    let (click_scene, _) = shell.build_scene(1_440, 900, 1.0, mid_t)?;
    for (id, by) in &baseline_ys {
        let dy = base_y(&click_scene, id)? - *by;
        if *id == "keycap_nav" {
            assert!(
                (dy - 2.0).abs() < f64::EPSILON,
                "clicked keycap_nav must depress by +2.0px, got dy={dy}"
            );
        } else {
            assert!(
                dy.abs() < f64::EPSILON,
                "adjacent {id} must stay at 0.0px on keycap_nav click, got dy={dy}"
            );
        }
    }
    let icon_dy = sprite_y(&click_scene, "keycap_nav_cmd_icon")? - base_nav_icon_y;
    assert!(
        (icon_dy - 2.0).abs() < f64::EPSILON,
        "clicked keycap_nav icon must depress exact +2.0px (no double-bounce drift), got dy={icon_dy}"
    );
    let _ = shell.tick_animations(click_t + 250);
    let (after_click, _) = shell.build_scene(1_440, 900, 1.0, click_t + 250)?;
    assert!(
        (base_y(&after_click, "keycap_nav")? - base_y(&base_scene, "keycap_nav")?).abs()
            < f64::EPSILON,
        "keycap_nav must return to 0.0px after click flash expires"
    );
    Ok(())
}

#[test]
fn ticket_117_double_tap_indicator_ticks_light_1st_on_single_2nd_on_double_and_clear_on_expiry()
-> TestResult {
    let mut now = 60_000u64;
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");
    let accent = shell.resolved_theme().tokens.accent;

    let pip_pair = |scene: &owo_mux::render_target::RenderScene,
                    keycap_id: &str|
     -> Result<
        (
            owo_mux::render_target::SceneQuad,
            owo_mux::render_target::SceneQuad,
        ),
        String,
    > {
        let p0 = scene
            .quads
            .iter()
            .find(|q| q.id == format!("{keycap_id}_pip_0"))
            .cloned()
            .ok_or_else(|| format!("missing {keycap_id}_pip_0"))?;
        let p1 = scene
            .quads
            .iter()
            .find(|q| q.id == format!("{keycap_id}_pip_1"))
            .cloned()
            .ok_or_else(|| format!("missing {keycap_id}_pip_1"))?;
        Ok((p0, p1))
    };

    // 1. All 4 double-tap keycaps (⌘K, ⌘N, ⌘M, ⌘✥) have left-to-right twin pips; other 4 have none.
    let (idle_scene, _) = shell.build_scene(1_440, 900, 1.0, now)?;
    for id in ["keycap_k", "keycap_n", "keycap_m", "keycap_nav"] {
        let (p0, p1) = pip_pair(&idle_scene, id)?;
        assert!(
            p0.x < p1.x,
            "{id} tick #1 (pip_0) must sit to the left of tick #2 (pip_1): {} vs {}",
            p0.x,
            p1.x
        );
        assert_eq!(p0.color, p1.color, "{id} idle ticks must both be muted");
        assert_ne!(p0.color, accent, "{id} idle ticks must not be lit accent");
    }
    for id in ["keycap_u", "keycap_b", "keycap_r", "keycap_slash"] {
        assert!(
            !idle_scene
                .quads
                .iter()
                .any(|q| q.id == format!("{id}_pip_0") || q.id == format!("{id}_pip_1")),
            "{id} must not render double-tap pips"
        );
    }

    // 2. Test single tap -> tick #1 only; key release within window -> bright accent tick #1 on surface;
    //    double tap -> BOTH tick #1 and tick #2 lit; expiry -> both back to muted, across ALL 4 double-tap keys.
    let cases: [(&str, &str, u64); 4] = [
        ("n", "keycap_n", DOUBLE_TAP_WINDOW_MS),
        ("k", "keycap_k", DOUBLE_TAP_WINDOW_MS),
        ("m", "keycap_m", DOUBLE_TAP_WINDOW_MS),
        ("ArrowDown", "keycap_nav", DOUBLE_TAP_WINDOW_MS),
    ];
    for (key, keycap_id, window_ms) in cases {
        now += 1_000;
        let clock1 = ManualClock::new(now);
        // First tap
        let _ = shell.inject_batch(&batch(vec![key_tap(key, &["cmd"], 1)]), &clock1)?;
        let (s1, _) = shell.build_scene(1_440, 900, 1.0, now)?;
        let (p0_1, p1_1) = pip_pair(&s1, keycap_id)?;
        assert_ne!(
            p0_1.color, p1_1.color,
            "{keycap_id} single tap must light tick #1 while leaving tick #2 muted"
        );
        assert!(
            p0_1.color.a > p1_1.color.a,
            "{keycap_id} single tap tick #1 must be brighter than tick #2 ({:?} vs {:?})",
            p0_1.color,
            p1_1.color
        );

        // For non-modal keycaps (Cmd+N pending, Cmd+Nav), quick KeyUp preserves the 220ms tactile
        // flash (#142); once the 220ms flash expires (at +225ms, still inside the 260ms/300ms
        // double-tap window), armed tick #1 glows bright accent on the unpressed dark surface!
        if matches!(keycap_id, "keycap_n" | "keycap_nav") {
            let _ = shell.inject_batch(
                &batch(vec![InjectEvent::KeyUp {
                    key: key.into(),
                    modifiers: Vec::new(),
                }]),
                &clock1,
            )?;
            let (s_flashing, _) = shell.build_scene(1_440, 900, 1.0, now + 40)?;
            let (pf0, pf1) = pip_pair(&s_flashing, keycap_id)?;
            assert!(
                pf0.color.a > pf1.color.a,
                "{keycap_id} must keep tick #1 brighter than tick #2 during 220ms flash after KeyUp"
            );
            let (s_armed, _) = shell.build_scene(1_440, 900, 1.0, now + 225)?;
            let (pa0, pa1) = pip_pair(&s_armed, keycap_id)?;
            assert_eq!(
                pa0.color, accent,
                "{keycap_id} armed tick #1 must glow bright theme accent on unpressed surface"
            );
            assert_ne!(
                pa1.color, accent,
                "{keycap_id} tick #2 must stay muted on single tap"
            );
        }

        // Second tap within double-tap window (240ms <= 260ms/300ms) -> BOTH ticks lit!
        let t2 = now + 240;
        let clock2 = ManualClock::new(t2);
        let _ = shell.inject_batch(&batch(vec![key_tap(key, &["cmd"], 1)]), &clock2)?;
        let (s2, _) = shell.build_scene(1_440, 900, 1.0, t2)?;
        let (p0_2, p1_2) = pip_pair(&s2, keycap_id)?;
        assert_eq!(
            p0_2.color, p1_2.color,
            "{keycap_id} double tap must illuminate BOTH tick #1 and tick #2 equally"
        );
        assert_eq!(
            p0_2.color.a, 255,
            "{keycap_id} double tap ticks must be full-intensity lit"
        );

        // Advance past window expiry -> both ticks return to muted!
        let exp_t = t2 + window_ms + 20;
        let _ = shell.tick_animations(exp_t);
        let (s_exp, _) = shell.build_scene(1_440, 900, 1.0, exp_t)?;
        let (pe0, pe1) = pip_pair(&s_exp, keycap_id)?;
        assert_eq!(
            pe0.color, pe1.color,
            "{keycap_id} expired ticks must both return to muted"
        );
        assert!(
            pe0.color.a < 200,
            "{keycap_id} expired ticks must be muted alpha, got {:?}",
            pe0.color
        );

        // Reset overlays cleanly between cases.
        let esc_clock = ManualClock::new(exp_t + 50);
        let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &esc_clock)?;
        now = exp_t + 200;
    }

    // 3. Window blur immediately clears armed tap ticks.
    let blur_clock = ManualClock::new(now + 500);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &blur_clock)?;
    assert!(shell.on_window_blur());
    let (s_blur, _) = shell.build_scene(1_440, 900, 1.0, now + 500)?;
    let (pb0, pb1) = pip_pair(&s_blur, "keycap_nav")?;
    assert_eq!(pb0.color, pb1.color);
    assert_ne!(pb0.color, accent);
    Ok(())
}

#[test]
fn ticket_131_pty_grid_21px_parity_and_offline_banner_zero_clipping() -> TestResult {
    use owo_mux::shell::PtyShellAction;
    use owo_mux::terminal_workspace::TelemetryStripData;

    let assert_last_row_visible = |shell: &mut BoringShell,
                                   w: u32,
                                   h: u32,
                                   marker: &str|
     -> Result<(), Box<dyn std::error::Error>> {
        let cols = shell.terminal().with_vt(|vt| vt.cols());
        let rows = shell.terminal().with_vt(|vt| vt.rows());
        let last_row = rows.saturating_sub(1);
        let clear_and_mark = format!("\x1b[2J\x1b[{rows};1H{marker}\x1b[{rows};{cols}H");
        shell.terminal_mut().feed_bytes(clear_and_mark.as_bytes());

        let (scene, rects) = shell.build_scene(w, h, 1.0, 5_000)?;
        let vp = rects
            .iter()
            .find(|r| r.id == "terminal_viewport")
            .ok_or("missing terminal_viewport hit rect")?;

        let expected_id = format!("term_run_{last_row}_0");
        let row_text = scene
            .texts
            .iter()
            .find(|t| t.id == expected_id && t.text.contains(marker))
            .ok_or_else(|| {
                format!(
                    "bottom PTY row {last_row} (rows={rows}, viewport={w}x{h}) was clipped; missing {expected_id}"
                )
            })?;
        assert!(
            row_text.y >= vp.y && row_text.y + row_text.height <= vp.y + vp.height,
            "bottom row {last_row} ({}..={}) overflows terminal_viewport ({}..={}) at {w}x{h}",
            row_text.y,
            row_text.y + row_text.height,
            vp.y,
            vp.y + vp.height
        );

        let cursor = scene
            .quads
            .iter()
            .find(|q| q.id == "terminal_cursor")
            .ok_or_else(|| {
                format!(
                    "cursor at bottom-right ({last_row}, {}) was clipped at {w}x{h}",
                    cols.saturating_sub(1)
                )
            })?;
        assert!(
            cursor.y >= vp.y
                && cursor.y + cursor.height <= vp.y + vp.height
                && cursor.x >= vp.x
                && cursor.x + cursor.width <= vp.x + vp.width,
            "bottom-right cursor overflows terminal_viewport at {w}x{h}"
        );
        Ok(())
    };

    // 1. Exact 21px full-height viewport grid parity at 1440x900 and 1280x800 (right panel open & closed).
    for &(w, h, right_open, expected_rows) in &[
        (1_440_u32, 900_u32, true, 35_u16),
        (1_440, 900, false, 35),
        (1_280, 800, true, 30),
        (1_280, 800, false, 30),
    ] {
        let (cols, rows) = terminal_grid_for_viewport(w, h, right_open);
        assert_eq!(
            rows, expected_rows,
            "viewport {w}x{h} (right_open={right_open}) must compute exact 21px full-height row count"
        );
        let mut shell = BoringShell::with_v16_demo_workspace();
        shell.right_panel_mut().is_open = right_open;
        let _ = shell.resize_active_terminal(cols, rows)?;
        assert_last_row_visible(&mut shell, w, h, "LAST_ROW_OK")?;

        // Proving `rows` is the exact maximum: row index `rows` (the (rows+1)-th row) MUST clip.
        let _ = shell.resize_active_terminal(cols, rows + 1)?;
        let extra_row_cmd = format!("\x1b[2J\x1b[{};1HEXTRA_ROW", rows + 1);
        shell.terminal_mut().feed_bytes(extra_row_cmd.as_bytes());
        let (scene, _) = shell.build_scene(w, h, 1.0, 5_100)?;
        assert!(
            !scene.texts.iter().any(|t| t.text.contains("EXTRA_ROW")),
            "row {} should not fit at {w}x{h}, proving {rows} is the exact visible row count",
            rows
        );
    }

    // 2. Offline banner toggle at 1440x900 (35 -> 34 rows), idempotent, then restore (34 -> 35).
    let mut shell = BoringShell::with_v16_demo_workspace();
    assert_eq!(shell.terminal().with_vt(|vt| vt.rows()), 35);
    let _ = shell.take_pty_actions();

    let mut tele = TelemetryStripData {
        ctx_pct: Some(34),
        five_h_pct: Some(28),
        seven_d_pct: Some(46),
        pace_delta_pct: None,
        cpu_pct: 18,
        ram_pct: 44,
        ssd_pct: 62,
        link_offline: true,
    };
    shell.set_telemetry(tele);
    assert_eq!(shell.terminal().with_vt(|vt| vt.rows()), 34);
    let offline_resizes: Vec<_> = shell
        .take_pty_actions()
        .into_iter()
        .filter(|a| matches!(a, PtyShellAction::ResizeSession { rows: 34, .. }))
        .collect();
    assert_eq!(
        offline_resizes.len(),
        1,
        "enabling offline banner must emit exactly 1 ResizeSession(rows=34)"
    );
    assert_last_row_visible(&mut shell, 1_440, 900, "OFFLINE_34")?;

    // Repeating identical offline telemetry emits zero duplicate ResizeSession.
    shell.set_telemetry(tele);
    assert!(
        shell.take_pty_actions().is_empty(),
        "repeated identical offline telemetry must emit zero ResizeSession"
    );

    // Reconnect (link_offline = false -> 34 -> 35 rows).
    tele.link_offline = false;
    shell.set_telemetry(tele);
    assert_eq!(shell.terminal().with_vt(|vt| vt.rows()), 35);
    let reconnect_resizes: Vec<_> = shell
        .take_pty_actions()
        .into_iter()
        .filter(|a| matches!(a, PtyShellAction::ResizeSession { rows: 35, .. }))
        .collect();
    assert_eq!(
        reconnect_resizes.len(),
        1,
        "clearing offline banner must emit 1 ResizeSession(rows=35)"
    );
    assert_last_row_visible(&mut shell, 1_440, 900, "RECONNECTED_35")?;

    // 3. Offline banner invariant at 1280x800 (30 -> 29 rows).
    let mut shell_small = BoringShell::with_v16_demo_workspace();
    let (c1280, r1280) = terminal_grid_for_viewport(1_280, 800, true);
    let _ = shell_small.resize_active_terminal(c1280, r1280)?;
    assert_eq!(shell_small.terminal().with_vt(|vt| vt.rows()), 30);
    assert_last_row_visible(&mut shell_small, 1_280, 800, "SMALL_30")?;

    tele.link_offline = true;
    shell_small.set_telemetry(tele);
    assert_eq!(shell_small.terminal().with_vt(|vt| vt.rows()), 29);
    assert_last_row_visible(&mut shell_small, 1_280, 800, "SMALL_OFF_29")?;

    // 4. SessionLinkState::Disconnected via sync_live_sessions shrinks rows by the 28px banner
    //    and restores them cleanly upon reconnect, while sync_terminal_grid_for_viewport is idempotent.
    let mut live_shell = BoringShell::with_v16_live_workspace(None, Some("macbook".into()));
    assert!(live_shell.sync_terminal_grid_for_viewport(1_440, 900));
    assert!(!live_shell.sync_terminal_grid_for_viewport(1_440, 900));
    let active_id = live_shell.left_rail().active_session_id().to_owned();
    assert_eq!(live_shell.terminal().with_vt(|vt| vt.rows()), 35);
    let _ = live_shell.take_pty_actions();

    live_shell.hydrate_live_pty_sessions(&[owo_mux::live_data::LivePtySessionMeta {
        session_id: active_id.clone(),
        title: "live".into(),
        folder_id: None,
        host: "macbook".into(),
        workspace: "owo".into(),
        cwd: None,
        live: true,
        disconnected: true,
        link_state: owo_mux::left_rail::SessionLinkState::Disconnected,
        child_pid: None,
        command: None,
        agent_profile: None,
        title_pinned: false,
    }]);
    assert_eq!(live_shell.terminal().with_vt(|vt| vt.rows()), 34);
    let disc_resizes: Vec<_> = live_shell
        .take_pty_actions()
        .into_iter()
        .filter(|a| matches!(a, PtyShellAction::ResizeSession { rows: 34, .. }))
        .collect();
    assert_eq!(
        disc_resizes.len(),
        1,
        "SessionLinkState::Disconnected must emit 1 ResizeSession(rows=34)"
    );
    assert_last_row_visible(&mut live_shell, 1_440, 900, "LINK_DISCONNECTED")?;

    live_shell.hydrate_live_pty_sessions(&[owo_mux::live_data::LivePtySessionMeta {
        session_id: active_id,
        title: "live".into(),
        folder_id: None,
        host: "macbook".into(),
        workspace: "owo".into(),
        cwd: None,
        live: true,
        disconnected: false,
        link_state: owo_mux::left_rail::SessionLinkState::Connected,
        child_pid: None,
        command: None,
        agent_profile: None,
        title_pinned: false,
    }]);
    assert_eq!(live_shell.terminal().with_vt(|vt| vt.rows()), 35);
    let reconn_resizes: Vec<_> = live_shell
        .take_pty_actions()
        .into_iter()
        .filter(|a| matches!(a, PtyShellAction::ResizeSession { rows: 35, .. }))
        .collect();
    assert_eq!(
        reconn_resizes.len(),
        1,
        "reconnecting SessionLinkState::Connected must emit 1 ResizeSession(rows=35)"
    );
    assert_last_row_visible(&mut live_shell, 1_440, 900, "LINK_RECONNECTED")?;
    Ok(())
}

#[test]
fn ticket_124_esc_hold_delete_left_rail_gate_pty_forward_and_close_pointer_leave() -> TestResult {
    use std::io::{ErrorKind, Read};
    use std::os::unix::net::UnixStream;

    let clock = ManualClock::new(120_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");

    let (client_stream, mut pty_peer) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let drain_pty = |peer: &mut UnixStream| -> Result<Vec<u8>, std::io::Error> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            match peer.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }
        Ok(out)
    };

    let initial_count = shell.left_rail().sessions().len();
    assert!(initial_count >= 3);

    // 1. Terminal focus (focused_panel == None): Esc hold never arms/deletes; Esc tap forwards 0x1b.
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    assert_eq!(shell.focused_panel(), None);
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);

    let res = shell.inject_batch(
        &batch(vec![InjectEvent::KeyHold {
            key: "Escape".into(),
            modifiers: Vec::new(),
            duration_ms: 1_600,
        }]),
        &clock,
    )?;
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);

    // macOS initial press dispatches KeyDown("Escape") + KeyTap("Escape"): must forward 0x1b and never delete.
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            key_tap("Escape", &[], 1),
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);
    assert_eq!(
        drain_pty(&mut pty_peer)?,
        b"\x1b",
        "Escape in Terminal (focused_panel == None) must immediately forward 0x1b to PTY"
    );

    // 2. Center Terminal focus (focused_panel == Some(PanelFocus::Center)): never deletes; forwards 0x1b.
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("ArrowRight", &["cmd"], 2),
            key_tap("b", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::Center));
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);

    let res = shell.inject_batch(
        &batch(vec![InjectEvent::KeyHold {
            key: "Escape".into(),
            modifiers: Vec::new(),
            duration_ms: 1_600,
        }]),
        &clock,
    )?;
    assert!(!res.hold_delete_triggered);

    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            key_tap("Escape", &[], 1),
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);
    assert_eq!(
        drain_pty(&mut pty_peer)?,
        b"\x1b",
        "Escape with PanelFocus::Center must immediately forward 0x1b to attached PTY"
    );

    // 3. Typing in Terminal Viewport: Esc hold never arms/deletes.
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("terminal_viewport"),
            InjectEvent::Text {
                text: "draft".into(),
            },
        ]),
        &clock,
    )?;
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);
    let _ = drain_pty(&mut pty_peer)?;

    // 4. Right Panel focus (Some(PanelFocus::RightPanel)): holding Escape never arms or deletes.
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("terminal_viewport"),
            key_tap("ArrowRight", &["cmd"], 2),
        ]),
        &clock,
    )?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);

    let res = shell.inject_batch(
        &batch(vec![InjectEvent::KeyHold {
            key: "Escape".into(),
            modifiers: Vec::new(),
            duration_ms: 1_600,
        }]),
        &clock,
    )?;
    assert!(!res.hold_delete_triggered);

    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            key_tap("Escape", &[], 1),
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert_eq!(shell.focused_panel(), None);
    assert!(shell.active_hold_delete().is_none());
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), initial_count);
    assert!(
        drain_pty(&mut pty_peer)?.is_empty(),
        "Escape on RightPanel must clear focus without forwarding 0x1b to PTY"
    );

    // 5. Left Rail focus (Some(PanelFocus::LeftRail)): KeyDown+KeyTap keeps hold armed; KeyUp cancels; 1600ms deletes.
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            key_tap("Escape", &[], 1),
            InjectEvent::AdvanceMs { ms: 800 },
        ]),
        &clock,
    )?;
    assert!(
        shell.active_hold_delete().is_some(),
        "macOS KeyDown+KeyTap on LeftRail must keep active_hold_delete intact until KeyUp or 1600ms"
    );
    assert!(
        drain_pty(&mut pty_peer)?.is_empty(),
        "Escape on LeftRail must NOT forward 0x1b to PTY"
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyUp {
            key: "Escape".into(),
            modifiers: Vec::new(),
        }]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_none());
    assert_eq!(shell.left_rail().sessions().len(), initial_count);

    // Full 1600ms hold on LeftRail deletes active session and switches cleanly.
    let doomed_active = shell.left_rail().active_session_id().to_owned();
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "Escape".into(),
                modifiers: Vec::new(),
            },
            key_tap("Escape", &[], 1),
            InjectEvent::AdvanceMs { ms: 1_600 },
        ]),
        &clock,
    )?;
    assert!(res.hold_delete_triggered);
    assert!(shell.active_hold_delete().is_none());
    assert_eq!(shell.left_rail().sessions().len(), initial_count - 1);
    assert_ne!(shell.left_rail().active_session_id(), doomed_active);
    assert!(drain_pty(&mut pty_peer)?.is_empty());

    // KeyHold("Escape", 1600) triggers ONLY when LeftRail is focused.
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    let res = shell.inject_batch(
        &batch(vec![InjectEvent::KeyHold {
            key: "Escape".into(),
            modifiers: Vec::new(),
            duration_ms: 1_600,
        }]),
        &clock,
    )?;
    assert!(res.hold_delete_triggered);

    // 6. Close-button pointer-leave cancel: stays armed inside button rect, cancels immediately on leave.
    let count_before_close = shell.left_rail().sessions().len();
    assert!(count_before_close >= 2);
    let target_sid = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id != shell.left_rail().active_session_id())
        .map(|s| s.id.clone())
        .ok_or("expected at least two sessions")?;
    let close_target_id = format!("session_close_{target_sid}");
    let (_, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let close_rect = rects
        .iter()
        .find(|r| r.id == close_target_id)
        .ok_or("missing session_close hit rect")?;

    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                target_id: Some(close_target_id.clone()),
            },
            InjectEvent::AdvanceMs { ms: 800 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_some());

    // PointerMove still inside session_close_<sid> keeps the hold armed.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerMove {
            x: close_rect.x + close_rect.width * 0.5,
            y: close_rect.y + close_rect.height * 0.5,
        }]),
        &clock,
    )?;
    assert!(
        shell.active_hold_delete().is_some(),
        "PointerMove within session_close_<sid> must keep hold armed"
    );

    // PointerMove off session_close_<sid> immediately clears active_hold_delete and deletes zero sessions.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerMove {
            x: (close_rect.x - 20.0).max(0.0),
            y: close_rect.y + close_rect.height * 0.5,
        }]),
        &clock,
    )?;
    assert!(
        shell.active_hold_delete().is_none(),
        "PointerMove off session_close_<sid> must immediately cancel close-button hold"
    );
    let res = shell.inject_batch(&batch(vec![InjectEvent::AdvanceMs { ms: 1_000 }]), &clock)?;
    assert!(!res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), count_before_close);
    assert!(
        shell
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == target_sid)
    );

    // Window pointer exit (`clear_hover`) also cancels an active close-button hold cleanly.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                target_id: Some(close_target_id),
            },
            InjectEvent::AdvanceMs { ms: 800 },
        ]),
        &clock,
    )?;
    assert!(shell.active_hold_delete().is_some());
    assert!(shell.clear_hover());
    assert!(shell.active_hold_delete().is_none());
    let _ = shell.inject_batch(&batch(vec![InjectEvent::AdvanceMs { ms: 1_000 }]), &clock)?;
    assert_eq!(shell.left_rail().sessions().len(), count_before_close);
    Ok(())
}

#[test]
fn ticket_134_active_window_and_active_pane_scroll_routing() -> TestResult {
    use owo_mux::left_rail::LeftRailState;
    use owo_mux::render_target::Rect;
    use owo_mux::right_panel::{ArtifactEntry, TicketEntry};

    let clock = ManualClock::new(100_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    assert!(
        shell.is_window_active(),
        "headless/test BoringShell must default to window_active = true"
    );

    // Seed overflowing Left Rail (15+ sessions), overflowing Right Panel (25 tickets & 25 artifacts),
    // and deep terminal scrollback (60 lines).
    for i in 0..12 {
        let _ = shell.left_rail_mut().create_live_shell_session(
            Some("REMOTE"),
            &format!("scroll-sess-{i:02}"),
            "mbp",
            "owo-core-v2",
        );
    }
    shell.right_panel_mut().tickets = (0..25)
        .map(|i| TicketEntry {
            id: format!("#{}", 300 + i),
            title: format!("Scrollable ticket {i:02}"),
            status: "todo".into(),
            repo: "OwO-Workshop/owo-core-v2".into(),
            body: format!("Detail {i}"),
            labels: Vec::new(),
            url: None,
        })
        .collect();
    shell.right_panel_mut().artifacts = (0..25)
        .map(|i| ArtifactEntry {
            title: format!("doc-{i:02}.md"),
            kind: "Plan".into(),
            updated_label: "1m ago".into(),
            preview: format!("Bounded preview for doc-{i:02}"),
            path: None,
            remote_ref: None,
        })
        .collect();
    let mut bulk = String::new();
    for i in 0..60 {
        bulk.push_str(&format!("\r\nscrollback-line-{i:02}"));
    }
    shell.terminal_mut().feed_bytes(bulk.as_bytes());
    shell.scroll_terminal(-100);
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    let layout = compute_v16_layout(1_440, 900, true);
    let left_pt = (
        layout.left_rail[0] + layout.left_rail[2] * 0.5,
        layout.left_rail[1] + layout.left_rail[3] * 0.5,
    );
    let term_pt = (
        layout.terminal[0] + layout.terminal[2] * 0.5,
        layout.terminal[1] + layout.terminal[3] * 0.5,
    );
    let rp = layout.right_panel.ok_or("expected open right panel")?;
    let right_pt = (rp[0] + rp[2] * 0.5, rp[1] + rp[3] * 0.5);
    let top_pt = (
        layout.top_bar[0] + layout.top_bar[2] * 0.5,
        layout.top_bar[1] + layout.top_bar[3] * 0.5,
    );

    // 1. Inactive window (`window_active == false`) ignores scroll events completely on every pane.
    assert!(shell.on_window_blur());
    assert!(!shell.is_window_active());
    let inactive_out = shell.inject_batch(
        &batch(vec![
            InjectEvent::Scroll {
                x: left_pt.0,
                y: left_pt.1,
                dx: 0.0,
                dy: -6.0,
            },
            InjectEvent::Scroll {
                x: right_pt.0,
                y: right_pt.1,
                dx: 0.0,
                dy: -6.0,
            },
            InjectEvent::Scroll {
                x: term_pt.0,
                y: term_pt.1,
                dx: 0.0,
                dy: 6.0,
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().scroll_offset_px(), 0.0);
    assert_eq!(shell.right_panel().scroll_offset_px(), 0.0);
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);
    assert!(
        inactive_out
            .dispatched
            .iter()
            .all(|d| d.action == "scroll:ignored_inactive_window")
    );

    // Explicit setter also gates cleanly and `on_window_focus()` re-enables scroll.
    assert!(shell.on_window_focus());
    assert!(shell.is_window_active());
    assert!(shell.set_window_active(false));
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: term_pt.0,
            y: term_pt.1,
            dx: 0.0,
            dy: 6.0,
        }]),
        &clock,
    )?;
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);
    assert!(shell.set_window_active(true));

    // 2. Scroll over Left Rail scrolls ONLY Left Rail (never Right Panel or Terminal).
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: left_pt.0,
            y: left_pt.1,
            dx: 0.0,
            dy: -8.0,
        }]),
        &clock,
    )?;
    let left_after = shell.left_rail().scroll_offset_px();
    assert!(left_after > 0.0, "Left Rail should scroll when hovered");
    assert_eq!(shell.right_panel().scroll_offset_px(), 0.0);
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    // 3. Scroll over Right Panel scrolls ONLY Right Panel (never Left Rail or Terminal).
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: right_pt.0,
            y: right_pt.1,
            dx: 0.0,
            dy: -8.0,
        }]),
        &clock,
    )?;
    let right_after = shell.right_panel().scroll_offset_px();
    assert!(right_after > 0.0, "Right Panel should scroll when hovered");
    assert_eq!(shell.left_rail().scroll_offset_px(), left_after);
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    // 4. Scroll over Terminal scrolls ONLY Terminal (never Left Rail or Right Panel).
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: term_pt.0,
            y: term_pt.1,
            dx: 0.0,
            dy: 6.0,
        }]),
        &clock,
    )?;
    let term_after = shell.terminal().with_vt(|vt| vt.scroll_offset());
    assert!(term_after > 0, "Terminal should scroll when hovered");
    assert_eq!(shell.left_rail().scroll_offset_px(), left_after);
    assert_eq!(shell.right_panel().scroll_offset_px(), right_after);

    // 5. Scroll over Top Bar / non-scrollable chrome leaks into ZERO panes.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: top_pt.0,
            y: top_pt.1,
            dx: 0.0,
            dy: -6.0,
        }]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().scroll_offset_px(), left_after);
    assert_eq!(shell.right_panel().scroll_offset_px(), right_after);
    assert_eq!(
        shell.terminal().with_vt(|vt| vt.scroll_offset()),
        term_after
    );

    // 6. Verify clipped Left Rail + bounded Artifact preview + §3.4 Boring vs Fun layout parity.
    shell.right_panel_mut().set_tab(RightPanelTab::Files);
    shell.right_panel_mut().select_artifact(0);
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: right_pt.0,
            y: right_pt.1,
            dx: 0.0,
            dy: -10.0,
        }]),
        &clock,
    )?;
    let _ = shell.select_biome("slate-dark");
    let (boring_scene, boring_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.select_biome("ancient-temple");
    let (fun_scene, fun_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;

    let rail_bounds = Rect::new(
        layout.left_rail[0],
        layout.left_rail[1],
        layout.left_rail[2],
        layout.left_rail[3],
    );
    let list_rect = LeftRailState::v16_list_rect(rail_bounds);
    let keybar_border = boring_scene
        .quads
        .iter()
        .find(|q| q.id == "keybar_top_border")
        .ok_or("missing keybar_top_border")?;
    for q in boring_scene
        .quads
        .iter()
        .filter(|q| q.kind == "session_item")
    {
        assert!(
            q.y >= list_rect.y - 1e-6 && q.y + q.height <= keybar_border.y,
            "session '{}' must stay clipped above 4x2 keybar",
            q.id
        );
    }

    let preview = boring_scene
        .quads
        .iter()
        .find(|q| q.id == "right_artifact_preview")
        .ok_or("artifact preview must stay visible with 25 scrolled artifacts")?;
    assert!(preview.y + preview.height <= rp[1] + rp[3]);
    assert!(
        fun_scene
            .quads
            .iter()
            .any(|q| q.id == "right_artifact_preview")
    );

    // §3.4 Strict Layout Invariant holds across Boring and Fun while scrolled.
    assert_eq!(
        boring_rects, fun_rects,
        "§3.4 Strict Layout Invariant must hold identically across Boring & Fun when scrolled"
    );

    Ok(())
}

#[test]
fn ticket_133_cmd_arrow_first_entry_and_single_vs_double_tap_polarity() -> TestResult {
    let clock = ManualClock::new(200_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");

    // 1. First Cmd+Arrow from focused_panel == None always enters LeftRail (never RightPanel).
    shell.right_panel_mut().is_open = false;
    assert_eq!(shell.focused_panel(), None);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        shell.focused_panel(),
        Some(PanelFocus::LeftRail),
        "first Cmd+ArrowRight from None must enter LeftRail"
    );
    assert!(
        !shell.right_panel().is_open,
        "first Cmd+ArrowRight entering LeftRail must not open RightPanel"
    );
    assert_eq!(
        shell.left_rail().keycap_tap_state,
        Some((owo_mux::left_rail::KeybarKeyId::CmdNav, 1)),
        "#117 single tap tick must illuminate on Cmd+Arrow"
    );

    // Verify first Cmd+ArrowLeft and Cmd+ArrowDown from None also enter LeftRail.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    assert_eq!(shell.focused_panel(), None);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));

    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    assert_eq!(shell.focused_panel(), None);
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));

    // 2. Single Cmd+ArrowLeft/Right inside LeftRail toggles active folder without leaving LeftRail.
    let active_folder = shell
        .left_rail()
        .active_session()
        .and_then(|s| s.folder_id().map(str::to_owned))
        .ok_or("active session missing folder")?;
    let folder_collapsed = |s: &BoringShell| -> bool {
        s.left_rail()
            .folders()
            .iter()
            .find(|f| f.name == active_folder)
            .is_some_and(|f| f.collapsed)
    };
    let collapsed0 = folder_collapsed(&shell);
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        shell.focused_panel(),
        Some(PanelFocus::LeftRail),
        "single Cmd+ArrowRight inside LeftRail must keep focus on LeftRail"
    );
    assert_ne!(
        folder_collapsed(&shell),
        collapsed0,
        "single Cmd+ArrowRight inside LeftRail must toggle active folder"
    );
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));
    assert_eq!(
        folder_collapsed(&shell),
        collapsed0,
        "single Cmd+ArrowLeft inside LeftRail must restore active folder"
    );

    // 3. Double-tap Cmd+ArrowRight x2 (<=300ms) switches LeftRail -> RightPanel (opening it)
    //    without leaving the LeftRail folder accidentally toggled, and lights 2nd #117 tick.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    clock.sleep(Duration::from_millis(100));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert!(shell.right_panel().is_open);
    assert_eq!(
        shell.focused_panel(),
        Some(PanelFocus::RightPanel),
        "double-tap Cmd+ArrowRight x2 within 300ms must switch to RightPanel"
    );
    assert_eq!(
        folder_collapsed(&shell),
        collapsed0,
        "double-tap Cmd+ArrowRight x2 must not leave LeftRail folder toggled"
    );
    assert_eq!(
        shell.left_rail().keycap_tap_state,
        Some((owo_mux::left_rail::KeybarKeyId::CmdNav, 2)),
        "#117 double-tap tick #2 must illuminate on Cmd+Arrow x2"
    );

    // 4. Single Cmd+ArrowRight/Left inside RightPanel cycles tabs without switching focused_panel.
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Tickets);
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Speak);
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Files);
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Speak);

    // 5. Double-tap Cmd+ArrowLeft x2 (<=300ms) switches RightPanel -> LeftRail
    //    without leaving RightPanel's active tab shifted by tap 1.
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    clock.sleep(Duration::from_millis(120));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        shell.focused_panel(),
        Some(PanelFocus::LeftRail),
        "double-tap Cmd+ArrowLeft x2 within 300ms must switch back to LeftRail"
    );
    assert_eq!(
        shell.right_panel().active_tab,
        RightPanelTab::Speak,
        "double-tap Cmd+ArrowLeft x2 must revert tap-1 tab cycle cleanly"
    );
    Ok(())
}

fn drain_pty_nonblocking(
    peer: &mut std::os::unix::net::UnixStream,
) -> Result<Vec<u8>, std::io::Error> {
    use std::io::{ErrorKind, Read};
    let mut out = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        match peer.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) => return Err(err),
        }
    }
    Ok(out)
}

#[test]
fn ticket_133_tab_and_shift_tab_panel_cycle_preserves_pty_tab() -> TestResult {
    let clock = ManualClock::new(210_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (client_stream, mut pty_peer) = std::os::unix::net::UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let session_ids: Vec<String> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.clone())
        .collect();
    assert!(session_ids.len() >= 3);
    let initial_sid = shell.left_rail().active_session_id().to_owned();
    let initial_idx = session_ids
        .iter()
        .position(|id| id == &initial_sid)
        .ok_or("active session missing from left rail")?;
    let next_sid = &session_ids[(initial_idx + 1) % session_ids.len()];

    // 1. terminal_viewport focused (focused_panel == None): Tab goes to PTY.
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    assert_eq!(shell.focused_panel(), None);
    let _ = shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert_eq!(
        drain_pty_nonblocking(&mut pty_peer)?,
        b"\t",
        "Tab when terminal_viewport is focused must forward \\t to attached PTY"
    );
    assert_eq!(shell.left_rail().active_session_id(), initial_sid);

    // 2. Side panel focus active (LeftRail via Cmd+Left): Tab cycles sessions (not panels) without
    //    leaking \t; Cmd+Right still moves panel focus to RightPanel.
    shell.right_panel_mut().is_open = false;
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));

    let _ = shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert_eq!(
        shell.focused_panel(),
        Some(PanelFocus::LeftRail),
        "Tab from LeftRail must cycle sessions while preserving LeftRail focus"
    );
    assert_eq!(shell.left_rail().active_session_id(), next_sid.as_str());
    assert_eq!(shell.terminal().session_id(), next_sid.as_str());
    assert!(
        drain_pty_nonblocking(&mut pty_peer)?.is_empty(),
        "Tab while cycling sessions from LeftRail must NOT leak \\t to PTY"
    );

    // 3. Cmd+Right×2 navigates to RightPanel, and Shift+Tab from RightPanel cycles to previous session.
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 2)]), &clock)?;
    assert!(shell.right_panel().is_open);
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));

    let _ = shell.inject_batch(&batch(vec![key_tap("Tab", &["shift"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));
    assert_eq!(shell.left_rail().active_session_id(), initial_sid);
    assert_eq!(shell.terminal().session_id(), initial_sid);
    assert!(drain_pty_nonblocking(&mut pty_peer)?.is_empty());
    Ok(())
}

#[test]
fn ticket_133_type_to_focus_from_side_panels_routes_directly_to_pty_without_dropping_char()
-> TestResult {
    let clock = ManualClock::new(220_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (client_stream, mut pty_peer) = std::os::unix::net::UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    // 1. From LeftRail (e.g. after Cmd+Left or Cmd+Down): typing "a" clears focused_panel,
    //    focuses terminal_viewport, and sends "a" directly to PTY without dropping it.
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));

    let res = shell.inject_batch(&batch(vec![InjectEvent::Text { text: "a".into() }]), &clock)?;
    assert_eq!(shell.focused_panel(), None);
    assert_eq!(res.focused_id.as_deref(), Some("terminal_viewport"));
    assert_eq!(
        drain_pty_nonblocking(&mut pty_peer)?,
        b"a",
        "Type-to-Focus from LeftRail must route directly to attached PTY"
    );

    // 2. From RightPanel with attached PTY: typing "z" clears focused_panel, focuses terminal_viewport,
    //    and sends "z" directly to PTY.
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    clock.sleep(Duration::from_millis(500));
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowRight", &["cmd"], 2)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::RightPanel));

    let res = shell.inject_batch(&batch(vec![InjectEvent::Text { text: "z".into() }]), &clock)?;
    assert_eq!(shell.focused_panel(), None);
    assert_eq!(res.focused_id.as_deref(), Some("terminal_viewport"));
    assert_eq!(
        drain_pty_nonblocking(&mut pty_peer)?,
        b"z",
        "Type-to-Focus from RightPanel must route directly to attached PTY"
    );

    // 3. Direct PTY typing continues seamlessly in terminal_viewport.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Text { text: "ls".into() }]),
        &clock,
    )?;
    assert_eq!(
        drain_pty_nonblocking(&mut pty_peer)?,
        b"ls",
        "typing when terminal_viewport is focused must drive PTY directly"
    );

    // 4. Cmd+ArrowDown session switch never traps subsequent typing outside the terminal viewport.
    let (next_stream, mut next_peer) = std::os::unix::net::UnixStream::pair()?;
    next_peer.set_nonblocking(true)?;
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowDown", &["cmd"], 1)]), &clock)?;
    shell.attach_active_pty_stream(next_stream)?;
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text { text: "pwd".into() },
            key_tap("Enter", &[], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.focused_panel(), None);
    assert_eq!(res.focused_id.as_deref(), Some("terminal_viewport"));
    assert_eq!(
        drain_pty_nonblocking(&mut next_peer)?,
        b"pwd\r",
        "typing immediately after Cmd+Down session switch must reach the new session's PTY"
    );
    Ok(())
}

#[test]
fn ticket_133_cmd_enter_and_shift_enter_insert_newline_in_helper_without_hijacking_pty()
-> TestResult {
    let clock = ManualClock::new(230_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (client_stream, mut pty_peer) = std::os::unix::net::UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    // 1. Cmd+Enter in terminal viewport does not trap focus or emit stray bytes.
    let res = shell.inject_batch(&batch(vec![key_tap("Enter", &["cmd"], 1)]), &clock)?;
    assert_eq!(res.focused_id.as_deref(), Some("terminal_viewport"));
    assert!(drain_pty_nonblocking(&mut pty_peer)?.is_empty());

    // 2. Master OwO Helper modal: Cmd+Enter and Shift+Enter both insert '\n' into helper_draft
    //    without submitting!
    let _ = shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 2)]), &clock)?;
    let lines_before = shell.helper_lines().len();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "first".into(),
            },
            key_tap("Enter", &["cmd"], 1),
            InjectEvent::Text {
                text: "second".into(),
            },
            key_tap("Enter", &["shift"], 1),
            InjectEvent::Text {
                text: "third".into(),
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.helper_draft(),
        "first\nsecond\nthird",
        "Cmd+Enter and Shift+Enter must insert newlines in Helper modal draft"
    );
    assert_eq!(
        shell.helper_lines().len(),
        lines_before,
        "Cmd+Enter / Shift+Enter in Helper must not submit draft"
    );
    Ok(())
}

#[test]
fn ticket_133_cmd_digits_open_unified_settings_pre_filtered_without_switching_sessions()
-> TestResult {
    let clock = ManualClock::new(240_000);
    let mut shell = BoringShell::with_v16_demo_workspace();

    let initial_session = shell.left_rail().active_session_id().to_owned();
    let second_session = shell.left_rail().sessions()[1].id.clone();
    let categories: Vec<String> = shell
        .settings()
        .categories()
        .iter()
        .map(|c| c.id.clone())
        .collect();
    assert!(categories.len() >= 2);
    assert!(!shell.settings().is_open);

    // 1. Cmd+2 while Settings is closed switches to session #2 without yanking into Settings (#321).
    let _ = shell.inject_batch(&batch(vec![key_tap("2", &["cmd"], 1)]), &clock)?;
    assert!(
        !shell.settings().is_open,
        "Cmd+2 while Settings is closed must NOT yank terminal into Settings"
    );
    assert_eq!(shell.left_rail().active_session_id(), second_session);

    // 2. Cmd+1 switches back to session #1 while Settings is closed.
    let _ = shell.inject_batch(&batch(vec![key_tap("1", &["cmd"], 1)]), &clock)?;
    assert!(!shell.settings().is_open);
    assert_eq!(shell.left_rail().active_session_id(), initial_session);

    // 3. When Settings IS open (via Cmd+/), Cmd+2 / Cmd+1 / Cmd+9 select Settings categories.
    let _ = shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert!(shell.settings().is_open);
    let _ = shell.inject_batch(&batch(vec![key_tap("2", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.settings().active_category(), categories[1]);
    assert_eq!(shell.left_rail().active_session_id(), initial_session);
    assert_eq!(
        shell.left_rail().pressed_key,
        Some(owo_mux::left_rail::KeybarKeyId::CmdSlash)
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("1", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.settings().active_category(), categories[0]);
    let _ = shell.inject_batch(&batch(vec![key_tap("9", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.settings().active_category(), "all");
    assert_eq!(shell.left_rail().active_session_id(), initial_session);
    Ok(())
}

#[test]
fn ticket_141_vt100_sgr_mouse_forwarding_and_scrollback_restore() -> TestResult {
    let clock = ManualClock::new(250_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (mux_stream, mut pty_peer) = std::os::unix::net::UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux_stream)?;

    // Seed enough lines to create real scrollback, then enable ?1000 + ?1006 SGR mouse reporting.
    for i in 0..45 {
        shell
            .terminal_mut()
            .feed_bytes(format!("line-{i:02}\r\n").as_bytes());
    }
    shell.terminal_mut().feed_bytes(b"\x1b[?1000h\x1b[?1006h");
    assert!(
        shell
            .terminal()
            .with_vt(|vt| vt.modes())
            .intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
    );

    let (_scene, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let vp = rects
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing terminal_viewport rect")?;
    let click_x = vp.x + 24.0;
    let click_y = vp.y + 24.0;

    // 1. PointerDown + PointerUp over terminal_viewport emit SGR press/release (`\x1b[<0;c;rM/m`).
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: click_x,
                y: click_y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerUp {
                x: click_x,
                y: click_y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    let mouse_click_bytes = String::from_utf8(drain_pty_nonblocking(&mut pty_peer)?)?;
    assert!(
        mouse_click_bytes.contains("\x1b[<0;")
            && mouse_click_bytes.contains('M')
            && mouse_click_bytes.contains('m'),
        "expected SGR press+release bytes, observed {mouse_click_bytes:?}"
    );

    // 2. Scroll up/down over terminal_viewport emits SGR wheel (`\x1b[<64;...M` / `\x1b[<65;...M`)
    //    without modifying local scrollback offset.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Scroll {
                x: click_x,
                y: click_y,
                dx: 0.0,
                dy: 3.0,
            },
            InjectEvent::Scroll {
                x: click_x,
                y: click_y,
                dx: 0.0,
                dy: -3.0,
            },
        ]),
        &clock,
    )?;
    let wheel_bytes = String::from_utf8(drain_pty_nonblocking(&mut pty_peer)?)?;
    assert!(
        wheel_bytes.contains("\x1b[<64;") && wheel_bytes.contains("\x1b[<65;"),
        "expected SGR wheel up+down bytes, observed {wheel_bytes:?}"
    );
    assert_eq!(
        shell.terminal().with_vt(|vt| vt.scroll_offset()),
        0,
        "local scrollback must remain untouched while ?1000h is enabled"
    );

    // 3. Disabling ?1000l restores local scrollback and stops forwarding mouse bytes to PTY.
    shell.terminal_mut().feed_bytes(b"\x1b[?1000l");
    assert!(
        !shell
            .terminal()
            .with_vt(|vt| vt.modes())
            .intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: click_x,
            y: click_y,
            dx: 0.0,
            dy: 4.0,
        }]),
        &clock,
    )?;
    assert!(
        drain_pty_nonblocking(&mut pty_peer)?.is_empty(),
        "scroll must not write mouse reports once ?1000l is received"
    );
    assert!(
        shell.terminal().with_vt(|vt| vt.scroll_offset()) > 0,
        "local scrollback must work again after ?1000l"
    );
    Ok(())
}

#[test]
fn ticket_141_osc8_hyperlink_click_queues_safe_uri_and_rejects_unsafe_schemes() -> TestResult {
    let clock = ManualClock::new(260_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    shell.terminal_mut().feed_bytes(
        b"\x1b[2J\x1b[1;1H\x1b]8;;https://example.com/docs\x07docs\x1b]8;;\x07 \x1b]8;;javascript:alert(1)\x07bad\x1b]8;;\x07",
    );

    let (_scene, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let link_rects: Vec<&owo_ctl::LayoutRect> = rects
        .iter()
        .filter(|r| r.id.starts_with("term_link_"))
        .collect();
    assert_eq!(
        link_rects.len(),
        1,
        "only the validated https:// OSC-8 hyperlink may emit a clickable hit rect"
    );
    let link_id = link_rects[0].id.clone();

    // Plain left-click does NOT open hyperlinks (#321 / A7.4); Cmd+Click does.
    let _ = shell.inject_batch(&batch(vec![click_target(&link_id)]), &clock)?;
    assert_eq!(shell.take_pending_hyperlink_open(), None);

    shell.set_cmd_held(true);
    let _ = shell.inject_batch(&batch(vec![click_target(&link_id)]), &clock)?;
    assert_eq!(
        shell.take_pending_hyperlink_open().as_deref(),
        Some("https://example.com/docs")
    );
    shell.set_cmd_held(false);
    assert_eq!(shell.take_pending_hyperlink_open(), None);
    Ok(())
}

#[test]
fn ticket_311_slash_typing_routes_directly_to_pty_with_no_composer_popup() -> TestResult {
    let clock = ManualClock::new(270_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (client_stream, mut pty_peer) = std::os::unix::net::UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let _ = shell.inject_batch(
        &batch(vec![
            click_target("terminal_viewport"),
            InjectEvent::Text {
                text: "/help".into(),
            },
        ]),
        &clock,
    )?;
    assert_eq!(drain_pty_nonblocking(&mut pty_peer)?, b"/help");
    let (scene, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        !scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("composer_slash") || q.id.starts_with("terminal_composer")),
        "typing `/` in native terminal viewport must never render removed composer or slash popup"
    );
    assert!(
        !rects
            .iter()
            .any(|r| r.id.starts_with("composer_slash") || r.id.starts_with("terminal_composer")),
        "removed composer and slash popup must emit zero hit rects"
    );
    Ok(())
}

#[test]
fn ticket_141_unified_text_editor_in_helper_and_ctx_agent() -> TestResult {
    let clock = ManualClock::new(280_000);
    let mut shell = BoringShell::with_v16_demo_workspace();

    // 1. Open Helper modal via Cmd+Shift+K and exercise full TextEditor operations + file drop.
    let _ = shell.inject_batch(&batch(vec![key_tap("k", &["cmd", "shift"], 1)]), &clock)?;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "alpha beta".into(),
            },
            key_tap("Enter", &["shift"], 1),
            InjectEvent::Text {
                text: "gamma".into(),
            },
            // Move left 2 chars and delete one char backward ('g' 'a' 'm' | 'm' 'a' -> "gama").
            key_tap("ArrowLeft", &[], 1),
            key_tap("ArrowLeft", &[], 1),
            key_tap("Backspace", &[], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.helper_draft(), "alpha beta\ngama");

    // Multi-line rendering in Helper modal emits wrapped lines (`helper_input_txt` + `_1`).
    let (hlp_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(hlp_scene.texts.iter().any(|t| t.id == "helper_input_txt"));
    assert!(hlp_scene.texts.iter().any(|t| t.id == "helper_input_txt_1"));

    // Cmd+A selection + copy_selection + cut_selection work in Helper.
    let _ = shell.inject_batch(&batch(vec![key_tap("a", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.copy_selection().as_deref(), Some("alpha beta\ngama"));
    assert_eq!(shell.cut_selection().as_deref(), Some("alpha beta\ngama"));
    assert_eq!(shell.helper_draft(), "");

    // Native file drop into Helper formats paths safely via `format_dropped_file_paths`.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Text {
            text: "inspect".into(),
        }]),
        &clock,
    )?;
    let drop_res =
        shell.handle_dropped_files(&["/tmp/my report.txt".into()], (720.0, 420.0), 1_440, 900);
    assert!(
        drop_res.starts_with("drop_files:helper_input:1"),
        "expected drop into helper_input, observed {drop_res}"
    );
    assert_eq!(shell.helper_draft(), "inspect '/tmp/my report.txt'");

    // Close Helper modal.
    let res = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(!res.helper_modal_open);
    Ok(())
}

#[test]
fn ticket_188_helper_executes_slash_commands_nl_intents_and_truthful_fallback() -> TestResult {
    use owo_mux::palette::PaletteDescriptor;

    let mut shell = BoringShell::with_v16_demo_workspace();
    let clock = ManualClock::new(10_000);

    // Register runtime Fun biome descriptors so this test proves biome switching under BOTH
    // `--no-default-features` (runtime packs only) and `--all-features`.
    let base_tokens = shell.resolved_theme().tokens;
    for (id, short_label, label) in [
        ("ancient-temple", "Temple", "Ancient Temple"),
        ("space", "Space", "Space"),
        ("deep-ocean", "Ocean", "Deep Ocean"),
        ("enchanted-forest", "Forest", "Enchanted Forest"),
        ("desert-dunes", "Desert", "Desert Dunes"),
    ] {
        shell
            .palette_registry_mut()
            .register_descriptor(PaletteDescriptor {
                id: id.into(),
                short_label: short_label.into(),
                label: label.into(),
                tag: "RUNTIME PACK".into(),
                chrome_style: ChromeStyle::Pixel,
                slot_mode: owo_packs::SlotMode::Habitat,
                show_habitat: true,
                tokens: base_tokens,
                biome_art: None,
            });
    }

    // Open Helper modal via Cmd+Shift+K.
    let opened = shell.inject_batch(&batch(vec![key_tap("k", &["cmd", "shift"], 1)]), &clock)?;
    assert!(opened.helper_modal_open);

    let submit_helper =
        |shell: &mut BoringShell,
         text: &str,
         clock: &ManualClock|
         -> Result<owo_mux::shell::ShellInjectOutcome, Box<dyn std::error::Error>> {
            let outcome = shell.inject_batch(
                &batch(vec![
                    InjectEvent::Text {
                        text: text.to_owned(),
                    },
                    key_tap("Enter", &[], 1),
                ]),
                clock,
            )?;
            Ok(outcome)
        };

    // 1. Starting in minimal slate-dark: NL `change biome to space` immediately switches to pixel biome `space`.
    assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);
    let _ = submit_helper(&mut shell, "change biome to space", &clock)?;
    assert_eq!(shell.chrome_style(), ChromeStyle::Pixel);
    assert_eq!(shell.active_biome_id(), "space");
    assert_eq!(shell.palette_id(), "space");
    assert_eq!(
        shell
            .settings()
            .entries()
            .iter()
            .find(|e| e.key == "display.biome")
            .and_then(|e| e.current_value.as_str()),
        Some("space")
    );

    // 2. `/biome ocean`, direct shorthand `/space`, `/temple`, `/desert`, and NL `switch to forest biome`.
    let _ = submit_helper(&mut shell, "/biome ocean", &clock)?;
    assert_eq!(shell.active_biome_id(), "deep-ocean");
    let _ = submit_helper(&mut shell, "/space", &clock)?;
    assert_eq!(shell.active_biome_id(), "space");
    let _ = submit_helper(&mut shell, "/temple", &clock)?;
    assert_eq!(shell.active_biome_id(), "ancient-temple");
    let _ = submit_helper(&mut shell, "/desert", &clock)?;
    assert_eq!(shell.active_biome_id(), "desert-dunes");
    let _ = submit_helper(&mut shell, "switch to forest biome", &clock)?;
    assert_eq!(shell.active_biome_id(), "enchanted-forest");

    // 3. Switching back to Biome #1 minimal + nord-clean scheme via `/biome nord` updates chrome_style to Minimal.
    let _ = submit_helper(&mut shell, "/biome nord", &clock)?;
    assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);
    assert_eq!(shell.active_biome_id(), "minimal");
    assert_eq!(shell.active_color_scheme(), "nord-clean");

    // 4. `/status`, `/tickets`, `/artifacts`, `/speak`, `/help`, `/new <name>`, `/refresh`, `/settings`.
    let _ = submit_helper(&mut shell, "/status", &clock)?;
    assert!(
        shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("biome minimal (nord-clean)"))
    );

    shell.right_panel_mut().is_open = false;
    let _ = submit_helper(&mut shell, "/tickets", &clock)?;
    assert!(shell.right_panel().is_open);
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Tickets);
    assert!(
        shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("Tickets") && l.text.contains("in_progress"))
    );

    let _ = submit_helper(&mut shell, "/artifacts", &clock)?;
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Files);

    let _ = submit_helper(&mut shell, "/speak", &clock)?;
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Speak);

    let _ = submit_helper(&mut shell, "show tickets", &clock)?;
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Tickets);

    let _ = submit_helper(&mut shell, "open artifacts", &clock)?;
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Files);

    let sessions_before = shell.left_rail().sessions().len();
    let _ = submit_helper(&mut shell, "/new helper-demo", &clock)?;
    assert_eq!(shell.left_rail().sessions().len(), sessions_before + 1);
    assert_eq!(
        shell.left_rail().active_session().map(|s| s.name.as_str()),
        Some("helper-demo")
    );

    let _ = submit_helper(&mut shell, "new session release-check", &clock)?;
    assert_eq!(shell.left_rail().sessions().len(), sessions_before + 2);
    assert_eq!(
        shell.left_rail().active_session().map(|s| s.name.as_str()),
        Some("release-check")
    );

    assert!(!shell.has_pending_refresh());
    let _ = submit_helper(&mut shell, "/refresh", &clock)?;
    assert!(shell.has_pending_refresh());
    assert!(shell.take_refresh_request().is_some());

    let _ = submit_helper(&mut shell, "/help", &clock)?;
    assert!(
        shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("/biome") && l.text.contains("/scheme"))
    );

    let settings_res = submit_helper(&mut shell, "open settings", &clock)?;
    assert!(settings_res.settings_open);
    assert!(shell.settings().is_open);

    // Re-open Helper modal for unknown-command & `/clear` checks.
    let reopened = shell.inject_batch(&batch(vec![key_tap("k", &["cmd", "shift"], 1)]), &clock)?;
    assert!(reopened.helper_modal_open);

    // 6. Unknown input produces truthful fallback and ZERO `Helper queued` lies.
    let _ = submit_helper(&mut shell, "frobnicate quantum flux", &clock)?;
    assert!(
        shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("Unknown command")),
        "unknown Helper input must produce a truthful unknown-command response"
    );
    let _ = submit_helper(&mut shell, "/doesnotexist", &clock)?;
    assert!(
        !shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("Helper queued")),
        "Helper must NEVER emit stub 'Helper queued' text"
    );

    // 7. `/clear` clears the transcript cleanly.
    let _ = submit_helper(&mut shell, "/clear", &clock)?;
    assert_eq!(shell.helper_lines().len(), 1);
    assert!(shell.helper_lines()[0].text.contains("cleared"));

    Ok(())
}

#[test]
fn ticket_188_helper_embedded_biomes_buddy_and_quick_chips() -> TestResult {
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let clock = ManualClock::new(20_000);
    let _ = shell.select_biome("ancient-temple");

    // Open Helper modal via Cmd+Shift+K.
    let opened = shell.inject_batch(&batch(vec![key_tap("k", &["cmd", "shift"], 1)]), &clock)?;
    assert!(opened.helper_modal_open);

    // Direct shorthand `/space`, `/biome ocean`, `/cyber`, and NL `change biome to temple`.
    for (cmd, expected) in [
        ("/space", "space"),
        ("/biome ocean", "deep-ocean"),
        ("/cyber", "cyber-arcade"),
        ("change biome to temple", "ancient-temple"),
        ("switch to ocean biome", "deep-ocean"),
    ] {
        let _ = shell.inject_batch(
            &batch(vec![
                InjectEvent::Text { text: cmd.into() },
                key_tap("Enter", &[], 1),
            ]),
            &clock,
        )?;
        assert_eq!(
            shell.active_biome_id(),
            expected,
            "Helper command '{cmd}' should select biome '{expected}'"
        );
    }

    // Buddy NL intent + quick-action chips (`/status`, `/tickets`, `/biome`, `/buddy`, `celebrate`, `coffee_sip`).
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "change buddy to neko".into(),
            },
            key_tap("Enter", &[], 1),
            click_target("helper_chip_status"),
            click_target("helper_chip_tickets"),
            click_target("helper_chip_biome"),
            click_target("helper_chip_buddy"),
            click_target("helper_chip_celebrate"),
            click_target("helper_chip_coffee_sip"),
        ]),
        &clock,
    )?;

    assert!(shell.right_panel().is_open);
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Tickets);
    assert!(
        !shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("Helper queued")),
        "Quick-action chips and Helper commands must never emit 'Helper queued'"
    );

    // `/buddy picker` opens Buddy Picker cleanly.
    let picker_res = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "/buddy picker".into(),
            },
            key_tap("Enter", &[], 1),
        ]),
        &clock,
    )?;
    assert!(picker_res.buddy_picker_open);
    Ok(())
}

#[test]
fn ticket_142_keyup_preserves_220ms_keycap_flash_and_releases_held_depress() -> TestResult {
    use owo_mux::left_rail::KeybarKeyId;

    let clock = ManualClock::new(310_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");

    // 1. Cmd+B tap sets 220ms pressed_key flash; immediate KeyUp must NOT cancel it prematurely.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "b".into(),
                modifiers: vec!["cmd".into()],
            },
            key_tap("b", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().pressed_key, Some(KeybarKeyId::CmdB));

    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyUp {
                key: "b".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 50 },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().pressed_key,
        Some(KeybarKeyId::CmdB),
        "KeyUp + 50ms must preserve the 220ms keycap flash"
    );

    let _ = shell.inject_batch(&batch(vec![InjectEvent::AdvanceMs { ms: 180 }]), &clock)?;
    assert_eq!(
        shell.left_rail().pressed_key,
        None,
        "keycap flash must expire cleanly past 220ms"
    );

    // 2. Double-tap key (Cmd+ArrowDown) preserves BOTH the 220ms flash and 300ms tap tick across KeyUp.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyDown {
                key: "ArrowDown".into(),
                modifiers: vec!["cmd".into()],
            },
            key_tap("ArrowDown", &["cmd"], 1),
            InjectEvent::KeyUp {
                key: "ArrowDown".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::AdvanceMs { ms: 50 },
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().pressed_key, Some(KeybarKeyId::CmdNav));
    assert_eq!(
        shell.left_rail().keycap_tap_state,
        Some((KeybarKeyId::CmdNav, 1))
    );

    // Past 220ms flash but inside 300ms double-tap window: flash expires, armed tick #1 stays lit!
    let _ = shell.inject_batch(&batch(vec![InjectEvent::AdvanceMs { ms: 180 }]), &clock)?;
    assert_eq!(shell.left_rail().pressed_key, None);
    assert_eq!(
        shell.left_rail().keycap_tap_state,
        Some((KeybarKeyId::CmdNav, 1))
    );

    // Past 300ms double-tap window: armed tick expires too.
    let _ = shell.inject_batch(&batch(vec![InjectEvent::AdvanceMs { ms: 100 }]), &clock)?;
    assert_eq!(shell.left_rail().keycap_tap_state, None);

    // 3. Held depress with no active flash timer still releases cleanly on KeyUp.
    shell.left_rail_mut().pressed_key = Some(KeybarKeyId::CmdR);
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyUp {
            key: "r".into(),
            modifiers: Vec::new(),
        }]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().pressed_key,
        None,
        "held depress without an active flash deadline must release cleanly on KeyUp"
    );
    Ok(())
}

#[test]
fn ticket_142_left_rail_right_click_session_folder_and_empty_rail_context_menus() -> TestResult {
    use owo_mux::left_rail::InlineEditTarget;
    use owo_mux::render_target::Z_POPOVER;

    let clock = ManualClock::new(320_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome("ancient-temple");

    let right_click_target = |tid: &str| InjectEvent::PointerClick {
        x: 0.0,
        y: 0.0,
        button: Some("right".into()),
        count: 1,
        target_id: Some(tid.to_owned()),
        meta: false,
    };

    // 1. Right-click on Session tile in Fun mode opens Z_POPOVER context menu with Session actions.
    let first_sid = shell
        .left_rail()
        .sessions()
        .first()
        .map(|s| s.id.clone())
        .ok_or("missing seeded session")?;
    let tile_id = format!("session_tile_{first_sid}");
    let _ = shell.inject_batch(&batch(vec![right_click_target(&tile_id)]), &clock)?;
    let (scene_s, rects_s) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let card = scene_s
        .quads
        .iter()
        .find(|q| q.id == "left_rail_context_menu")
        .ok_or("missing left_rail_context_menu quad after right-click on session")?;
    assert_eq!(card.z_layer, Z_POPOVER);
    assert!(rects_s.iter().any(|r| r.id == "ctx_menu_rename_session"));
    assert!(rects_s.iter().any(|r| r.id == "ctx_menu_customize_buddy"));
    assert!(rects_s.iter().any(|r| r.id == "ctx_menu_move_Remote"));
    assert!(rects_s.iter().any(|r| r.id == "ctx_menu_new_folder"));
    assert!(rects_s.iter().any(|r| r.id == "ctx_menu_close_session"));

    // Click Rename Session -> enters inline session rename and closes menu.
    let _ = shell.inject_batch(
        &batch(vec![click_target("ctx_menu_rename_session")]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().inline_edit().map(|e| &e.target),
        Some(&InlineEditTarget::Session {
            id: first_sid.clone(),
        })
    );
    let (after_rename_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        !after_rename_scene
            .quads
            .iter()
            .any(|q| q.id == "left_rail_context_menu"),
        "context menu must close after clicking Rename Session"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // Click Move to Remote -> moves session to Remote and closes menu.
    let _ = shell.inject_batch(
        &batch(vec![
            right_click_target(&tile_id),
            click_target("ctx_menu_move_Remote"),
        ]),
        &clock,
    )?;
    let moved_folder = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == first_sid)
        .map(|s| s.folder.clone());
    assert_eq!(moved_folder.as_deref(), Some("Remote"));

    // Click Customize Buddy in Fun mode -> opens buddy picker for that session and closes menu.
    let buddy_out = shell.inject_batch(
        &batch(vec![
            right_click_target(&tile_id),
            click_target("ctx_menu_customize_buddy"),
        ]),
        &clock,
    )?;
    assert!(buddy_out.buddy_picker_open);
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // In Boring mode, Customize Buddy MUST be omitted.
    let _ = shell.select_biome("slate-dark");
    let _ = shell.inject_batch(&batch(vec![right_click_target(&tile_id)]), &clock)?;
    let (_scene_b, rects_b) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(rects_b.iter().any(|r| r.id == "ctx_menu_rename_session"));
    assert!(
        !rects_b.iter().any(|r| r.id == "ctx_menu_customize_buddy"),
        "Customize Buddy must be omitted in Boring mode"
    );

    // Click Close Session -> closes session and dismisses menu.
    let count_before_close = shell.left_rail().sessions().len();
    let _ = shell.inject_batch(&batch(vec![click_target("ctx_menu_close_session")]), &clock)?;
    assert_eq!(shell.left_rail().sessions().len(), count_before_close - 1);
    assert!(
        !shell
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == first_sid)
    );

    // 2. Right-click on Folder header -> Collapse/Expand, New Session Here (uncollapses), Rename, Delete (safe ungroup).
    let _ = shell.select_biome("ancient-temple");
    let _ = shell.inject_batch(
        &batch(vec![right_click_target("folder_hdr_Remote")]),
        &clock,
    )?;
    let (_scene_f, rects_f) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        rects_f
            .iter()
            .any(|r| r.id == "ctx_menu_folder_new_session")
    );
    assert!(
        rects_f
            .iter()
            .any(|r| r.id == "ctx_menu_folder_toggle_collapse")
    );
    assert!(rects_f.iter().any(|r| r.id == "ctx_menu_folder_rename"));
    assert!(rects_f.iter().any(|r| r.id == "ctx_menu_new_folder"));
    assert!(rects_f.iter().any(|r| r.id == "ctx_menu_folder_delete"));

    // Collapse Remote via menu, then New Session Here must create inside Remote and uncollapse it.
    let _ = shell.inject_batch(
        &batch(vec![click_target("ctx_menu_folder_toggle_collapse")]),
        &clock,
    )?;
    assert!(
        shell
            .left_rail()
            .folders()
            .iter()
            .any(|f| f.name == "Remote" && f.collapsed)
    );

    let remote_before = shell
        .left_rail()
        .sessions()
        .iter()
        .filter(|s| s.folder == "Remote")
        .count();
    let _ = shell.inject_batch(
        &batch(vec![
            right_click_target("folder_hdr_Remote"),
            click_target("ctx_menu_folder_new_session"),
        ]),
        &clock,
    )?;
    assert!(
        shell
            .left_rail()
            .folders()
            .iter()
            .any(|f| f.name == "Remote" && !f.collapsed)
    );
    let remote_after = shell
        .left_rail()
        .sessions()
        .iter()
        .filter(|s| s.folder == "Remote")
        .count();
    assert_eq!(remote_after, remote_before + 1);

    // Rename Folder via menu enters inline folder rename.
    let _ = shell.inject_batch(
        &batch(vec![
            right_click_target("folder_hdr_Remote"),
            click_target("ctx_menu_folder_rename"),
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().inline_edit().map(|e| &e.target),
        Some(&InlineEditTarget::Folder {
            id: "Remote".into(),
            original_name: "Remote".into()
        })
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // Delete Folder via menu calls safe ungroup without killing any sessions.
    let total_sessions_before_del = shell.left_rail().sessions().len();
    let _ = shell.inject_batch(
        &batch(vec![
            right_click_target("folder_hdr_Remote"),
            click_target("ctx_menu_folder_delete"),
        ]),
        &clock,
    )?;
    assert!(
        !shell
            .left_rail()
            .folders()
            .iter()
            .any(|f| f.name == "Remote")
    );
    assert_eq!(
        shell.left_rail().sessions().len(),
        total_sessions_before_del,
        "Delete Folder must safe-ungroup without destroying sessions"
    );

    // 3. Right-click on empty Left Rail -> Empty Rail context menu + viewport clamp + click-outside & Esc dismiss.
    let (_s_base, base_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let rail_rect = base_rects
        .iter()
        .find(|r| r.id == "left_rail")
        .ok_or("missing left_rail rect")?;
    let empty_x = rail_rect.x + rail_rect.width - 6.0;
    let empty_y = rail_rect.y + rail_rect.height - 8.0;
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: empty_x,
            y: empty_y,
            button: Some("right".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        &clock,
    )?;
    let (scene_e, rects_e) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let empty_card = scene_e
        .quads
        .iter()
        .find(|q| q.id == "left_rail_context_menu")
        .ok_or("missing empty rail context menu")?;
    assert!(
        empty_card.x >= 0.0
            && empty_card.y >= 0.0
            && empty_card.x + empty_card.width <= 1_440.0
            && empty_card.y + empty_card.height <= 900.0,
        "context menu must clamp cleanly inside viewport bounds"
    );
    assert!(rects_e.iter().any(|r| r.id == "ctx_menu_new_agent"));
    assert!(rects_e.iter().any(|r| r.id == "ctx_menu_new_folder"));
    assert!(rects_e.iter().any(|r| r.id == "ctx_menu_studio_hw-lab"));

    // Click outside dismisses cleanly.
    assert!(shell.left_rail_context_menu_open());
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    assert!(!shell.left_rail_context_menu_open());
    let (scene_dismiss_click, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        !scene_dismiss_click
            .quads
            .iter()
            .any(|q| q.id == "left_rail_context_menu")
    );

    // Empty rail actions: New Agent spawns session, New Folder enters inline rename, Core studio opens session.
    let sessions_before_agent = shell.left_rail().sessions().len();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: empty_x,
                y: empty_y,
                button: Some("right".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            click_target("ctx_menu_new_agent"),
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().sessions().len(),
        sessions_before_agent + 1
    );
    assert!(!shell.left_rail_context_menu_open());

    let folders_before_new = shell.left_rail().folders().len();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: empty_x,
                y: empty_y,
                button: Some("right".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            click_target("ctx_menu_new_folder"),
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().folders().len(), folders_before_new + 1);
    assert!(matches!(
        shell.left_rail().inline_edit().map(|e| &e.target),
        Some(InlineEditTarget::Folder { .. })
    ));
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    let sessions_before_studio = shell.left_rail().sessions().len();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: empty_x,
                y: empty_y,
                button: Some("right".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            click_target("ctx_menu_studio_hw-lab"),
        ]),
        &clock,
    )?;
    assert!(shell.left_rail().sessions().len() >= sessions_before_studio);
    assert!(!shell.left_rail_context_menu_open());

    // Reopen empty rail menu and press Esc -> dismisses cleanly without arming hold-delete.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: empty_x,
                y: empty_y,
                button: Some("right".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            key_tap("Escape", &[], 1),
        ]),
        &clock,
    )?;
    assert!(!shell.left_rail_context_menu_open());
    let (scene_dismiss_esc, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        !scene_dismiss_esc
            .quads
            .iter()
            .any(|q| q.id == "left_rail_context_menu")
    );

    // 4. Optional-folders live workspace: Session context menu offers Ungroup Session when in a folder.
    let mut live_shell =
        BoringShell::with_v16_live_workspace(Some(PathBuf::from("/tmp")), Some("mbp".into()));
    let live_sid = live_shell.left_rail().active_session_id().to_owned();
    assert!(
        live_shell
            .left_rail_mut()
            .move_session_to_folder(&live_sid, "Work")
    );
    let _ = live_shell.inject_batch(
        &batch(vec![right_click_target(&format!(
            "session_tile_{live_sid}"
        ))]),
        &clock,
    )?;
    let (_live_scene, live_rects) = live_shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        live_rects
            .iter()
            .any(|r| r.id == "ctx_menu_ungroup_session")
    );
    let _ = live_shell.inject_batch(
        &batch(vec![click_target("ctx_menu_ungroup_session")]),
        &clock,
    )?;
    assert_eq!(
        live_shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == live_sid)
            .and_then(|s| s.folder_id()),
        None,
        "Ungroup Session must move session back to ungrouped list"
    );
    Ok(())
}

#[test]
fn ticket_149_per_biome_v16_frame_bevel_glows_and_border_width_all_10_biomes() -> TestResult {
    use std::collections::HashSet;

    use owo_mux::render_target::{ColorRgba, Rect, SceneQuad};

    let all_biomes = [
        "ancient-temple",
        "space",
        "christmas",
        "cozy-studio",
        "deep-ocean",
        "sakura-shrine",
        "cyber-arcade",
        "enchanted-forest",
        "fourth-of-july",
        "halloween",
    ];
    let rect = Rect::new(10.0, 10.0, 300.0, 200.0);
    let fill = ColorRgba::rgb(0x1f, 0x19, 0x15);
    let border = ColorRgba::rgb(0x63, 0x4d, 0x39);

    let temple = SceneQuad::v16_frame_for_biome("q", rect, fill, border, "ancient-temple", true);
    let arcade = SceneQuad::v16_frame_for_biome("q", rect, fill, border, "cyber-arcade", true);
    assert!((temple.border_width - 2.0).abs() < f64::EPSILON);
    assert!((arcade.border_width - 3.0).abs() < f64::EPSILON);
    assert_ne!(temple.bevel_top_left, arcade.bevel_top_left);
    assert_ne!(temple.bevel_bottom_right, arcade.bevel_bottom_right);
    assert_ne!(temple.soft_shadow_color, arcade.soft_shadow_color);
    // Cyber Arcade must carry cyan top-left & magenta bottom-right neon bevels + magenta glow.
    assert_eq!(
        arcade.bevel_top_left,
        Some(ColorRgba::rgba(34, 211, 238, 64))
    );
    assert_eq!(
        arcade.bevel_bottom_right,
        Some(ColorRgba::rgba(232, 121, 249, 46))
    );
    assert_eq!(
        arcade.soft_shadow_color,
        Some(ColorRgba::rgba(232, 121, 249, 54))
    );

    let mut distinct_signatures = HashSet::new();
    let rgba_key = |c: Option<ColorRgba>| c.map(|v| (v.r, v.g, v.b, v.a));
    for biome in all_biomes {
        let q = SceneQuad::v16_frame_for_biome(biome, rect, fill, border, biome, true);
        let expected_bw = if biome == "cyber-arcade" { 3.0 } else { 2.0 };
        assert!(
            (q.border_width - expected_bw).abs() < f64::EPSILON,
            "biome {biome} border_width mismatch"
        );
        assert!(q.outer_outline_color.is_some());
        assert!(q.bevel_top_left.is_some());
        assert!(q.bevel_bottom_right.is_some());
        assert!(q.soft_shadow_color.is_some());
        distinct_signatures.insert((
            rgba_key(q.outer_outline_color),
            rgba_key(q.bevel_top_left),
            rgba_key(q.bevel_bottom_right),
            rgba_key(q.soft_shadow_color),
        ));
    }
    assert_eq!(
        distinct_signatures.len(),
        10,
        "all 10 Fun biomes must produce distinct .v16-frame bevel/outline/glow chrome"
    );

    let boring = SceneQuad::v16_frame_for_biome("b", rect, fill, border, "cyber-arcade", false);
    assert!((boring.border_width - 1.0).abs() < f64::EPSILON);
    assert!(boring.outer_outline_color.is_none());
    assert!(boring.bevel_top_left.is_none());
    Ok(())
}

#[test]
fn ticket_149_pixel_scrollbar_6px_proportional_and_omitted_when_content_fits() -> TestResult {
    use owo_mux::render_target::{
        ColorRgba, PIXEL_SCROLLBAR_WIDTH, PixelScrollbarParams, Rect, RenderScene, Z_PANEL,
        push_pixel_scrollbar,
    };

    let bg = ColorRgba::rgb(0x14, 0x10, 0x0d);
    let border = ColorRgba::rgb(0x63, 0x4d, 0x39);
    let thumb = ColorRgba::rgb(0xa3, 0x7f, 0x59);
    let track_rect = Rect::new(270.0, 40.0, 6.0, 200.0);

    // Fits: omitted cleanly.
    let mut fit_scene = RenderScene::new(300, 300, 1.0, bg, "pixel-biome", ChromeStyle::Pixel);
    assert!(!push_pixel_scrollbar(
        &mut fit_scene,
        "demo_sb",
        PixelScrollbarParams {
            track_rect,
            total: 180.0,
            visible: 200.0,
            offset: 0.0,
            border,
            thumb,
            is_pixel: true,
            z_layer: Z_PANEL,
        },
    ));
    assert!(fit_scene.quads.is_empty());

    // Overflows: emits 6px track + proportional thumb (100px for 50% visible) at top, then bottom.
    let mut top_scene = RenderScene::new(300, 300, 1.0, bg, "pixel-biome", ChromeStyle::Pixel);
    assert!(push_pixel_scrollbar(
        &mut top_scene,
        "demo_sb",
        PixelScrollbarParams {
            track_rect,
            total: 400.0,
            visible: 200.0,
            offset: 0.0,
            border,
            thumb,
            is_pixel: true,
            z_layer: Z_PANEL,
        },
    ));
    let track = top_scene
        .quads
        .iter()
        .find(|q| q.id == "demo_sb_track")
        .ok_or("missing demo_sb_track")?;
    let thumb_q = top_scene
        .quads
        .iter()
        .find(|q| q.id == "demo_sb_thumb")
        .ok_or("missing demo_sb_thumb")?;
    assert!((track.width - PIXEL_SCROLLBAR_WIDTH).abs() < f64::EPSILON);
    assert!((thumb_q.width - PIXEL_SCROLLBAR_WIDTH).abs() < f64::EPSILON);
    assert!((thumb_q.height - 100.0).abs() < f64::EPSILON);
    assert!((thumb_q.y - track.y).abs() < f64::EPSILON);
    assert!((thumb_q.corner_radius - 0.0).abs() < f64::EPSILON);
    assert!(thumb_q.bevel_top_left.is_some());

    // Extreme overflow clamps thumb to minimum 24px height and places thumb at bottom when at max offset.
    let mut bot_scene = RenderScene::new(300, 300, 1.0, bg, "clean-studio", ChromeStyle::Minimal);
    assert!(push_pixel_scrollbar(
        &mut bot_scene,
        "demo_sb",
        PixelScrollbarParams {
            track_rect,
            total: 10_000.0,
            visible: 200.0,
            offset: 9_800.0,
            border,
            thumb,
            is_pixel: false,
            z_layer: Z_PANEL,
        },
    ));
    let bot_thumb = bot_scene
        .quads
        .iter()
        .find(|q| q.id == "demo_sb_thumb")
        .ok_or("missing bot demo_sb_thumb")?;
    assert!((bot_thumb.height - 24.0).abs() < f64::EPSILON);
    assert!(((bot_thumb.y + bot_thumb.height) - (track_rect.y + track_rect.height)).abs() < 1e-6);
    assert!((bot_thumb.corner_radius - 3.0).abs() < f64::EPSILON);
    Ok(())
}

#[test]
fn ticket_149_six_state_semantic_lamps_distinct_buffers_and_reduce_motion() -> TestResult {
    use std::collections::HashSet;

    use owo_mux::left_rail::{LeftRailRenderOptions, LeftRailState, SessionStatus};
    use owo_mux::px_icon::{StatusPipKind, status_pip_sprite};
    use owo_mux::render_target::{ColorRgba, Rect, RenderScene, Z_PANEL};
    use owo_mux::right_panel::{RightPanelState, RightPanelTab, TicketEntry};

    let fg = ColorRgba::rgb(0x4a, 0xde, 0x80);
    let rect = Rect::new(0.0, 0.0, 8.0, 8.0);
    for biome in [
        "ancient-temple",
        "cyber-arcade",
        "deep-ocean",
        "sakura-shrine",
        "fourth-of-july",
        "halloween",
        "boring",
    ] {
        let mut buffers = HashSet::new();
        for kind in StatusPipKind::SEMANTIC_SIX {
            let spr = status_pip_sprite("pip", biome, kind, rect, fg, Z_PANEL);
            assert_eq!((spr.tex_w, spr.tex_h), (8, 8));
            assert_eq!(spr.rgba_pixels.len(), 8 * 8 * 4);
            buffers.insert(spr.rgba_pixels.as_ref().clone());
        }
        assert_eq!(
            buffers.len(),
            6,
            "biome '{biome}' must render 6 distinct 8x8 lamp buffers for SEMANTIC_SIX"
        );
    }

    // Sleeping must dim alpha to ~62% (158/255).
    let sleep_spr = status_pip_sprite("s", "boring", StatusPipKind::Sleeping, rect, fg, Z_PANEL);
    let max_sleep_alpha = sleep_spr
        .rgba_pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3])
        .max()
        .unwrap_or(0);
    assert_eq!(max_sleep_alpha, 158);

    // Left Rail maps all 6 semantic states and reduce_motion freezes Thinking/Warn deterministically.
    let reg = common::registry_with_shipped_biomes();
    let theme = reg.resolve("slate-dark");
    let mut rail = LeftRailState::with_v16_demo_sessions();
    let mut sessions = rail.sessions().to_vec();
    let statuses = [
        SessionStatus::Running,
        SessionStatus::Thinking,
        SessionStatus::Happy,
        SessionStatus::NeedsAttention,
        SessionStatus::Sleeping,
        SessionStatus::Error,
    ];
    while sessions.len() < statuses.len() {
        let mut extra = sessions[0].clone();
        extra.id = format!("lamp-{}", sessions.len());
        extra.name = format!("lamp-{}", sessions.len());
        sessions.push(extra);
    }
    for (s, st) in sessions.iter_mut().zip(statuses.iter().copied()) {
        s.status = st;
        s.disconnected = false;
    }
    rail.replace_sessions(rail.folders().to_vec(), sessions, None);
    assert!(rail.has_blinking_pip());

    let render_rail = |now_ms: u64, reduce: bool| {
        let mut sc = RenderScene::new(
            320,
            900,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        rail.append_v16_left_rail_scene(
            Rect::new(10.0, 10.0, 288.0, 880.0),
            &theme,
            LeftRailRenderOptions::new(true).with_clock(now_ms, reduce),
            &mut sc,
            &mut hits,
        );
        sc
    };
    let reduced_a = render_rail(0, true);
    let reduced_b = render_rail(450, true);
    assert_eq!(
        reduced_a.sprites, reduced_b.sprites,
        "reduce_motion must keep static deterministic lamps across timestamps"
    );

    // Right Panel maps all 6 semantic ticket states cleanly.
    let mut panel = RightPanelState::default();
    panel.is_open = true;
    panel.active_tab = RightPanelTab::Tickets;
    panel.reduce_motion = true;
    panel.tickets = vec![
        TicketEntry {
            id: "#1".into(),
            title: "ok".into(),
            status: "done".into(),
            repo: "owo".into(),
            body: String::new(),
            labels: Vec::new(),
            url: None,
        },
        TicketEntry {
            id: "#2".into(),
            title: "thinking".into(),
            status: "thinking".into(),
            repo: "owo".into(),
            body: String::new(),
            labels: Vec::new(),
            url: None,
        },
        TicketEntry {
            id: "#3".into(),
            title: "happy".into(),
            status: "happy".into(),
            repo: "owo".into(),
            body: String::new(),
            labels: Vec::new(),
            url: None,
        },
        TicketEntry {
            id: "#4".into(),
            title: "warn".into(),
            status: "in_progress".into(),
            repo: "owo".into(),
            body: String::new(),
            labels: Vec::new(),
            url: None,
        },
        TicketEntry {
            id: "#5".into(),
            title: "sleep".into(),
            status: "sleeping".into(),
            repo: "owo".into(),
            body: String::new(),
            labels: Vec::new(),
            url: None,
        },
        TicketEntry {
            id: "#6".into(),
            title: "err".into(),
            status: "error".into(),
            repo: "owo".into(),
            body: String::new(),
            labels: Vec::new(),
            url: None,
        },
    ];
    assert!(panel.has_blinking_pip());
    let mut rp_scene = RenderScene::new(
        340,
        800,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    panel.append_right_panel_scene(
        0.0,
        0.0,
        316.0,
        760.0,
        &theme,
        &mut rp_scene,
        &mut Vec::new(),
    );
    for n in 1..=6 {
        assert!(
            rp_scene
                .quads
                .iter()
                .any(|q| q.id == format!("right_ticket_{n}_pip")),
            "missing right_ticket_{n}_pip"
        );
    }
    Ok(())
}

#[test]
fn ticket_149_all_seven_modals_render_8px_shadows_in_fun_and_clean_boring_shadows() -> TestResult {
    let clock = ManualClock::new(1_000);

    let assert_modal_shadow =
        |shell: &mut BoringShell, modal_id: &str, expect_fun: bool| -> TestResult {
            let (scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
            let modal = scene
                .quads
                .iter()
                .find(|q| q.id == modal_id)
                .ok_or_else(|| format!("missing modal quad '{modal_id}'"))?;
            if expect_fun {
                assert!(
                    (modal.shadow_dx - 8.0).abs() < f64::EPSILON
                        && (modal.shadow_dy - 8.0).abs() < f64::EPSILON,
                    "Fun modal '{modal_id}' must have 8px shadow, got ({}, {})",
                    modal.shadow_dx,
                    modal.shadow_dy
                );
                assert!((modal.border_width - 3.0).abs() < f64::EPSILON);
            } else {
                assert!(
                    (modal.shadow_dx - 0.0).abs() < f64::EPSILON
                        && (modal.shadow_dy - 4.0).abs() < f64::EPSILON,
                    "Boring modal '{modal_id}' must use clean elevated shadow, got ({}, {})",
                    modal.shadow_dx,
                    modal.shadow_dy
                );
            }
            Ok(())
        };

    let mut fun_shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut fun_shell);
    let _ = fun_shell.select_biome("ancient-temple");

    // 1. command_palette
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 1)]), &clock)?;
    assert_modal_shadow(&mut fun_shell, "command_palette", true)?;
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 2. helper_modal (Cmd+Shift+K)
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("k", &["cmd", "shift"], 1)]), &clock)?;
    assert_modal_shadow(&mut fun_shell, "helper_modal", true)?;
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 3. session_picker (double-tap Cmd+N)
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("n", &["cmd"], 2)]), &clock)?;
    assert_modal_shadow(&mut fun_shell, "session_picker", true)?;
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 4. buddy_picker (Fun-only)
    let _ = fun_shell.inject_batch(&batch(vec![click_target("habitat_buddy")]), &clock)?;
    assert_modal_shadow(&mut fun_shell, "buddy_picker", true)?;
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 5. settings_view
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert_modal_shadow(&mut fun_shell, "settings_view", true)?;
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 6. monitor_modal
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("m", &["cmd"], 1)]), &clock)?;
    assert_modal_shadow(&mut fun_shell, "monitor_modal", true)?;
    let _ = fun_shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 7. ticket_detail_modal
    fun_shell.right_panel_mut().is_open = true;
    fun_shell.right_panel_mut().open_ticket(0);
    assert_modal_shadow(&mut fun_shell, "ticket_detail_modal", true)?;

    // Verify Boring mode preserves clean elevated shadow on settings_view.
    let mut boring_shell = BoringShell::with_v16_demo_workspace();
    let _ = boring_shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert_modal_shadow(&mut boring_shell, "settings_view", false)?;
    Ok(())
}

#[test]
fn ticket_149_settings_and_terminal_6px_scrollbars_on_overflow_and_omitted_when_fit() -> TestResult
{
    use owo_mux::render_target::{PIXEL_SCROLLBAR_WIDTH, Rect, RenderScene};
    use owo_mux::settings_view::SettingsViewState;
    use owo_mux::terminal_workspace::TerminalSession;

    let reg = common::registry_with_shipped_biomes();
    let theme = reg.resolve("slate-dark");

    // 1. Settings View: filtered to 1 item fits (no scrollbar); full category overflows (6px scrollbar).
    let mut settings = SettingsViewState::with_core_defaults();
    settings.is_open = true;
    settings.set_search_query("display.biome");
    let mut fit_scene = RenderScene::new(
        1_200,
        900,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    settings.append_settings_modal_scene(1_200.0, 900.0, &theme, &mut fit_scene, &mut Vec::new());
    assert!(
        !fit_scene
            .quads
            .iter()
            .any(|q| q.id == "settings_scrollbar_track"),
        "non-overflowing settings modal must omit scrollbar"
    );

    settings.set_search_query("");
    let mut overflow_scene = RenderScene::new(
        1_200,
        900,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    settings.append_settings_modal_scene(
        1_200.0,
        900.0,
        &theme,
        &mut overflow_scene,
        &mut Vec::new(),
    );
    let s_track = overflow_scene
        .quads
        .iter()
        .find(|q| q.id == "settings_scrollbar_track")
        .ok_or("missing settings_scrollbar_track on overflow")?;
    let s_thumb = overflow_scene
        .quads
        .iter()
        .find(|q| q.id == "settings_scrollbar_thumb")
        .ok_or("missing settings_scrollbar_thumb on overflow")?;
    assert!((s_track.width - PIXEL_SCROLLBAR_WIDTH).abs() < f64::EPSILON);
    assert!((s_thumb.width - PIXEL_SCROLLBAR_WIDTH).abs() < f64::EPSILON);

    // 2. Terminal Pane: empty scrollback omits scrollbar; > viewport rows emits 6px scrollbar.
    let mut term = TerminalSession::new_empty("term-sb", 80, 12)?;
    let pane_rect = Rect::new(300.0, 52.0, 760.0, 500.0);
    let mut empty_term_scene = RenderScene::new(
        1_440,
        900,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    term.append_terminal_scene_with_options(
        pane_rect,
        &theme,
        owo_mux::terminal_workspace::TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        &mut empty_term_scene,
        &mut Vec::new(),
    );
    assert!(
        !empty_term_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_scrollbar_track"),
        "terminal with zero scrollback must omit scrollbar"
    );

    let mut output = String::new();
    for line in 0..80 {
        output.push_str(&format!("line {line}\r\n"));
    }
    term.feed_bytes(output.as_bytes());
    let mut full_term_scene = RenderScene::new(
        1_440,
        900,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    term.append_terminal_scene_with_options(
        pane_rect,
        &theme,
        owo_mux::terminal_workspace::TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        &mut full_term_scene,
        &mut Vec::new(),
    );
    let t_track = full_term_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_scrollbar_track")
        .ok_or("missing terminal_scrollbar_track when scrollback overflows")?;
    let t_thumb_bottom = full_term_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_scrollbar_thumb")
        .ok_or("missing terminal_scrollbar_thumb")?;
    assert!((t_track.width - PIXEL_SCROLLBAR_WIDTH).abs() < f64::EPSILON);
    assert!((t_thumb_bottom.width - PIXEL_SCROLLBAR_WIDTH).abs() < f64::EPSILON);

    // Scrolling up moves the thumb higher toward track top.
    term.with_vt_mut(|vt| vt.scroll_lines(40));
    let mut scrolled_term_scene = RenderScene::new(
        1_440,
        900,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    term.append_terminal_scene_with_options(
        pane_rect,
        &theme,
        owo_mux::terminal_workspace::TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        &mut scrolled_term_scene,
        &mut Vec::new(),
    );
    let t_thumb_up = scrolled_term_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_scrollbar_thumb")
        .ok_or("missing scrolled terminal_scrollbar_thumb")?;
    assert!(
        t_thumb_up.y < t_thumb_bottom.y,
        "scrolling terminal up must shift scrollbar thumb upward"
    );
    Ok(())
}

#[test]
fn ticket_149_pose_synced_hat_bob_and_sprite_shading_in_habitat_and_buddy_picker() -> TestResult {
    use owo_mux::atlas_cache::{BuddyBadge, BuddyPose, BuddyStyle};
    use owo_mux::px_icon::{BuddyAccessory, BuddyHat};
    use owo_mux::render_target::{ColorRgba, Rect, RenderScene, Z_PANEL};

    let catalog = common::catalog_with_shipped_buddies();
    let rect = Rect::new(40.0, 40.0, 40.0, 40.0);

    // 1. Unit verification of push_buddy_composite: pose-synced hat/acc (dx, dy) + 2px shadow + rim glow.
    let mut waving_ys = Vec::new();
    for col in 0..4u32 {
        let mut sc = RenderScene::new(
            120,
            120,
            1.0,
            ColorRgba::rgb(11, 6, 20),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        catalog.push_buddy_composite(
            &mut sc,
            "b",
            "pincer",
            (BuddyPose::Waving, col),
            rect,
            BuddyStyle {
                flip_x: false,
                hat: BuddyHat::Crown,
                accessory: BuddyAccessory::Scarf,
                badge: BuddyBadge::None,
                biome_id: "cyber-arcade",
                z_layer: Z_PANEL,
            },
        );
        let shadow = sc
            .sprites
            .iter()
            .find(|s| s.id == "b_shadow")
            .ok_or("missing b_shadow")?;
        assert!((shadow.y - (rect.y + 2.0)).abs() < f64::EPSILON);
        assert!(sc.glows.iter().any(|g| g.id == "b_rim_glow"));
        let hat = sc
            .sprites
            .iter()
            .find(|s| s.id == "b_hat")
            .ok_or("missing b_hat")?;
        let acc = sc
            .sprites
            .iter()
            .find(|s| s.id == "b_acc")
            .ok_or("missing b_acc")?;
        assert!((hat.y - acc.y).abs() < f64::EPSILON);
        waving_ys.push(hat.y);
    }
    assert!(
        waving_ys[2] < waving_ys[1] && waving_ys[1] < waving_ys[0],
        "Waving hat must bob upward across cols 0 -> 1 -> 2, got {waving_ys:?}"
    );

    // Alarmed shifts hat horizontally and mirrors sign when flip_x = true.
    let mut alarm_l = RenderScene::new(
        120,
        120,
        1.0,
        ColorRgba::rgb(0, 0, 0),
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    catalog.push_buddy_composite(
        &mut alarm_l,
        "a",
        "neko",
        (BuddyPose::Alarmed, 0),
        rect,
        BuddyStyle {
            flip_x: false,
            hat: BuddyHat::Wizard,
            accessory: BuddyAccessory::None,
            badge: BuddyBadge::None,
            biome_id: "ancient-temple",
            z_layer: Z_PANEL,
        },
    );
    let mut alarm_r = RenderScene::new(
        120,
        120,
        1.0,
        ColorRgba::rgb(0, 0, 0),
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    catalog.push_buddy_composite(
        &mut alarm_r,
        "a",
        "neko",
        (BuddyPose::Alarmed, 1),
        rect,
        BuddyStyle {
            flip_x: false,
            hat: BuddyHat::Wizard,
            accessory: BuddyAccessory::None,
            badge: BuddyBadge::None,
            biome_id: "ancient-temple",
            z_layer: Z_PANEL,
        },
    );
    let hat_l = alarm_l
        .sprites
        .iter()
        .find(|s| s.id == "a_hat")
        .ok_or("missing a_hat L")?;
    let hat_r = alarm_r
        .sprites
        .iter()
        .find(|s| s.id == "a_hat")
        .ok_or("missing a_hat R")?;
    assert!(hat_l.x < rect.x && hat_r.x > rect.x);

    // 2. Live shell integration: BOTH Habitat AND Buddy Picker hat bob cleanly across timestamps!
    let clock = ManualClock::new(1_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome("ancient-temple");
    let _ = shell.select_biome("cyber-arcade");
    shell.left_rail_mut().habitat_mut().hat = BuddyHat::Crown;
    shell.left_rail_mut().habitat_mut().accessory = BuddyAccessory::Scarf;

    // Cyber Arcade primary chrome must use 3px border.
    let (base_scene, _) = shell.build_scene(1_440, 900, 1.0, 0)?;
    let rail_quad = base_scene
        .quads
        .iter()
        .find(|q| q.id == "left_rail")
        .ok_or("missing left_rail")?;
    assert!((rail_quad.border_width - 3.0).abs() < f64::EPSILON);

    // Habitat hat bobs across animation frames (direct Left Rail path).
    let mut hab_hat_ys = Vec::new();
    for step in 0..8u64 {
        let (sc, _) = shell.build_scene(1_440, 900, 1.0, step * 125)?;
        let hat = sc
            .sprites
            .iter()
            .find(|s| s.id == "habitat_buddy_sprite_hat")
            .ok_or("missing habitat_buddy_sprite_hat")?;
        assert!(
            sc.sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_shadow")
        );
        assert!(
            sc.glows
                .iter()
                .any(|g| g.id == "habitat_buddy_sprite_rim_glow")
        );
        hab_hat_ys.push(hat.y);
    }
    let hab_min = hab_hat_ys.iter().copied().fold(f64::INFINITY, f64::min);
    let hab_max = hab_hat_ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    assert!(
        (hab_max - hab_min) >= 1.5,
        "Habitat buddy hat must bob with animation, got ys={hab_hat_ys:?}"
    );

    // Ambient HabitatStrip SlotBridge override path must ALSO bob hat & preserve shadow/rim glow.
    struct AmbientBuddyBridge;
    impl owo_mux::render_target::MuxSlotBridge for AmbientBuddyBridge {
        fn slot_id(&self) -> &str {
            "habitat_strip"
        }
        fn sync_frame(
            &mut self,
            _now_ms: u64,
            habitat_active: bool,
        ) -> Result<
            Option<owo_mux::render_target::SlotDescriptor>,
            owo_mux::render_target::RenderError,
        > {
            if !habitat_active {
                return Ok(None);
            }
            Ok(Some(owo_mux::render_target::SlotDescriptor {
                slot_id: "habitat_strip".into(),
                bounds: owo_ctl::LayoutRect {
                    id: "habitat_strip".into(),
                    x: 12.0,
                    y: 52.0,
                    width: 288.0,
                    height: 92.0,
                    kind: Some("slot".into()),
                    extra: serde_json::Map::new(),
                },
                pack_rev: 1,
                chrome_style: ChromeStyle::Pixel,
                frame_seq: 1,
                quads: Vec::new(),
                sprites: vec![
                    owo_mux::render_target::SceneSprite::new(
                        "buddy_ambient_sprite",
                        Rect::new(20.0, 60.0, 40.0, 40.0),
                        1,
                        1,
                        std::sync::Arc::new(vec![255, 255, 255, 255]),
                    )
                    .with_z_layer(owo_mux::render_target::Z_CHROME_ORNAMENT),
                ],
            }))
        }
    }
    shell.register_slot_bridge(
        owo_mux::shell::MuxSlotId::HabitatStrip,
        Box::new(AmbientBuddyBridge),
    );
    let mut amb_hat_ys = Vec::new();
    for step in 0..8u64 {
        let (sc, _) = shell.build_scene(1_440, 900, 1.0, step * 125)?;
        let hat = sc
            .sprites
            .iter()
            .find(|s| s.id == "habitat_buddy_sprite_hat")
            .ok_or("missing ambient habitat_buddy_sprite_hat")?;
        assert!(sc.sprites.iter().any(|s| s.id == "buddy_ambient_sprite"));
        assert!(
            sc.sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_shadow")
        );
        assert!(
            sc.glows
                .iter()
                .any(|g| g.id == "habitat_buddy_sprite_rim_glow")
        );
        amb_hat_ys.push(hat.y);
    }
    assert_eq!(
        amb_hat_ys, hab_hat_ys,
        "Ambient HabitatStrip slot hat bob must match direct habitat bob"
    );

    // Open Buddy Picker modal -> Spotlight preview hat AND accessory MUST bob in lockstep!
    let _ = shell.inject_batch(&batch(vec![click_target("habitat_buddy")]), &clock)?;
    assert!(shell.buddy_picker_open());

    let mut picker_hat_ys = Vec::new();
    let mut picker_acc_ys = Vec::new();
    for step in 0..8u64 {
        let (sc, _) = shell.build_scene(1_440, 900, 1.0, step * 125)?;
        let hat = sc
            .sprites
            .iter()
            .find(|s| s.id == "buddy_picker_spotlight_sprite_hat")
            .ok_or("missing buddy_picker_spotlight_sprite_hat")?;
        let acc = sc
            .sprites
            .iter()
            .find(|s| s.id == "buddy_picker_spotlight_sprite_acc")
            .ok_or("missing buddy_picker_spotlight_sprite_acc")?;
        assert!(
            sc.sprites
                .iter()
                .any(|s| s.id == "buddy_picker_spotlight_sprite_shadow")
        );
        assert!(
            sc.glows
                .iter()
                .any(|g| g.id == "buddy_picker_spotlight_sprite_rim_glow")
        );
        picker_hat_ys.push(hat.y);
        picker_acc_ys.push(acc.y);
    }
    let p_min = picker_hat_ys.iter().copied().fold(f64::INFINITY, f64::min);
    let p_max = picker_hat_ys
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        (p_max - p_min) >= 4.0,
        "Buddy Picker spotlight hat must bob across Waving frames, got ys={picker_hat_ys:?}"
    );
    assert_eq!(
        picker_hat_ys, picker_acc_ys,
        "Buddy Picker spotlight hat and accessory must bob in lockstep"
    );

    // Reduce motion freezes Buddy Picker spotlight hat deterministically.
    shell.set_reduce_motion(true, 0);
    let (rm0, _) = shell.build_scene(1_440, 900, 1.0, 0)?;
    let (rm1, _) = shell.build_scene(1_440, 900, 1.0, 250)?;
    let rm_hat0 = rm0
        .sprites
        .iter()
        .find(|s| s.id == "buddy_picker_spotlight_sprite_hat")
        .ok_or("missing rm_hat0")?;
    let rm_hat1 = rm1
        .sprites
        .iter()
        .find(|s| s.id == "buddy_picker_spotlight_sprite_hat")
        .ok_or("missing rm_hat1")?;
    assert!((rm_hat0.y - rm_hat1.y).abs() < f64::EPSILON);

    // Boring mode keeps 0 Fun buddy sprites and 0 Fun glows.
    let _ = shell.select_biome("slate-dark");
    let (boring_scene, _) = shell.build_scene(1_440, 900, 1.0, 0)?;
    assert!(
        boring_scene.glows.is_empty(),
        "Boring mode must emit 0 glows, got {}",
        boring_scene.glows.len()
    );
    assert!(
        !boring_scene
            .sprites
            .iter()
            .any(|s| s.id.contains("buddy") || s.id.ends_with("_shadow")),
        "Boring mode must emit 0 Fun buddy/shadow sprites"
    );
    Ok(())
}

#[test]
fn ticket_148_buddy_hat_none_gear_roaming_and_prop_fsm_end_to_end() -> TestResult {
    let clock = ManualClock::new(148_000);
    let target = SceneRasterTarget::new()?;
    let mut rt = MuxRuntime::new_demo(clock.clone(), target, MockAudioBackend::new())?;
    common::load_shipped_packs_into_shell(rt.shell_mut());

    // 1. BuddyHat::Auto respects mux.buddy_gear in both habitat and Buddy Picker spotlight;
    //    BuddyHat::None NEVER renders a hat in christmas or deep-ocean.
    for biome in ["christmas", "deep-ocean"] {
        let _ = rt.apply_config_map(
            json!({
                "display.biome": biome,
                "mux.buddy_gear": true
            })
            .as_object()
            .ok_or("cfg obj")?,
        )?;
        rt.shell_mut().left_rail_mut().habitat_mut().hat = BuddyHat::Auto;
        let (sc_auto_on, _) = rt.build_scene(1_440, 900, 1.0)?;
        assert!(
            sc_auto_on
                .sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_hat"),
            "{biome} with Auto + mux.buddy_gear=true must render habitat hat"
        );

        // Open Buddy Picker -> spotlight also renders hat under Auto + gear=true.
        let _ = rt.inject_in_viewport(&batch(vec![click_target("habitat_buddy")]), 1_440, 900)?;
        let (sc_pick_on, _) = rt.build_scene(1_440, 900, 1.0)?;
        assert!(
            sc_pick_on
                .sprites
                .iter()
                .any(|s| s.id == "buddy_picker_spotlight_sprite_hat"),
            "{biome} spotlight with Auto + mux.buddy_gear=true must render hat"
        );

        // Explicit BuddyHat::None removes hat in BOTH habitat and spotlight.
        let _ = rt.inject_in_viewport(&batch(vec![click_target("buddy_tab_hat")]), 1_440, 900)?;
        let _ = rt.inject_in_viewport(&batch(vec![click_target("buddy_hat_none")]), 1_440, 900)?;
        let (sc_none, _) = rt.build_scene(1_440, 900, 1.0)?;
        assert!(
            !sc_none
                .sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_hat"),
            "{biome} habitat must render zero hat when BuddyHat::None is selected"
        );
        assert!(
            !sc_none
                .sprites
                .iter()
                .any(|s| s.id == "buddy_picker_spotlight_sprite_hat"),
            "{biome} spotlight must render zero hat when BuddyHat::None is selected"
        );

        // Auto + mux.buddy_gear=false suppresses biome auto-hat in BOTH habitat and spotlight.
        let _ = rt.inject_in_viewport(&batch(vec![click_target("buddy_hat_auto")]), 1_440, 900)?;
        let _ = rt.apply_config_map(
            json!({ "mux.buddy_gear": false })
                .as_object()
                .ok_or("gear false obj")?,
        )?;
        let (sc_gear_off, _) = rt.build_scene(1_440, 900, 1.0)?;
        assert!(
            !sc_gear_off
                .sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_hat"),
            "{biome} habitat with Auto + mux.buddy_gear=false must render zero hat"
        );
        assert!(
            !sc_gear_off
                .sprites
                .iter()
                .any(|s| s.id == "buddy_picker_spotlight_sprite_hat"),
            "{biome} spotlight with Auto + mux.buddy_gear=false must render zero hat"
        );
        let _ = rt.inject_in_viewport(&batch(vec![key_tap("Escape", &[], 1)]), 1_440, 900)?;
    }

    // 2. Prop click walks to prop, sets quip, queues BuddyShellAction::PropEvent, and projects
    //    active glow into biome_art; incoming buddy.ambient.prop_states projects FSM state too.
    let _ = rt.apply_config_map(
        json!({
            "display.biome": "ancient-temple",
            "buddy.roaming": false
        })
        .as_object()
        .ok_or("temple cfg")?,
    )?;
    let _ = rt.inject_in_viewport(&batch(vec![click_target("habitat_prop_left")]), 1_440, 900)?;
    let queued = rt.shell_mut().take_buddy_actions();
    assert_eq!(
        queued,
        vec![owo_mux::shell::BuddyShellAction::PropEvent {
            prop_id: "temple-brazier".to_owned(),
            event: "tap".to_owned(),
        }]
    );
    let (sc_prop_on, _) = rt.build_scene(1_440, 900, 1.0)?;
    assert!(
        sc_prop_on
            .glows
            .iter()
            .any(|g| g.id == "hab_prop_left_glow"),
        "active left prop must project hab_prop_left_glow into biome_art scene"
    );

    // Incoming buddy.ambient.prop_states returning to smoldering clears the active glow.
    let cooling = json!({
        "active_buddy_id": "pincer",
        "pack_rev": 2,
        "prop_states": [{
            "prop_id": "temple-brazier",
            "state": "smoldering",
            "animation": "smolder",
            "quip": "warm sandstone embers...",
            "transitions": 2
        }]
    });
    rt.apply_state_delta(Some("buddy"), "buddy.ambient", false, cooling.as_object());
    assert_eq!(rt.bridge().active_buddy_id(), "pincer");
    let (sc_prop_off, _) = rt.build_scene(1_440, 900, 1.0)?;
    assert!(
        !sc_prop_off
            .glows
            .iter()
            .any(|g| g.id == "hab_prop_left_glow"),
        "smoldering prop_states projection must clear hab_prop_left_glow"
    );

    Ok(())
}

#[test]
fn ticket_209_session_picker_name_uses_unified_text_editor_cursor_selection_and_click() -> TestResult
{
    let clock = ManualClock::new(320_000);
    let mut shell = BoringShell::with_v16_live_workspace(
        Some(PathBuf::from("/tmp/demo-ws")),
        Some("macbook".to_owned()),
    );

    // Open New Session Picker via Cmd+P.
    let open = shell.inject_batch(&batch(vec![key_tap("p", &["cmd"], 1)]), &clock)?;
    assert!(open.session_picker_open);
    assert_eq!(shell.session_picker_name_draft(), "");

    // Type initial name and verify caret renders at end.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Text {
            text: "alpha beta".into(),
        }]),
        &clock,
    )?;
    assert_eq!(shell.session_picker_name_draft(), "alpha beta");
    let (sc_end, hits_end) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let name_box = find_rect(&hits_end, "session_picker_name_input")
        .ok_or("missing session_picker_name_input hit rect")?;
    let caret_end_x = sc_end
        .quads
        .iter()
        .find(|q| q.id == "session_picker_name_txt_caret")
        .ok_or("missing session picker name caret at end")?
        .x;

    // Move left 2 chars, verify caret moves left, insert mid-string, and backspace + forward delete.
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("ArrowLeft", &[], 1),
            key_tap("ArrowLeft", &[], 1),
        ]),
        &clock,
    )?;
    let (sc_mid, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let caret_mid_x = sc_mid
        .quads
        .iter()
        .find(|q| q.id == "session_picker_name_txt_caret")
        .ok_or("missing session picker name caret mid-string")?
        .x;
    assert!(
        caret_mid_x < caret_end_x,
        "ArrowLeft must move Session Picker name caret left"
    );

    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text { text: "X".into() },
            key_tap("Backspace", &[], 1),
            key_tap("Delete", &[], 1),
            InjectEvent::Text { text: "T".into() },
        ]),
        &clock,
    )?;
    assert_eq!(shell.session_picker_name_draft(), "alpha beTa");

    // Home jumps to byte 0, inserts prefix; End jumps to end, inserts suffix.
    let _ = shell.inject_batch(&batch(vec![key_tap("Home", &[], 1)]), &clock)?;
    let (sc_home, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let caret_home_x = sc_home
        .quads
        .iter()
        .find(|q| q.id == "session_picker_name_txt_caret")
        .ok_or("missing session picker name caret at home")?
        .x;
    assert!(
        caret_home_x < caret_mid_x,
        "Home must move Session Picker name caret to start"
    );
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text { text: "go-".into() },
            key_tap("End", &[], 1),
            InjectEvent::Text { text: " ok".into() },
        ]),
        &clock,
    )?;
    assert_eq!(shell.session_picker_name_draft(), "go-alpha beTa ok");

    // Option+Left jumps left one word ("ok"), Shift+Right selects "ok" and renders selection quad.
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("ArrowLeft", &["alt"], 1),
            key_tap("ArrowRight", &["shift"], 1),
            key_tap("ArrowRight", &["shift"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("ok"));
    let (sc_sel, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        sc_sel
            .quads
            .iter()
            .any(|q| q.id == "session_picker_name_txt_sel_0"),
        "Shift+Select must render selection highlight in Session Picker name box"
    );

    // Cmd+A, cut, paste (with trailing newline stripped to single line).
    let _ = shell.inject_batch(&batch(vec![key_tap("a", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.copy_selection().as_deref(), Some("go-alpha beTa ok"));
    assert_eq!(shell.cut_selection().as_deref(), Some("go-alpha beTa ok"));
    assert_eq!(shell.session_picker_name_draft(), "");
    let _ = shell.paste_clipboard("api-prod\n")?;
    assert_eq!(shell.session_picker_name_draft(), "api-prod");

    // Clicking inside the name input box near char 3 moves cursor into the middle of the string.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: name_box.x + 6.0 + 3.0 * (10.0 * 0.62),
            y: name_box.y + name_box.height * 0.5,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        &clock,
    )?;
    let _ = shell.inject_batch(&batch(vec![InjectEvent::Text { text: "2".into() }]), &clock)?;
    assert_eq!(shell.session_picker_name_draft(), "api2-prod");

    // Tab and Down navigate tile slots without closing the picker.
    let nav = shell.inject_batch(
        &batch(vec![key_tap("Tab", &[], 1), key_tap("ArrowDown", &[], 1)]),
        &clock,
    )?;
    assert!(nav.session_picker_open);

    // Enter spawns the session using the edited custom name and closes the picker.
    let submit = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(!submit.session_picker_open);
    assert_eq!(
        shell.left_rail().active_session().map(|s| s.name.as_str()),
        Some("api2-prod")
    );

    // Reopening starts clean and Escape closes picker cleanly.
    let reopen = shell.inject_batch(&batch(vec![key_tap("p", &["cmd"], 1)]), &clock)?;
    assert!(reopen.session_picker_open);
    assert_eq!(shell.session_picker_name_draft(), "");
    let closed = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(!closed.session_picker_open);

    Ok(())
}

#[test]
fn ticket_209_left_rail_inline_session_and_folder_rename_uses_unified_text_editor() -> TestResult {
    let clock = ManualClock::new(330_000);
    let mut shell = BoringShell::with_v16_demo_workspace();

    // 1. Session inline rename: start on "mux-dev" (display name "owo-mux"), verify real caret movement & selection.
    assert!(shell.left_rail_mut().start_rename_session("mux-dev"));
    assert_eq!(shell.left_rail().inline_rename_draft(), Some("owo-mux"));
    let (sc_end, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let caret_end_x = sc_end
        .quads
        .iter()
        .find(|q| q.id == "session_edit_caret_mux-dev")
        .ok_or("missing session inline rename caret at end")?
        .x;

    // ArrowLeft x3 moves caret between "owo-" and "mux".
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("ArrowLeft", &[], 1),
            key_tap("ArrowLeft", &[], 1),
            key_tap("ArrowLeft", &[], 1),
        ]),
        &clock,
    )?;
    let (sc_mid, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let caret_mid_x = sc_mid
        .quads
        .iter()
        .find(|q| q.id == "session_edit_caret_mux-dev")
        .ok_or("missing session inline rename caret mid-string")?
        .x;
    assert!(
        caret_mid_x < caret_end_x,
        "ArrowLeft must move Left Rail session inline rename caret left"
    );

    // Mid-string typing, backspace, and forward delete.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "core-".into(),
            },
            key_tap("Backspace", &[], 1),
            key_tap("Delete", &[], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().inline_rename_draft(), Some("owo-coreux"));

    // Home jumps to start; End jumps to end.
    let _ = shell.inject_batch(&batch(vec![key_tap("Home", &[], 1)]), &clock)?;
    let (sc_home, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let caret_home_x = sc_home
        .quads
        .iter()
        .find(|q| q.id == "session_edit_caret_mux-dev")
        .ok_or("missing session inline rename caret at home")?
        .x;
    assert!(
        caret_home_x < caret_mid_x,
        "Home must move session inline rename caret to start"
    );
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text { text: "v2-".into() },
            key_tap("End", &[], 1),
            InjectEvent::Text {
                text: " run".into(),
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().inline_rename_draft(),
        Some("v2-owo-coreux run")
    );

    // Option+Left + Shift+Right selects "run" and renders selection highlight.
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("ArrowLeft", &["alt"], 1),
            key_tap("ArrowRight", &["shift"], 1),
            key_tap("ArrowRight", &["shift"], 1),
            key_tap("ArrowRight", &["shift"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("run"));
    let (sc_sel, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        sc_sel
            .quads
            .iter()
            .any(|q| q.id == "session_edit_sel_mux-dev"),
        "Shift+Select must render selection highlight in session inline rename"
    );

    // Cmd+A, cut, paste single-line, Enter commits rename.
    let _ = shell.inject_batch(&batch(vec![key_tap("a", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.cut_selection().as_deref(), Some("v2-owo-coreux run"));
    let _ = shell.paste_clipboard("mux-prime\n")?;
    assert_eq!(shell.left_rail().inline_rename_draft(), Some("mux-prime"));
    let _ = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(shell.left_rail().inline_rename_target().is_none());
    assert_eq!(
        shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "mux-dev")
            .map(|s| s.name.as_str()),
        Some("mux-prime")
    );

    // 2. Folder inline rename: Option+Left, Shift+Select, caret + selection rendering, Escape cancels.
    let folder_name = shell
        .left_rail()
        .folders()
        .first()
        .map(|f| f.name.clone())
        .ok_or("expected at least one demo folder")?;
    assert!(shell.left_rail_mut().start_rename_folder(&folder_name));
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("End", &[], 1),
            InjectEvent::Text {
                text: " ops".into(),
            },
            key_tap("ArrowLeft", &["alt"], 1),
            key_tap("ArrowRight", &["shift"], 1),
            key_tap("ArrowRight", &["shift"], 1),
            key_tap("ArrowRight", &["shift"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.copy_selection().as_deref(), Some("ops"));
    let (sc_folder, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let expected_caret_id = format!("folder_edit_caret_{folder_name}");
    let expected_sel_id = format!("folder_edit_sel_{folder_name}");
    assert!(
        sc_folder.quads.iter().any(|q| q.id == expected_caret_id),
        "folder inline rename must render caret quad"
    );
    assert!(
        sc_folder.quads.iter().any(|q| q.id == expected_sel_id),
        "folder inline rename must render selection highlight quad"
    );
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(shell.left_rail().inline_rename_target().is_none());
    assert!(
        shell
            .left_rail()
            .folders()
            .iter()
            .any(|f| f.name == folder_name)
    );

    Ok(())
}

#[test]
fn ticket_213_helper_fuzzy_biome_matching_and_nl_fallthrough() -> TestResult {
    use owo_mux::palette::PaletteDescriptor;
    use owo_mux::shell::{BuddyShellAction, HelperBrainSelection};

    let mut shell = BoringShell::with_v16_demo_workspace();
    let clock = ManualClock::new(410_000);
    let _ = shell.select_biome("ancient-temple");

    // Register all 10 Fun biomes so this test works under BOTH --no-default-features and --all-features.
    let base_tokens = shell.resolved_theme().tokens;
    for (id, short_label, label) in [
        ("halloween", "Halloween", "Halloween"),
        ("deep-ocean", "Ocean", "Deep Ocean"),
        ("sakura-shrine", "Sakura", "Sakura Shrine"),
        ("cyber-arcade", "Cyber", "Cyber Arcade"),
        ("christmas", "Xmas", "Christmas"),
        ("enchanted-forest", "Forest", "Enchanted Forest"),
        ("fourth-of-july", "July 4", "Fourth of July"),
        ("cozy-studio", "Cozy", "Cozy Studio"),
        ("ancient-temple", "Temple", "Ancient Temple"),
        ("space", "Space", "Space"),
    ] {
        shell
            .palette_registry_mut()
            .register_descriptor(PaletteDescriptor {
                id: id.into(),
                short_label: short_label.into(),
                label: label.into(),
                tag: "TEST PACK".into(),
                chrome_style: ChromeStyle::Pixel,
                slot_mode: owo_packs::SlotMode::Habitat,
                show_habitat: true,
                tokens: base_tokens,
                biome_art: None,
            });
    }

    let opened = shell.inject_batch(&batch(vec![key_tap("k", &["cmd", "shift"], 1)]), &clock)?;
    assert!(opened.helper_modal_open);

    let submit_helper =
        |shell: &mut BoringShell,
         text: &str,
         clock: &ManualClock|
         -> Result<owo_mux::shell::ShellInjectOutcome, Box<dyn std::error::Error>> {
            let outcome = shell.inject_batch(
                &batch(vec![
                    InjectEvent::Text {
                        text: text.to_owned(),
                    },
                    key_tap("Enter", &[], 1),
                ]),
                clock,
            )?;
            Ok(outcome)
        };

    // 1. Exact dogfooding repro + all 10 biome fuzzy/synonym matches.
    for (prompt, expected_biome) in [
        ("turn biome to spoky", "halloween"),
        ("change biome to pumpkin", "halloween"),
        ("switch biome to ghost", "halloween"),
        ("change biome to underwater", "deep-ocean"),
        ("switch biome to sea", "deep-ocean"),
        ("turn biome to cherry", "sakura-shrine"),
        ("set biome pink", "sakura-shrine"),
        ("biome blossom", "sakura-shrine"),
        ("change biome to neon", "cyber-arcade"),
        ("turn biome to cyberpunk", "cyber-arcade"),
        ("set biome xmas", "christmas"),
        ("change biome to holiday", "christmas"),
        ("switch biome to snow", "christmas"),
        ("turn biome to woods", "enchanted-forest"),
        ("change biome to trees", "enchanted-forest"),
        ("switch biome to fireworks", "fourth-of-july"),
        ("set biome patriot", "fourth-of-july"),
        ("change biome to cabin", "cozy-studio"),
        ("turn biome to warm", "cozy-studio"),
        ("switch biome to ruins", "ancient-temple"),
        ("change biome to stars", "space"),
        ("turn biome to orbit", "space"),
        ("set biome galaxy", "space"),
    ] {
        let _ = submit_helper(&mut shell, prompt, &clock)?;
        assert_eq!(
            shell.active_biome_id(),
            expected_biome,
            "prompt '{prompt}' must fuzzy-match biome '{expected_biome}'"
        );
    }

    // 2. Explicit slash `/biome <unknown>` STILL reports `[?] Unknown biome '...'`.
    let _ = submit_helper(&mut shell, "/biome zzzunknownbiome", &clock)?;
    assert!(
        shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("Unknown biome 'zzzunknownbiome'")),
        "explicit /biome <unknown> must retain exact error feedback"
    );

    // 3. `/brain buddy` selects BRAIN: BUDDY, and clicking helper_brain_pill cycles brains cleanly.
    let _ = submit_helper(&mut shell, "/brain buddy", &clock)?;
    assert_eq!(shell.helper_brain_selection(), HelperBrainSelection::Buddy);
    let (sc_buddy, hits_buddy) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        find_rect(&hits_buddy, "helper_brain_pill").is_some(),
        "helper_brain_pill must be a clickable hit target"
    );
    assert_eq!(
        sc_buddy
            .texts
            .iter()
            .find(|t| t.id == "helper_brain_txt")
            .map(|t| t.text.as_str()),
        Some("BRAIN: BUDDY")
    );

    // Clicking BRAIN pill cycles BUDDY -> AGY -> CLAUDE -> CODEX -> PI -> BUDDY.
    for expected in [
        "BRAIN: AGY",
        "BRAIN: CLAUDE",
        "BRAIN: CODEX",
        "BRAIN: PI",
        "BRAIN: BUDDY",
    ] {
        let _ = shell.inject_batch(&batch(vec![click_target("helper_brain_pill")]), &clock)?;
        let (sc, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
        assert_eq!(
            sc.texts
                .iter()
                .find(|t| t.id == "helper_brain_txt")
                .map(|t| t.text.as_str()),
            Some(expected)
        );
    }

    // 4. Non-slash NL biome prompt that deterministic parser can't resolve NEVER hard-rejects
    //    with `Unknown biome` — falls through to active Helper brain (`buddy.ask`).
    let _ = shell.take_buddy_actions();
    let _ = submit_helper(&mut shell, "turn biome to zzzmysteriousvibe", &clock)?;
    assert!(
        !shell
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("Unknown biome 'zzzmysteriousvibe'")),
        "non-slash NL prompt must NEVER hard-reject with Unknown biome"
    );
    assert!(
        shell.is_helper_thinking(),
        "NL fallthrough with BRAIN: BUDDY must enter thinking state"
    );
    let actions = shell.take_buddy_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            BuddyShellAction::Ask { prompt, .. } if prompt == "turn biome to zzzmysteriousvibe"
        )),
        "NL fallthrough with BRAIN: BUDDY must queue BuddyShellAction::Ask"
    );

    // `/brain auto` resets back to Auto cleanly.
    let _ = submit_helper(&mut shell, "/brain auto", &clock)?;
    assert_eq!(shell.helper_brain_selection(), HelperBrainSelection::Auto);

    Ok(())
}

#[test]
fn ticket_213_helper_log_word_wraps_long_lines_without_right_edge_clipping() -> TestResult {
    let mut shell = BoringShell::with_v16_demo_workspace();
    let clock = ManualClock::new(420_000);
    let _ = shell.select_biome("ancient-temple");

    let opened = shell.inject_batch(&batch(vec![key_tap("k", &["cmd", "shift"], 1)]), &clock)?;
    assert!(opened.helper_modal_open);

    // Inject a long slash command that triggers a long status/help/error line (140+ chars).
    let long_unknown = "/biome super-long-unknown-biome-name-that-would-otherwise-overflow-past-the-helper-modal-right-edge-without-wrapping";
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: long_unknown.into(),
            },
            key_tap("Enter", &[], 1),
        ]),
        &clock,
    )?;

    for (vp_w, vp_h) in [(1_440u32, 900u32), (480u32, 700u32)] {
        let (scene, hits) = shell.build_scene(vp_w, vp_h, 1.0, clock.now_ms())?;
        let modal = find_rect(&hits, "helper_modal").ok_or("missing helper_modal rect")?;
        let log_texts: Vec<_> = scene
            .texts
            .iter()
            .filter(|t| t.id.starts_with("helper_log_line_"))
            .collect();
        assert!(
            log_texts.len() >= 4,
            "long Helper log entries must wrap into multiple visible rows at {vp_w}x{vp_h}, got {}",
            log_texts.len()
        );
        let max_allowed_chars =
            (((modal.width - 28.0).max(40.0) / (11.0 * 0.62)).floor() as usize).max(16);
        for row in &log_texts {
            assert!(
                row.x >= modal.x && row.x + row.width <= modal.x + modal.width + 0.5,
                "row '{}' bounds [{}, {}] exceed modal [{}, {}]",
                row.id,
                row.x,
                row.x + row.width,
                modal.x,
                modal.x + modal.width
            );
            assert!(
                row.text.chars().count() <= max_allowed_chars,
                "wrapped Helper log row '{}' ({} chars) exceeds modal column budget ({max_allowed_chars}) at {vp_w}x{vp_h}: '{}'",
                row.id,
                row.text.chars().count(),
                row.text
            );
        }
    }

    Ok(())
}

#[test]
fn ticket_213_session_picker_auto_focuses_name_input_without_click() -> TestResult {
    let clock = ManualClock::new(430_000);
    let mut shell = BoringShell::with_v16_live_workspace(
        Some(PathBuf::from("/tmp/demo-ws")),
        Some("macbook".to_owned()),
    );

    // 1. Even if an inline rename in the Left Rail was active, Cmd+N x2 opens New Session Picker,
    //    auto-focuses `session_picker_name_input`, and accepts typing immediately without clicking!
    let active_id = shell.left_rail().active_session_id().to_owned();
    let _ = shell.left_rail_mut().start_rename_session(&active_id);

    let open = shell.inject_batch(&batch(vec![key_tap("n", &["cmd"], 2)]), &clock)?;
    assert!(open.session_picker_open);
    assert_eq!(
        open.focused_id.as_deref(),
        Some("session_picker_name_input"),
        "opening New Session Picker via Cmd+N x2 must auto-focus session_picker_name_input"
    );

    // Immediately type WITHOUT clicking session_picker_name_input.
    let typed = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "deploy-api".into(),
            },
            key_tap("ArrowLeft", &[], 1),
            key_tap("ArrowLeft", &[], 1),
            key_tap("Backspace", &[], 1),
            InjectEvent::Text { text: "A".into() },
            key_tap("End", &[], 1),
            InjectEvent::Text { text: "2".into() },
        ]),
        &clock,
    )?;
    assert!(typed.session_picker_open);
    assert_eq!(shell.session_picker_name_draft(), "deploy-Api2");

    // Up/Down/Tab navigate tile slots without closing the picker.
    let nav = shell.inject_batch(
        &batch(vec![
            key_tap("Tab", &[], 1),
            key_tap("ArrowDown", &[], 1),
            key_tap("ArrowUp", &[], 1),
        ]),
        &clock,
    )?;
    assert!(nav.session_picker_open);

    // Enter spawns with the typed custom name.
    let spawned = shell.inject_batch(&batch(vec![key_tap("Enter", &[], 1)]), &clock)?;
    assert!(!spawned.session_picker_open);
    assert_eq!(
        shell.left_rail().active_session().map(|s| s.name.as_str()),
        Some("deploy-Api2")
    );

    // 2. Opening via double-clicking `keycap_n` also auto-focuses `session_picker_name_input`
    //    and routes immediate typing + Left/Right without clicking the NAME box!
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let click_open = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 2,
            target_id: Some("keycap_n".into()),
            meta: false,
        }]),
        &clock,
    )?;
    assert!(click_open.session_picker_open);
    assert_eq!(
        click_open.focused_id.as_deref(),
        Some("session_picker_name_input"),
        "opening New Session Picker via keycap_n must auto-focus session_picker_name_input"
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Text {
            text: "worker-1".into(),
        }]),
        &clock,
    )?;
    assert_eq!(shell.session_picker_name_draft(), "worker-1");
    let closed = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(!closed.session_picker_open);

    Ok(())
}

#[test]
fn ticket_230_tab_and_shift_tab_cycle_sessions_and_preserve_modal_slash_pty() -> TestResult {
    let clock = ManualClock::new(340_000);
    let mut shell = BoringShell::with_v16_demo_workspace();

    // Add enough sessions so cycling past the bottom requires left-rail scrolling.
    for _ in 0..14 {
        let _ = shell.left_rail_mut().create_quick_session(None);
    }
    let session_ids: Vec<String> = shell
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.clone())
        .collect();
    let total = session_ids.len();
    assert!(total >= 16);

    // 1. LeftRail focused: repeated Tab cycles through sessions (wrapping
    //    around) and Shift+Tab cycles backwards, scrolling newly selected sessions into view.
    let _ = shell.inject_batch(&batch(vec![key_tap("ArrowLeft", &["cmd"], 1)]), &clock)?;
    assert_eq!(shell.focused_panel(), Some(PanelFocus::LeftRail));
    let start_id = shell.left_rail().active_session_id().to_owned();
    let start_idx = session_ids
        .iter()
        .position(|id| id == &start_id)
        .ok_or("start session missing")?;

    // Shift+Tab from index 0 wraps to the last session and scrolls the left rail down!
    let prev_out = shell.inject_batch(&batch(vec![key_tap("Tab", &["shift"], 1)]), &clock)?;
    let last_id = &session_ids[(start_idx + total - 1) % total];
    assert_eq!(shell.left_rail().active_session_id(), last_id.as_str());
    assert_eq!(shell.terminal().session_id(), last_id.as_str());
    assert!(
        shell.left_rail().scroll_offset_px() > 0.0,
        "wrapping to the bottom session via Shift+Tab must scroll it into view"
    );
    assert!(
        prev_out
            .dispatched
            .iter()
            .any(|d| d.action == "key_tap:shift+tab->session_prev")
    );

    // Tab wraps back to start_id and scrolls back up; second Tab advances to start_idx + 1.
    let next_out = shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert_eq!(shell.left_rail().active_session_id(), start_id);
    assert_eq!(shell.terminal().session_id(), start_id);
    assert!(
        next_out
            .dispatched
            .iter()
            .any(|d| d.action == "key_tap:tab->session_next")
    );

    let _ = shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert_eq!(
        shell.left_rail().active_session_id(),
        session_ids[(start_idx + 1) % total].as_str()
    );
    assert_eq!(
        shell.focused_panel(),
        Some(PanelFocus::LeftRail),
        "repeated Tab cycling from LeftRail must preserve LeftRail focus"
    );

    // 2. Buddy Picker open: Tab cycles buddy picker tab and does NOT switch session.
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = shell.select_biome("ancient-temple");
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.inject_batch(&batch(vec![click_target("habitat_buddy")]), &clock)?;
    assert!(shell.buddy_picker_open());
    let buddy_tab_before = shell.buddy_picker_tab();
    let before_buddy = shell.left_rail().active_session_id().to_owned();
    let _ = shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert!(shell.buddy_picker_open());
    assert_ne!(shell.buddy_picker_tab(), buddy_tab_before);
    assert_eq!(shell.left_rail().active_session_id(), before_buddy);
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(!shell.buddy_picker_open());

    // 4. Inline rename active: Tab does NOT switch session.
    let before_rename = shell.left_rail().active_session_id().to_owned();
    assert!(shell.left_rail_mut().start_rename_session(&before_rename));
    let _ = shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert_eq!(shell.left_rail().active_session_id(), before_rename);
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;

    // 5. Direct PTY raw mode (terminal_viewport clicked with attached PTY): Tab sends \t to PTY
    //    and does NOT switch session.
    let (client_stream, mut pty_peer) = std::os::unix::net::UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;
    let _ = shell.inject_batch(&batch(vec![click_target("terminal_viewport")]), &clock)?;
    let before_pty = shell.left_rail().active_session_id().to_owned();
    let _ = shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert_eq!(drain_pty_nonblocking(&mut pty_peer)?, b"\t");
    assert_eq!(shell.left_rail().active_session_id(), before_pty);

    // 6. Session Picker open in live workspace: Tab stays in picker (cycles tiles), not active session.
    let mut live_shell = BoringShell::with_v16_live_workspace(Some(std::env::temp_dir()), None);
    let _ = live_shell.left_rail_mut().create_quick_session(None);
    let _ = live_shell.left_rail_mut().create_quick_session(None);
    let picker_open = live_shell.inject_batch(&batch(vec![key_tap("p", &["cmd"], 1)]), &clock)?;
    assert!(picker_open.session_picker_open);
    let live_sid_before = live_shell.left_rail().active_session_id().to_owned();
    let tab_res = live_shell.inject_batch(&batch(vec![key_tap("Tab", &[], 1)]), &clock)?;
    assert!(tab_res.session_picker_open);
    assert_eq!(live_shell.left_rail().active_session_id(), live_sid_before);

    Ok(())
}

#[test]
fn ticket_258_terminal_activation_only_on_release() -> TestResult {
    let clock = ManualClock::new(260_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (mux_stream, mut peer) = std::os::unix::net::UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux_stream)?;
    shell
        .terminal_mut()
        .feed_bytes(b"\x1b[2J\x1b[Hhttps://example.org/docs.");
    let (_, rects) = shell.build_scene(1440, 900, 1., clock.now_ms())?;
    let vp = rects
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing viewport")?;
    let (x, y) = (vp.x + 30., vp.y + 12.);
    let down = InjectEvent::PointerDown {
        x,
        y,
        button: None,
        target_id: None,
    };
    let click = InjectEvent::PointerClick {
        x,
        y,
        button: None,
        count: 1,
        target_id: None,
        meta: false,
    };
    let up = InjectEvent::PointerUp { x, y, button: None };
    // Plain left-click does NOT open links (#321 / A7.4).
    shell.inject_batch(
        &batch(vec![down.clone(), click.clone(), up.clone()]),
        &clock,
    )?;
    assert_eq!(shell.take_pending_hyperlink_open(), None);

    // Cmd+Click activates only on release across all agent profiles.
    shell.set_cmd_held(true);
    for adapter in owo_ctl::agent_profile::builtin_agent_profiles() {
        let profile = adapter.id();
        let id = shell.left_rail().active_session_id().to_owned();
        shell.set_session_agent_profile(&id, profile);
        shell.inject_batch(&batch(vec![down.clone(), click.clone()]), &clock)?;
        assert_eq!(shell.take_pending_hyperlink_open(), None);
        shell.inject_batch(&batch(vec![up.clone()]), &clock)?;
        assert_eq!(
            shell.take_pending_hyperlink_open().as_deref(),
            Some("https://example.org/docs"),
            "{profile}"
        );
        assert_eq!(shell.take_pending_hyperlink_open(), None);
    }
    shell.set_cmd_held(false);
    // Plain drag selects text without opening link.
    shell.inject_batch(
        &batch(vec![
            down.clone(),
            click.clone(),
            InjectEvent::PointerMove { x: x + 40., y },
            up.clone(),
        ]),
        &clock,
    )?;
    assert_eq!(shell.take_pending_hyperlink_open(), None);
    assert!(shell.terminal_copy_selection().is_some());
    shell.set_cmd_held(true);
    shell.inject_batch(&batch(vec![down.clone(), click.clone()]), &clock)?;
    shell.on_window_blur();
    shell.on_window_focus();
    shell.inject_batch(&batch(vec![up.clone()]), &clock)?;
    assert_eq!(shell.take_pending_hyperlink_open(), None);
    shell.set_cmd_held(true);
    shell.inject_batch(&batch(vec![down.clone(), click.clone()]), &clock)?;
    let orig = shell.left_rail().active_session_id().to_owned();
    assert_ne!(shell.cycle_session(1).as_deref(), Some(orig.as_str()));
    assert_eq!(shell.cycle_session(-1).as_deref(), Some(orig.as_str()));
    shell.inject_batch(&batch(vec![up.clone()]), &clock)?;
    assert_eq!(shell.take_pending_hyperlink_open(), None);
    shell.set_cmd_held(false);
    shell.terminal_mut().feed_bytes(b"\x1b[?1000h\x1b[?1006h");
    shell.inject_batch(
        &batch(vec![down.clone(), click.clone(), up.clone()]),
        &clock,
    )?;
    assert_eq!(shell.take_pending_hyperlink_open(), None);
    assert!(!drain_pty_nonblocking(&mut peer)?.is_empty());
    shell.set_cmd_held(true);
    shell.inject_batch(&batch(vec![down, click, up]), &clock)?;
    assert_eq!(
        shell.take_pending_hyperlink_open().as_deref(),
        Some("https://example.org/docs")
    );
    assert!(drain_pty_nonblocking(&mut peer)?.is_empty());
    Ok(())
}

#[test]
fn ticket_321_single_buddy_bubble_author_100_reactions_no_local_bubble_change() -> TestResult {
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let _ = shell.select_biome("ancient-temple");
    let _ = shell.take_mux_buddy_events();

    // While buddyd has published nothing, no habitat bubble is synthesized locally.
    let (empty_scene, _) = shell.build_scene(1_440, 900, 1.0, 1_000)?;
    assert!(
        !empty_scene
            .texts
            .iter()
            .any(|t| t.id == "habitat_bubble_text"),
        "Mux must not synthesize local bubble text when buddyd has not published a quip"
    );
    assert!(shell.helper_bubble_text().is_empty());

    // Seed a single buddyd-authored bubble.
    let mut amb = Map::new();
    amb.insert("pose".into(), json!("idle"));
    amb.insert("quip".into(), json!("steady from buddyd"));
    shell.apply_buddy_ambient(&amb, 2_000);
    assert_eq!(
        shell.left_rail().habitat().bubble().text.as_deref(),
        Some("steady from buddyd")
    );
    assert_eq!(shell.helper_bubble_text(), "steady from buddyd");

    // 100 mux.output_error / mux.output_success reactions over 10s cause NO bubble change in Mux;
    // they only enqueue buddy events for buddyd.
    let mut total_queued = 0usize;
    for i in 0..100u64 {
        let topic = if i % 2 == 0 {
            "mux.output_error"
        } else {
            "mux.output_success"
        };
        shell.queue_mux_buddy_event(topic, "burst", Some("local-1"), None, 2_000 + i * 100);
        assert_eq!(
            shell.left_rail().habitat().bubble().text.as_deref(),
            Some("steady from buddyd"),
            "iteration {i}: Mux must never overwrite buddyd bubble locally"
        );
        assert_eq!(shell.helper_bubble_text(), "steady from buddyd");
        if (i + 1) % 20 == 0 {
            total_queued += shell.take_mux_buddy_events().len();
        }
    }
    total_queued += shell.take_mux_buddy_events().len();
    assert_eq!(total_queued, 100);
    Ok(())
}

#[test]
fn ticket_321_active_overlay_mutex_pty_isolation_and_cmd_backspace() -> TestResult {
    let clock = ManualClock::new(300_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let _ = shell.select_biome("ancient-temple");
    let (mux_stream, mut peer) = std::os::unix::net::UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux_stream)?;

    // 1. Mutual exclusion: opening a second popover/overlay closes the first (no stacked popovers).
    let res = shell.inject_batch(&batch(vec![click_target("top_bar_auth")]), &clock)?;
    assert!(res.auth_popover_open);
    let res = shell.inject_batch(&batch(vec![click_target("top_bar_palette_picker")]), &clock)?;
    assert!(!res.auth_popover_open);
    assert!(shell.top_bar().palette_popover_open);
    let res = shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert!(res.settings_open);
    assert!(!shell.top_bar().palette_popover_open);
    let res = shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 1)]), &clock)?;
    assert!(res.command_palette_open);
    assert!(!res.settings_open);

    // 2. Overlay PTY input isolation: Enter, Backspace, Arrows, PageUp, PageDown leak 0 bytes to PTY.
    // Seed scrollback so PageUp would move scroll if not blocked by overlay.
    for i in 0..40 {
        shell
            .terminal_mut()
            .feed_bytes(format!("line {i}\r\n").as_bytes());
    }
    let _ = drain_pty_nonblocking(&mut peer)?;
    let leak_keys = vec![
        key_tap("ArrowLeft", &[], 1),
        key_tap("ArrowRight", &[], 1),
        key_tap("Backspace", &[], 1),
        key_tap("PageUp", &[], 1),
        key_tap("PageDown", &[], 1),
    ];
    // Test across CommandPalette, AuthPopover, BuddyPicker, and Monitor overlays.
    let _ = shell.inject_batch(&batch(leak_keys.clone()), &clock)?;
    assert!(
        drain_pty_nonblocking(&mut peer)?.is_empty(),
        "CommandPalette must not leak keys to PTY"
    );
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    let _ = shell.inject_batch(&batch(vec![key_tap("u", &["cmd"], 1)]), &clock)?;
    assert!(shell.top_bar().auth_popover_open);
    let _ = shell.inject_batch(&batch(leak_keys.clone()), &clock)?;
    assert!(
        drain_pty_nonblocking(&mut peer)?.is_empty(),
        "AuthPopover must not leak keys to PTY"
    );
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    let _ = shell.inject_batch(&batch(vec![key_tap("m", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        shell.monitor_wire().mode(),
        owo_mux::MonitorOverlay::Monitor
    );
    let _ = shell.inject_batch(&batch(leak_keys), &clock)?;
    assert!(
        drain_pty_nonblocking(&mut peer)?.is_empty(),
        "Monitor modal must not leak keys to PTY"
    );

    // Close overlay via Escape -> still 0 bytes leaked on the closing Escape itself.
    let _ = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(drain_pty_nonblocking(&mut peer)?.is_empty());

    // 3. Cmd+Backspace in active terminal emits \x15 (kill line to start).
    let res = shell.inject_batch(&batch(vec![key_tap("Backspace", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        res.dispatched[0].action,
        "chord:cmd+backspace->pty_kill_line"
    );
    assert_eq!(drain_pty_nonblocking(&mut peer)?, b"\x15");
    Ok(())
}

#[test]
fn ticket_321_trackpad_scroll_accum_alt_screen_arrows_and_cmd_click_jitter() -> TestResult {
    let clock = ManualClock::new(310_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (mux_stream, mut peer) = std::os::unix::net::UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(mux_stream)?;

    for i in 0..50 {
        shell
            .terminal_mut()
            .feed_bytes(format!("scrollback-row-{i:02}\r\n").as_bytes());
    }
    let (_, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let vp = rects
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing terminal_viewport")?;
    let (tx, ty) = (vp.x + 60.0, vp.y + 60.0);

    // 1. Sub-line f64 trackpad accumulator: 99 ticks of 0.01 scroll 0 lines; 100th scrolls 1 line.
    let small_ticks: Vec<InjectEvent> = (0..99)
        .map(|_| InjectEvent::Scroll {
            x: tx,
            y: ty,
            dx: 0.0,
            dy: 0.01,
        })
        .collect();
    let _ = shell.inject_batch(&batch(small_ticks), &clock)?;
    assert_eq!(
        shell.terminal().with_vt(|vt| vt.scroll_offset()),
        0,
        "99 ticks of 0.01 must accumulate without rounding each tick to 1 full line"
    );
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: tx,
            y: ty,
            dx: 0.0,
            dy: 0.01,
        }]),
        &clock,
    )?;
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 1);
    // Reverse scroll clears residual and scrolls back to 0.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Scroll {
                x: tx,
                y: ty,
                dx: 0.0,
                dy: -0.5,
            },
            InjectEvent::Scroll {
                x: tx,
                y: ty,
                dx: 0.0,
                dy: -0.5,
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.terminal().with_vt(|vt| vt.scroll_offset()), 0);

    // 2. Alternate-screen wheel scroll translates to Up/Down arrows (normal + DECCKM app cursor).
    shell.terminal_mut().feed_bytes(b"\x1b[?1049h\x1b[?1007h");
    assert!(shell.terminal().with_vt(|vt| {
        let modes = vt.modes();
        modes.contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
            && !modes.intersects(owo_mux::terminal_vt::TermModes::MOUSE_MODE)
            && modes.contains(owo_mux::terminal_vt::TermModes::ALTERNATE_SCROLL)
    }));
    let _ = drain_pty_nonblocking(&mut peer)?;
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Scroll {
                x: tx,
                y: ty,
                dx: 0.0,
                dy: 2.0,
            },
            InjectEvent::Scroll {
                x: tx,
                y: ty,
                dx: 0.0,
                dy: -1.0,
            },
        ]),
        &clock,
    )?;
    assert_eq!(drain_pty_nonblocking(&mut peer)?, b"\x1b[A\x1b[A\x1b[B");

    // Enable DECCKM application cursor keys -> \x1bOA / \x1bOB.
    shell.terminal_mut().feed_bytes(b"\x1b[?1h");
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Scroll {
                x: tx,
                y: ty,
                dx: 0.0,
                dy: 1.0,
            },
            InjectEvent::Scroll {
                x: tx,
                y: ty,
                dx: 0.0,
                dy: -1.0,
            },
        ]),
        &clock,
    )?;
    assert_eq!(drain_pty_nonblocking(&mut peer)?, b"\x1bOA\x1bOB");
    shell.terminal_mut().feed_bytes(b"\x1b[?1l\x1b[?1049l");

    // 3. Cmd+Click hyperlink jitter tolerance via TerminalSession::same_link_target.
    shell
        .terminal_mut()
        .feed_bytes(b"\x1b[2J\x1b[Hhttps://example.org/one  https://example.org/two");
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let y = vp.y + 12.0;
    let x_start = vp.x + 24.0; // inside link 1
    let x_jitter = vp.x + 80.0; // still inside link 1 (different cell!)
    let x_link2 = vp.x + 220.0; // inside link 2

    shell.set_cmd_held(true);
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: x_start,
                y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove { x: x_jitter, y },
            InjectEvent::PointerUp {
                x: x_jitter,
                y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.take_pending_hyperlink_open().as_deref(),
        Some("https://example.org/one"),
        "hand jitter within the same link target must still activate on Cmd+Click"
    );

    // Moving from link 1 to link 2 before release must NOT open either link.
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: x_start,
                y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerUp {
                x: x_link2,
                y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.take_pending_hyperlink_open(), None);
    shell.set_cmd_held(false);
    Ok(())
}

#[test]
fn ticket_321_hit_rect_cache_and_dynamic_settings_wire_counts() -> TestResult {
    let clock = ManualClock::new(320_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    let (_, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let vp = rects
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing viewport")?;

    // 1. Non-pointer events skip build_hit_rects, and PointerMove reuses cached last_hit_rects.
    let rebuilds_before = shell.hit_rect_rebuild_count();
    let mut non_pointer = Vec::new();
    for _ in 0..30 {
        non_pointer.push(InjectEvent::Text { text: "a".into() });
        non_pointer.push(InjectEvent::AdvanceMs { ms: 16 });
    }
    let _ = shell.inject_batch(&batch(non_pointer), &clock)?;
    assert_eq!(
        shell.hit_rect_rebuild_count(),
        rebuilds_before,
        "non-pointer events must never trigger build_hit_rects"
    );

    let pointer_moves: Vec<InjectEvent> = (0..15)
        .map(|i| InjectEvent::PointerMove {
            x: vp.x + 20.0 + f64::from(i) * 4.0,
            y: vp.y + 30.0,
        })
        .collect();
    let _ = shell.inject_batch(&batch(pointer_moves), &clock)?;
    assert_eq!(
        shell.hit_rect_rebuild_count(),
        rebuilds_before,
        "pointer moves after build_scene must reuse cached last_hit_rects"
    );

    // 2. Settings cards & Wire Inspector rows scale dynamically with viewport height.
    shell.settings_mut().is_open = true;
    shell.settings_mut().select_category("all");
    let (short_settings, _) = shell.build_scene(1_440, 520, 1.0, clock.now_ms())?;
    let (tall_settings, _) = shell.build_scene(1_440, 1_100, 1.0, clock.now_ms())?;
    let short_cards = short_settings
        .quads
        .iter()
        .filter(|q| q.id.starts_with("settings_row_"))
        .count();
    let tall_cards = tall_settings
        .quads
        .iter()
        .filter(|q| q.id.starts_with("settings_row_"))
        .count();
    assert!(
        tall_cards > short_cards && tall_cards > 5,
        "Settings visible card count must scale with viewport height (short={short_cards}, tall={tall_cards})"
    );

    shell.settings_mut().is_open = false;
    let _ = shell.monitor_wire_mut().on_cmd_m(true);
    for idx in 1..=25u64 {
        shell.monitor_wire_mut().record_wire_frame(
            320_000 + idx,
            "owo-mux",
            "owod",
            &format!("rpc.frame_{idx}"),
            12,
            32,
            json!({ "idx": idx }),
        );
    }
    let (short_wire, _) = shell.build_scene(1_440, 560, 1.0, clock.now_ms())?;
    let (tall_wire, _) = shell.build_scene(1_440, 1_100, 1.0, clock.now_ms())?;
    let short_rows = short_wire
        .quads
        .iter()
        .filter(|q| q.id.starts_with("wire_row_"))
        .count();
    let tall_rows = tall_wire
        .quads
        .iter()
        .filter(|q| q.id.starts_with("wire_row_"))
        .count();
    assert!(
        tall_rows > short_rows && tall_rows > 6,
        "Wire Inspector visible row count must scale with viewport height (short={short_rows}, tall={tall_rows})"
    );
    Ok(())
}

#[test]
fn right_panel_speak_tab_dictate_and_meeting_buttons_queue_speak_actions() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::new();
    let _ = shell.select_biome("ancient-temple");

    let _ = shell.inject_batch(&batch(vec![click_target("right_tab_speak")]), &clock)?;
    assert_eq!(shell.right_panel().active_tab, RightPanelTab::Speak);

    let (scene, hits) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        !scene
            .sprites
            .iter()
            .any(|s| s.id == "right_speak_pill_buddy"),
        "Speak tab must not render the little buddy preview"
    );
    assert!(hits.iter().any(|r| r.id == "right_speak_dictate_btn"));
    assert!(hits.iter().any(|r| r.id == "right_speak_meeting_btn"));

    let _ = shell.inject_batch(
        &batch(vec![
            click_target("right_speak_dictate_btn"),
            click_target("right_speak_meeting_btn"),
            click_target("right_speak_meeting_btn"),
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.take_speak_actions(),
        vec![
            owo_mux::shell::SpeakShellAction::DictationToggle,
            owo_mux::shell::SpeakShellAction::MeetingStart,
            owo_mux::shell::SpeakShellAction::MeetingStop,
        ]
    );
    Ok(())
}

#[test]
fn ticket_482_inline_micro_approval_card_keyboard_mouse_and_bidi_ansi_sanitization() -> TestResult {
    use owo_mux::shell::{
        HelperApprovalAction, HelperApprovalDecision, HelperApprovalMethod, HelperBrainSelection,
        HelperPendingApproval,
    };

    let mut shell = BoringShell::with_v16_demo_workspace();
    let clock = ManualClock::new(500_000);

    // 1. Open Master OwO Helper modal and switch to BRAIN: PI via `/brain pi`.
    let open = shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 2)]), &clock)?;
    assert!(open.helper_modal_open);
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "/brain pi".into(),
            },
            key_tap("Enter", &[], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.helper_brain_selection(), HelperBrainSelection::Pi);
    let (sc_pi, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_eq!(
        sc_pi
            .texts
            .iter()
            .find(|t| t.id == "helper_brain_txt")
            .map(|t| t.text.as_str()),
        Some("BRAIN: PI")
    );

    // 2. Confirm card with hostile ANSI + Unicode bidi payload: stripped in rendered scene,
    //    Enter queues Allow (double-Enter sends strictly 1 action), Esc queues Deny without closing modal.
    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 7,
        approval_id: "apr_0123456789abcdef0123456789abcdef".into(),
        method: HelperApprovalMethod::Confirm,
        title: "\x1b[31m\u{202E}Run \u{2066}rm\u{2069}?\x1b[0m".into(),
        message: "\x1b]0;spoof\x07Check \u{200F}file".into(),
        options: Vec::new(),
        placeholder: None,
        prefill: None,
        expires_unix_ms: None,
    }));
    let (sc_confirm, hits_confirm) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(find_rect(&hits_confirm, "helper_approval_card").is_some());
    assert!(find_rect(&hits_confirm, "helper_approval_allow").is_some());
    assert!(find_rect(&hits_confirm, "helper_approval_deny").is_some());
    for txt in &sc_confirm.texts {
        assert!(
            !txt.text.contains('\x1b'),
            "ANSI leaked into scene: {:?}",
            txt.text
        );
        assert!(
            !txt.text.chars().any(|c| matches!(
                c,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )),
            "bidi control leaked into scene: {:?}",
            txt.text
        );
    }
    assert_eq!(
        sc_confirm
            .texts
            .iter()
            .find(|t| t.id == "helper_approval_title")
            .map(|t| t.text.as_str()),
        Some("Run rm?")
    );
    // Double-Enter race guard: strictly 1 action queued for the same approval_id.
    let _ = shell.inject_batch(
        &batch(vec![key_tap("Enter", &[], 1), key_tap("Enter", &[], 1)]),
        &clock,
    )?;
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 7,
            approval_id: "apr_0123456789abcdef0123456789abcdef".into(),
            decision: HelperApprovalDecision::Allow,
            value: None,
        }]
    );

    // New confirm approval -> Esc queues Deny and keeps Helper modal OPEN.
    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 7,
        approval_id: "apr_fedcba9876543210fedcba9876543210".into(),
        method: HelperApprovalMethod::Confirm,
        title: "Second Confirm".into(),
        message: "Deny me".into(),
        options: Vec::new(),
        placeholder: None,
        prefill: None,
        expires_unix_ms: None,
    }));
    let esc_res = shell.inject_batch(&batch(vec![key_tap("Escape", &[], 1)]), &clock)?;
    assert!(
        esc_res.helper_modal_open,
        "Esc on pending approval must deny card without closing Helper modal"
    );
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 7,
            approval_id: "apr_fedcba9876543210fedcba9876543210".into(),
            decision: HelperApprovalDecision::Deny,
            value: None,
        }]
    );

    // 3. Select card: Down arrow + Enter picks option 1.
    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 8,
        approval_id: "apr_11111111111111112222222222222222".into(),
        method: HelperApprovalMethod::Select,
        title: "Choose Env".into(),
        message: "Pick target".into(),
        options: vec!["dev".into(), "prod".into()],
        placeholder: None,
        prefill: None,
        expires_unix_ms: None,
    }));
    let (_, hits_sel) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(find_rect(&hits_sel, "helper_approval_opt_0").is_some());
    assert!(find_rect(&hits_sel, "helper_approval_opt_1").is_some());
    let _ = shell.inject_batch(
        &batch(vec![key_tap("Down", &[], 1), key_tap("Enter", &[], 1)]),
        &clock,
    )?;
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 8,
            approval_id: "apr_11111111111111112222222222222222".into(),
            decision: HelperApprovalDecision::Value,
            value: Some("prod".into()),
        }]
    );

    // 4. Input card: text + Backspace routes into approval input (not helper_editor), Enter submits value.
    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 9,
        approval_id: "apr_33333333333333334444444444444444".into(),
        method: HelperApprovalMethod::Input,
        title: "Tag Name".into(),
        message: "Enter tag".into(),
        options: Vec::new(),
        placeholder: Some("v2.0".into()),
        prefill: Some("v2".into()),
        expires_unix_ms: None,
    }));
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::Text { text: ".1x".into() },
            key_tap("Backspace", &[], 1),
            key_tap("Enter", &[], 1),
        ]),
        &clock,
    )?;
    assert!(shell.helper_draft().is_empty());
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 9,
            approval_id: "apr_33333333333333334444444444444444".into(),
            decision: HelperApprovalDecision::Value,
            value: Some("v2.1".into()),
        }]
    );

    // 5. Applying approval result clears card cleanly.
    shell.apply_helper_approval_result("apr_33333333333333334444444444444444", Ok("value"));
    assert!(shell.helper_pending_approval().is_none());

    // 6. Mouse clicks (`helper_approval_allow`, `helper_approval_deny`, `helper_approval_opt_N`,
    //    `helper_approval_input`, `helper_approval_submit`) + Select > 4 options sliding scroll window.
    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 10,
        approval_id: "apr_55555555555555556666666666666666".into(),
        method: HelperApprovalMethod::Confirm,
        title: "Click Allow".into(),
        message: "Mouse test".into(),
        options: Vec::new(),
        placeholder: None,
        prefill: None,
        expires_unix_ms: None,
    }));
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.inject_batch(&batch(vec![click_target("helper_approval_allow")]), &clock)?;
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 10,
            approval_id: "apr_55555555555555556666666666666666".into(),
            decision: HelperApprovalDecision::Allow,
            value: None,
        }]
    );

    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 10,
        approval_id: "apr_77777777777777778888888888888888".into(),
        method: HelperApprovalMethod::Confirm,
        title: "Click Deny".into(),
        message: "Mouse deny".into(),
        options: Vec::new(),
        placeholder: None,
        prefill: None,
        expires_unix_ms: None,
    }));
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.inject_batch(&batch(vec![click_target("helper_approval_deny")]), &clock)?;
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 10,
            approval_id: "apr_77777777777777778888888888888888".into(),
            decision: HelperApprovalDecision::Deny,
            value: None,
        }]
    );

    // Select with 6 options (> 4 visible): navigating Down 5 times slides the window to include opt_5.
    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 11,
        approval_id: "apr_9999999999999999aaaaaaaaaaaaaaaa".into(),
        method: HelperApprovalMethod::Select,
        title: "Six Regions".into(),
        message: "Scroll window".into(),
        options: vec![
            "r0".into(),
            "r1".into(),
            "r2".into(),
            "r3".into(),
            "r4".into(),
            "r5".into(),
        ],
        placeholder: None,
        prefill: None,
        expires_unix_ms: None,
    }));
    let _ = shell.inject_batch(
        &batch(vec![
            key_tap("Down", &[], 1),
            key_tap("Down", &[], 1),
            key_tap("Down", &[], 1),
            key_tap("Down", &[], 1),
            key_tap("Down", &[], 1),
        ]),
        &clock,
    )?;
    let (_, hits_scroll) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        find_rect(&hits_scroll, "helper_approval_opt_5").is_some(),
        "Select sliding window must expose helper_approval_opt_5 after navigating down"
    );
    let _ = shell.inject_batch(&batch(vec![click_target("helper_approval_opt_5")]), &clock)?;
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 11,
            approval_id: "apr_9999999999999999aaaaaaaaaaaaaaaa".into(),
            decision: HelperApprovalDecision::Value,
            value: Some("r5".into()),
        }]
    );

    // 7. Editor card: multiline prefill + Shift+Enter newline + click helper_approval_submit.
    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 12,
        approval_id: "apr_bbbbbbbbbbbbbbbbcccccccccccccccc".into(),
        method: HelperApprovalMethod::Editor,
        title: "Release Notes".into(),
        message: "Edit body".into(),
        options: Vec::new(),
        placeholder: Some("notes".into()),
        prefill: Some("line1".into()),
        expires_unix_ms: None,
    }));
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.inject_batch(
        &batch(vec![
            click_target("helper_approval_input"),
            key_tap("Enter", &["shift"], 1),
            InjectEvent::Text {
                text: "line2".into(),
            },
            click_target("helper_approval_submit"),
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.take_helper_approval_actions(),
        vec![HelperApprovalAction {
            turn_id: 12,
            approval_id: "apr_bbbbbbbbbbbbbbbbcccccccccccccccc".into(),
            decision: HelperApprovalDecision::Value,
            value: Some("line1\nline2".into()),
        }]
    );
    Ok(())
}
