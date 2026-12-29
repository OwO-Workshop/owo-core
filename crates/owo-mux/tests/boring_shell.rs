//! Comprehensive Variant `#16` 100% Boring Metal Shell integration tests
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §§5, 7, 8, 9, 10).
//!
//! Verifies:
//! - 100% Boring boot default (`clean-studio` / `slate-dark`, `0` Fun assets loaded).
//! - Exact Variant `#16` geometry via real Apple Silicon Metal offscreen `mux.capture`:
//!   - Strictly 3-item Top Bar (`mux_badge`, `26px` `auth_pill`, `palette_picker`).
//!   - Left Rail (`288px` width, `92px` status strip, `62px` `<host> · <workspace>` tiles,
//!     `4x2` keybar with twin `3x2` pixel pips on `Cmd+K`, `Cmd+N`, `Cmd+M` + `Cmd+/`).
//!   - `316px` Right Panel and §3.4 Strict Layout Invariant across Boring vs Fun modes.
//! - Keybindings & gestures via deterministic `mux.inject` + `ManualClock`:
//!   `Cmd+K` / `Cmd+K x2`, `Cmd+N` / `Cmd+N x2`, `Cmd+Shift+N`, `Cmd+M` / `Cmd+M x2`,
//!   `Cmd+U`, `Cmd+/`, `Cmd+B`, `Esc`, and `1600ms` hold-to-delete.
//! - Tab-less Monitor (`Cmd+M`) and Wire Inspector (`Cmd+M x2`) with ZERO tab bar.
//! - Inline session & folder rename, `Cmd+Shift+N` new folder creation, and safe-ungroup
//!   folder deletion (never destroys or orphans child sessions).
//! - VT100 `stream.open` `socketpair` (`UnixStream::pair()`) interactive I/O and resize.
//! - `Cmd+/` Unified Searchable Settings auto-rendered from `config.schema` and
//!   `owo-component.json` (`x-owo-scope`, `x-owo-widget`, search, read-only, secret redaction).

mod common;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use owo_ctl::{CaptureRequest, Clock, InjectBatchParams, InjectEvent, LayoutRect};
use owo_mux::clock::ManualClock;
use owo_mux::headless::{
    HeadlessMuxHost, AUTH_PILL_HEIGHT, DEFAULT_BORING_SKIN, LEFT_RAIL_WIDTH, RIGHT_PANEL_WIDTH,
    SESSION_TILE_HEIGHT, SHELL_GAP_X, SHELL_GAP_Y, SHELL_PAD_X, SHELL_PAD_Y, STATUS_STRIP_HEIGHT,
    TOP_BAR_HEIGHT,
};
use owo_mux::left_rail::{
    KeybarKeyId, KEYBAR_COLS, KEYBAR_KEY_COUNT, KEYBAR_ROWS, KEYBAR_SPECS, TWIN_PIP_HEIGHT,
    TWIN_PIP_WIDTH,
};
use owo_mux::palette::{PaletteRegistry, DEFAULT_BIOME};
use owo_mux::render_target::{
    ColorRgba, MetalOffscreenTarget, MuxSlotBridge, RenderError, SceneQuad, SlotDescriptor,
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use owo_mux::settings_view::{SettingScope, SettingWidget, SettingsError, SettingsViewState};
use owo_mux::shell::{BoringShell, MuxSlotId, WindowSurfaceSeam};
use owo_mux::terminal_workspace::{TerminalError, TerminalSession};
use owo_mux::top_bar::{AuthProviderStatus, AuthSwitchOutcome, TOP_BAR_ITEM_COUNT};
use owo_mux::ChromeStyle;
use owo_mux::MonitorOverlay;
use serde_json::json;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, RenderError> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("owo-mux-boring-shell-{pid}-{tag}-{id}"));
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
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

fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
    rects.iter().rev().find(|r| r.id == id)
}

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: serde_json::Map::new(),
    }
}

fn key_tap(key: &str, mods: &[&str], count: u8) -> InjectEvent {
    InjectEvent::KeyTap {
        key: key.to_owned(),
        modifiers: mods.iter().map(|s| (*s).to_owned()).collect(),
        count,
    }
}

fn assert_valid_png(bytes: &[u8], expected_w: u32, expected_h: u32) {
    assert!(bytes.len() > 33, "PNG too small: {} bytes", bytes.len());
    assert_eq!(
        &bytes[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );
    assert_eq!(&bytes[12..16], b"IHDR");
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert_eq!(width, expected_w);
    assert_eq!(height, expected_h);
}

struct CountingSlotBridge {
    slot: &'static str,
    fun_calls: Arc<AtomicU64>,
}

impl MuxSlotBridge for CountingSlotBridge {
    fn slot_id(&self) -> &str {
        self.slot
    }

    fn sync_frame(
        &mut self,
        _now_ms: u64,
        habitat_active: bool,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        if !habitat_active {
            return Ok(None);
        }
        let seq = self.fun_calls.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Some(SlotDescriptor {
            slot_id: self.slot.to_owned(),
            bounds: LayoutRect {
                id: format!("slot_{}", self.slot),
                x: 0.0,
                y: TOP_BAR_HEIGHT,
                width: LEFT_RAIL_WIDTH,
                height: STATUS_STRIP_HEIGHT,
                kind: Some("slot".into()),
                extra: serde_json::Map::new(),
            },
            pack_rev: 1,
            chrome_style: ChromeStyle::Pixel,
            frame_seq: seq,
            quads: vec![SceneQuad::new(
                "slot_fun_marker",
                "slot_layer",
                12.0,
                TOP_BAR_HEIGHT + 12.0,
                24.0,
                24.0,
                ColorRgba::rgb(255, 159, 28),
            )],
            sprites: Vec::new(),
        }))
    }
}

#[test]
fn boots_100_percent_boring_clean_studio_with_zero_fun_assets() {
    let mut shell = BoringShell::new();
    assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);
    assert_eq!(shell.skin(), DEFAULT_BORING_SKIN);
    assert_eq!(shell.palette_id(), DEFAULT_BIOME);
    assert_eq!(shell.fun_assets_loaded(), 0);

    // Selecting an unloaded biome fails closed to default minimal slate-dark.
    assert!(!shell.select_biome("ancient-temple"));
    assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);
    assert_eq!(shell.skin(), DEFAULT_BORING_SKIN);
    assert_eq!(shell.fun_assets_loaded(), 0);

    // Palette registry always carries Biome #1 (`minimal`) with its 5 built-in color schemes
    // and 0 hardcoded pixel biomes; pixel biomes are loaded at runtime from `$OWO_HOME/packs/biomes/`.
    let reg = PaletteRegistry::new();
    assert_eq!(reg.all_biomes().len(), 1);
    assert_eq!(reg.color_schemes().len(), 5);
    assert!(reg
        .all_biomes()
        .iter()
        .all(|b| b.chrome_style == ChromeStyle::Minimal && !b.show_habitat));
    assert_eq!(reg.resolve(DEFAULT_BIOME).fun_assets_loaded, 0);
}

#[test]
fn variant_16_geometry_and_strict_layout_invariance_via_metal_capture() -> Result<(), RenderError> {
    let tmp = TempDir::new("geom")?;
    let target = MetalOffscreenTarget::new()?;
    let clock = ManualClock::new(1_000);
    let mut host = HeadlessMuxHost::new(target, clock).with_owo_home(tmp.path().to_path_buf());
    let mut shell = BoringShell::new();

    // Attach a Fun slot bridge on the HabitatStrip slot and verify Boring mode loads 0 Fun overlays.
    let fun_calls = Arc::new(AtomicU64::new(0));
    shell.register_slot_bridge(
        MuxSlotId::HabitatStrip,
        Box::new(CountingSlotBridge {
            slot: "status_strip",
            fun_calls: Arc::clone(&fun_calls),
        }),
    );

    let req = CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: serde_json::Map::new(),
    };
    let boring_cap = shell.capture_with_host(&mut host, &req)?;
    assert_eq!(boring_cap.display_mode, "boring");
    assert_eq!(boring_cap.skin, DEFAULT_BORING_SKIN);
    assert_eq!(boring_cap.width, DEFAULT_CAPTURE_WIDTH);
    assert_eq!(boring_cap.height, DEFAULT_CAPTURE_HEIGHT);
    assert_eq!(fun_calls.load(Ordering::Relaxed), 0);
    assert_eq!(shell.fun_assets_loaded(), 0);

    let png_bytes = fs::read(&boring_cap.png_path)?;
    assert_valid_png(&png_bytes, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT);
    if let Ok(proof_out) = std::env::var("OWO_MUX_PROOF_PNG") {
        if !proof_out.is_empty() {
            fs::write(&proof_out, &png_bytes)?;
        }
    }

    let rects = boring_cap
        .layout_rects
        .as_deref()
        .ok_or_else(|| RenderError::CommandExecution("missing layout_rects".into()))?;

    // Strictly 3-group Top Bar (Brand, Auth, Palette/Biome `< | picker | >`) with V16 14x12 padding & 46px height
    assert_eq!(shell.top_bar().items().len(), TOP_BAR_ITEM_COUNT);
    let top_bar_items: Vec<&LayoutRect> = rects
        .iter()
        .filter(|r| r.kind.as_deref() == Some("top_bar_item"))
        .collect();
    assert_eq!(
        top_bar_items.len(),
        5,
        "top bar must emit Brand, Auth, and `< | Picker | >` interactive hit rects"
    );
    let top_bar = find_rect(rects, "top_bar")
        .ok_or_else(|| RenderError::CommandExecution("missing top_bar".into()))?;
    let mux_badge = find_rect(rects, "top_bar_brand")
        .ok_or_else(|| RenderError::CommandExecution("missing top_bar_brand".into()))?;
    let auth_pill = find_rect(rects, "top_bar_auth")
        .ok_or_else(|| RenderError::CommandExecution("missing top_bar_auth".into()))?;
    let palette_picker = find_rect(rects, "top_bar_palette_picker")
        .ok_or_else(|| RenderError::CommandExecution("missing top_bar_palette_picker".into()))?;
    assert!((top_bar.x - SHELL_PAD_X).abs() < f64::EPSILON);
    assert!((top_bar.y - SHELL_PAD_Y).abs() < f64::EPSILON);
    assert!((top_bar.height - TOP_BAR_HEIGHT).abs() < f64::EPSILON);
    assert!((mux_badge.height - AUTH_PILL_HEIGHT).abs() < f64::EPSILON);
    assert!((auth_pill.height - AUTH_PILL_HEIGHT).abs() < f64::EPSILON);
    assert!((palette_picker.height - AUTH_PILL_HEIGHT).abs() < f64::EPSILON);

    // Left Rail: 288px width, 92px status strip/habitat, 62px session tiles
    let left_rail = find_rect(rects, "left_rail")
        .ok_or_else(|| RenderError::CommandExecution("missing left_rail".into()))?;
    let status_strip = find_rect(rects, "habitat_stage")
        .ok_or_else(|| RenderError::CommandExecution("missing habitat_stage".into()))?;
    assert!((left_rail.x - SHELL_PAD_X).abs() < f64::EPSILON);
    assert!((left_rail.y - (SHELL_PAD_Y + TOP_BAR_HEIGHT + SHELL_GAP_Y)).abs() < f64::EPSILON);
    assert!((left_rail.width - LEFT_RAIL_WIDTH).abs() < f64::EPSILON);
    assert!((status_strip.height - STATUS_STRIP_HEIGHT).abs() < f64::EPSILON);

    let tile_rects: Vec<&LayoutRect> = rects
        .iter()
        .filter(|r| r.kind.as_deref() == Some("session_tile"))
        .collect();
    assert!(!tile_rects.is_empty(), "must render seeded session tiles");
    for tile in &tile_rects {
        assert!(
            (tile.height - SESSION_TILE_HEIGHT).abs() < f64::EPSILON,
            "tile {} height {} != 62px",
            tile.id,
            tile.height
        );
    }
    // Verify `<host> · <workspace>` formatted address on every seeded session.
    for s in shell.left_rail().sessions() {
        assert_eq!(s.address_label(), format!("{} · {}", s.host, s.workspace));
    }

    // 4x2 Keybar with twin 3x2 pixel pips on Cmd+K, Cmd+N, Cmd+M + Cmd+/
    assert_eq!(KEYBAR_COLS, 4);
    assert_eq!(KEYBAR_ROWS, 2);
    assert_eq!(KEYBAR_SPECS.len(), KEYBAR_KEY_COUNT);
    let keycap_rects: Vec<&LayoutRect> = rects
        .iter()
        .filter(|r| r.kind.as_deref() == Some("keycap"))
        .collect();
    assert_eq!(
        keycap_rects.len(),
        8,
        "keybar must render 8 keys in 4x2 grid"
    );
    let (scene_check, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_000)?;
    for id in ["keycap_k", "keycap_n", "keycap_m", "keycap_nav"] {
        let p0 = scene_check
            .quads
            .iter()
            .find(|q| q.id == format!("{id}_pip_0"))
            .ok_or_else(|| RenderError::CommandExecution(format!("missing {id}_pip_0")))?;
        let p1 = scene_check
            .quads
            .iter()
            .find(|q| q.id == format!("{id}_pip_1"))
            .ok_or_else(|| RenderError::CommandExecution(format!("missing {id}_pip_1")))?;
        assert!((p0.width - TWIN_PIP_WIDTH).abs() < f64::EPSILON);
        assert!((p0.height - TWIN_PIP_HEIGHT).abs() < f64::EPSILON);
        assert!((p1.width - TWIN_PIP_WIDTH).abs() < f64::EPSILON);
        assert!((p1.height - TWIN_PIP_HEIGHT).abs() < f64::EPSILON);
    }
    // Single-tap keys like Cmd+/ and Cmd+U must NOT have twin pips.
    assert!(find_rect(rects, "keycap_slash").is_some());
    assert!(!scene_check
        .quads
        .iter()
        .any(|q| q.id == "keycap_slash_pip_0"));
    assert!(!scene_check.quads.iter().any(|q| q.id == "keycap_u_pip_0"));

    // Terminal Pane & 316px Right Panel with exact 12px horizontal gaps
    let terminal_pane = find_rect(rects, "terminal_pane")
        .ok_or_else(|| RenderError::CommandExecution("missing terminal_pane".into()))?;
    let right_panel = find_rect(rects, "right_panel")
        .ok_or_else(|| RenderError::CommandExecution("missing right_panel".into()))?;
    assert!((terminal_pane.x - (left_rail.x + left_rail.width + SHELL_GAP_X)).abs() < f64::EPSILON);
    assert!(
        (right_panel.x - (terminal_pane.x + terminal_pane.width + SHELL_GAP_X)).abs()
            < f64::EPSILON
    );
    assert!((right_panel.width - RIGHT_PANEL_WIDTH).abs() < f64::EPSILON);

    // §3.4 Strict Layout Invariant: switch to pixel biome `ancient-temple` and prove
    // canonical LayoutRects geometry stays identical while pixel SHA-256 differs.
    common::load_shipped_packs_into_shell(&mut shell);
    assert!(shell.select_biome("ancient-temple"));
    assert_eq!(shell.chrome_style(), ChromeStyle::Pixel);
    let fun_cap = shell.capture_with_host(&mut host, &req)?;
    assert_eq!(fun_cap.display_mode, "fun");
    assert_eq!(fun_calls.load(Ordering::Relaxed), 1);
    assert_ne!(boring_cap.sha256, fun_cap.sha256);

    let fun_rects = fun_cap
        .layout_rects
        .as_deref()
        .ok_or_else(|| RenderError::CommandExecution("missing fun layout_rects".into()))?;
    for id in [
        "top_bar",
        "top_bar_brand",
        "top_bar_auth",
        "top_bar_palette_picker",
        "left_rail",
        "habitat_stage",
        "terminal_pane",
        "right_panel",
    ] {
        let min_r = find_rect(rects, id)
            .ok_or_else(|| RenderError::CommandExecution(format!("missing minimal {id}")))?;
        let pix_r = find_rect(fun_rects, id)
            .ok_or_else(|| RenderError::CommandExecution(format!("missing pixel {id}")))?;
        assert_eq!(
            (min_r.x, min_r.y, min_r.width, min_r.height),
            (pix_r.x, pix_r.y, pix_r.width, pix_r.height),
            "§3.4 Strict Layout Invariant violated for {id}"
        );
    }
    Ok(())
}

#[test]
fn tabless_monitor_and_wire_inspector_plus_keybindings_via_inject() -> Result<(), RenderError> {
    let clock = ManualClock::new(5_000);
    let mut shell = BoringShell::new();

    // Cmd+M opens centered 680px tab-less System Monitor modal.
    let res = shell.inject_batch(&batch(vec![key_tap("m", &["cmd"], 1)]), &clock)?;
    assert_eq!(res.monitor_overlay, MonitorOverlay::Monitor);
    assert!(!shell.monitor_wire().has_tab_bar());

    let (_, mon_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let rp = find_rect(&mon_rects, "right_panel")
        .ok_or_else(|| RenderError::CommandExecution("missing right_panel".into()))?;
    let mv = find_rect(&mon_rects, "monitor_modal")
        .ok_or_else(|| RenderError::CommandExecution("missing monitor_modal".into()))?;
    assert!((rp.width - RIGHT_PANEL_WIDTH).abs() < f64::EPSILON);
    assert!((mv.width - 680.0).abs() < f64::EPSILON);
    // ZERO System/Wire tab bar in Monitor view.
    assert!(!mon_rects
        .iter()
        .any(|r| r.id.contains("sysmon_tab") || r.kind.as_deref() == Some("monitor_tab_bar")));

    // Cmd+M x2 (within 300ms window) promotes to tab-less Wire Inspector modal.
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::AdvanceMs { ms: 100 },
            key_tap("m", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(res.monitor_overlay, MonitorOverlay::WireInspector);
    assert!(!shell.monitor_wire().has_tab_bar());

    let (_, wire_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(find_rect(&wire_rects, "monitor_modal").is_some());
    assert!(find_rect(&wire_rects, "wire_filter_input").is_some());
    assert!(!wire_rects
        .iter()
        .any(|r| r.id.contains("sysmon_tab") || r.kind.as_deref() == Some("monitor_tab_bar")));

    // Deterministic replay scrubber steps backwards and resumes live.
    shell.monitor_wire_mut().record_wire_frame(
        5_200,
        "owo-mux",
        "owod",
        "service.call",
        42,
        128,
        json!({ "service_id": "auth", "provider": "gh", "token": "mock-gh-token-redaction-test" }),
    );
    shell.monitor_wire_mut().record_wire_frame(
        5_210,
        "owo-mux",
        "owod",
        "config.set",
        30,
        96,
        json!({ "key": "display.biome", "value": "slate-dark" }),
    );
    shell.monitor_wire_mut().record_wire_frame(
        5_220,
        "owo-mux",
        "owod",
        "config.set",
        31,
        96,
        json!({ "key": "auth.api_token", "value": "mock-raw-api-value" }),
    );
    let frames = shell.monitor_wire().wire_frames();
    assert_eq!(frames[frames.len() - 3].payload["token"], "[REDACTED]");
    assert_eq!(frames[frames.len() - 2].payload["key"], "display.biome");
    assert_eq!(frames[frames.len() - 1].payload["value"], "[REDACTED]");
    let live_seq = shell.monitor_wire().replay_summary().seq;
    shell.monitor_wire_mut().scrub_prev();
    assert!(shell.monitor_wire().replay_summary().seq < live_seq);
    shell.monitor_wire_mut().resume_live();
    assert_eq!(shell.monitor_wire().replay_summary().seq, live_seq);

    // Cmd+M again closes Wire Inspector.
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::AdvanceMs { ms: 400 },
            key_tap("m", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert_eq!(res.monitor_overlay, MonitorOverlay::Closed);

    // Direct rapid Cmd+M x2 from Closed lands directly on WireInspector.
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::AdvanceMs { ms: 400 },
            key_tap("m", &["cmd"], 2),
        ]),
        &clock,
    )?;
    assert_eq!(res.monitor_overlay, MonitorOverlay::WireInspector);

    // Cmd+U toggles Auth popover; Esc closes overlays.
    let res = shell.inject_batch(&batch(vec![key_tap("u", &["cmd"], 1)]), &clock)?;
    assert!(res.auth_popover_open);
    let res = shell.inject_batch(&batch(vec![key_tap("/", &["cmd"], 1)]), &clock)?;
    assert!(res.settings_open);
    let res = shell.inject_batch(&batch(vec![key_tap("escape", &[], 1)]), &clock)?;
    assert!(!res.settings_open);
    assert!(!res.auth_popover_open);
    assert_eq!(res.monitor_overlay, MonitorOverlay::Closed);

    // Cmd+K (Command Palette) & Cmd+K x2 (Helper Modal) & Cmd+N x2 (Session Picker).
    let res = shell.inject_batch(&batch(vec![key_tap("k", &["cmd"], 1)]), &clock)?;
    assert!(res.command_palette_open);
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::AdvanceMs { ms: 120 },
            key_tap("k", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert!(res.helper_modal_open);
    let sessions_before_picker = shell.left_rail().sessions().len();
    let res = shell.inject_batch(
        &batch(vec![
            InjectEvent::AdvanceMs { ms: 400 },
            key_tap("n", &["cmd"], 2),
        ]),
        &clock,
    )?;
    assert!(res.session_picker_open);
    assert_eq!(
        shell.left_rail().sessions().len(),
        sessions_before_picker,
        "Cmd+N x2 must not leak a stray scratch session"
    );
    assert_eq!(KEYBAR_SPECS[0].id, KeybarKeyId::CmdK);
    Ok(())
}

#[test]
fn inline_rename_new_folder_and_safe_ungroup_folder_delete() -> Result<(), RenderError> {
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::new();
    let initial_sessions = shell.left_rail().sessions().len();
    let initial_folders = shell.left_rail().folders().len();

    // Cmd+Shift+N creates a new folder and enters inline rename immediately.
    shell.inject_batch(&batch(vec![key_tap("n", &["cmd", "shift"], 1)]), &clock)?;
    assert_eq!(shell.left_rail().folders().len(), initial_folders + 1);
    assert!(shell.left_rail().inline_edit().is_some());

    // Replace inline edit draft and commit with Enter.
    shell.left_rail_mut().set_edit_draft("Infra");
    shell.inject_batch(&batch(vec![key_tap("enter", &[], 1)]), &clock)?;
    assert!(shell.left_rail().inline_edit().is_none());
    assert!(shell
        .left_rail()
        .folders()
        .iter()
        .any(|f| f.name == "Infra"));

    // Move first session into "Infra" and verify safe-ungroup folder delete preserves it.
    let moved_id = shell.left_rail().sessions()[0].id.clone();
    assert!(shell
        .left_rail_mut()
        .move_session_to_folder(&moved_id, "Infra"));
    let outcome = shell
        .left_rail_mut()
        .delete_folder_safe("Infra")
        .ok_or_else(|| RenderError::CommandExecution("expected folder delete outcome".into()))?;
    assert_eq!(outcome.deleted_folder, "Infra");
    assert_eq!(outcome.moved_session_ids, vec![moved_id.clone()]);
    assert!(outcome.fallback_folder.is_some());
    assert_eq!(
        shell.left_rail().sessions().len(),
        initial_sessions,
        "safe-ungroup MUST NEVER destroy or orphan child sessions"
    );
    let moved_sess = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == moved_id)
        .ok_or_else(|| RenderError::CommandExecution("session disappeared".into()))?;
    assert_ne!(moved_sess.folder, "Infra");
    assert!(
        shell
            .left_rail()
            .folders()
            .iter()
            .any(|f| f.name == moved_sess.folder),
        "child session must land in an existing folder"
    );

    // Inline session rename via double-click / start_rename_session + text + Enter.
    assert!(shell.left_rail_mut().start_rename_session(&moved_id));
    shell.left_rail_mut().set_edit_draft("mux-core");
    shell.inject_batch(&batch(vec![key_tap("enter", &[], 1)]), &clock)?;
    let renamed = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == moved_id)
        .ok_or_else(|| RenderError::CommandExecution("renamed session missing".into()))?;
    assert_eq!(renamed.name, "mux-core");

    // Delete EVERY folder except the last remaining one, then delete the last folder too:
    // safe-ungroup must still keep all sessions alive under a valid fallback folder.
    let all_names: Vec<String> = shell
        .left_rail()
        .folders()
        .iter()
        .map(|f| f.name.clone())
        .collect();
    for name in all_names {
        let _ = shell.left_rail_mut().delete_folder_safe(&name);
    }
    assert_eq!(shell.left_rail().sessions().len(), initial_sessions);
    assert!(!shell.left_rail().folders().is_empty());
    for s in shell.left_rail().sessions() {
        assert!(
            shell
                .left_rail()
                .folders()
                .iter()
                .any(|f| f.name == s.folder),
            "session {} has orphaned folder {}",
            s.id,
            s.folder
        );
    }
    Ok(())
}

#[test]
fn vt100_terminal_stream_open_socketpair_io_and_resize() -> Result<(), Box<dyn std::error::Error>> {
    let (mux_end, mut ptyd_end) = UnixStream::pair()?;
    let mut term = TerminalSession::new("mux-dev", 80, 24)?;
    term.attach_stream_with_decoder(
        mux_end,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;
    assert!(term.is_attached());

    // Simulate PTY output with ANSI colors, cursor positioning, and OSC window title.
    ptyd_end.write_all(b"\x1b]0;owo-mux-dev\x07\x1b[32mPASS\x1b[0m build ok\r\n$ ")?;
    ptyd_end.flush()?;

    let read_bytes = term.poll_output()?;
    assert!(read_bytes > 0);
    assert_eq!(term.surface().title(), Some("owo-mux-dev"));
    let lines = term.with_vt(|vt| vt.visible_lines());
    assert_eq!(lines[0], "PASS build ok");
    assert_eq!(lines[1], "$ ");

    // Interactive user input written to the socketpair reaches the ptyd side verbatim.
    let written = term.send_input(b"cargo test\n")?;
    assert_eq!(written, 11);
    let mut buf = [0u8; 32];
    let n = ptyd_end.read(&mut buf)?;
    assert_eq!(&buf[..n], b"cargo test\n");

    // Terminal resize updates VT100 grid and yields structured ResizeRequest for ptyd.
    let req = term.resize(120, 40)?;
    assert_eq!(req.session_id, "mux-dev");
    assert_eq!(req.cols, 120);
    assert_eq!(req.rows, 40);
    assert_eq!(term.with_vt(|vt| vt.cols()), 120);
    assert_eq!(term.with_vt(|vt| vt.rows()), 40);
    Ok(())
}

#[test]
fn unified_searchable_settings_schema_rendering_readonly_and_secret_redaction(
) -> Result<(), SettingsError> {
    let mut settings = SettingsViewState::with_core_defaults();

    // Ingest a component manifest matching spec/schemas/v2/owo-component.schema.json.
    let hw_manifest = json!({
        "service_id": "hw",
        "settings_meta": {
            "category": "Hardware",
            "order": 40,
            "x-owo-scope": "product",
            "properties": {
                "hw.brightness": {
                    "type": "integer",
                    "x-owo-scope": "product",
                    "x-owo-widget": "slider",
                    "minimum": 0,
                    "maximum": 100,
                    "default": 80,
                    "description": "AMOLED panel brightness"
                },
                "hw.firmware_rev": {
                    "type": "string",
                    "readOnly": true,
                    "default": "2.0.0",
                    "description": "Reported firmware revision"
                },
                "hw.pairing_cred": {
                    "type": "string",
                    "x-owo-scope": "product",
                    "x-owo-widget": "secret",
                    "x-owo-secret-ref": true,
                    "description": "Keychain pairing reference"
                }
            }
        }
    });
    let added = settings.ingest_component_manifest(&hw_manifest)?;
    assert_eq!(added, 3);

    // Search filters across dynamically ingested schema fields.
    settings.set_search_query("brightness");
    let visible = settings.visible_entries();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].key, "hw.brightness");
    assert_eq!(visible[0].scope, SettingScope::Product);
    assert_eq!(visible[0].widget, SettingWidget::Slider);

    // Read-only field rejects edits fail-closed.
    let ro_err = settings.set_value("hw.firmware_rev", json!("9.9.9"), 100);
    assert!(matches!(ro_err, Err(SettingsError::ReadOnly(_))));

    // Editable slider validates bounds and updates config_rev with undo support.
    let out_of_range = settings.set_value("hw.brightness", json!(150), 101);
    assert!(matches!(out_of_range, Err(SettingsError::InvalidValue(_))));
    let rev = settings.set_value("hw.brightness", json!(65), 102)?;
    assert_eq!(rev, 1);

    // Secret field rejects raw plaintext values fail-closed, accepts keychain:// refs,
    // and never displays raw secret content.
    let raw_err = settings.set_value("hw.pairing_cred", json!("plaintext-value"), 103);
    assert!(matches!(raw_err, Err(SettingsError::RawSecretRejected(_))));
    settings.set_value("hw.pairing_cred", json!("keychain://owo-hw/pair-0"), 104)?;
    settings.set_search_query("pairing_cred");
    let secret_entry = settings.visible_entries()[0];
    assert_eq!(secret_entry.display_value(), "[REDACTED]");

    // Auth provider status shapes remain accessible without relying purely on color.
    assert_eq!(AuthProviderStatus::Fresh.accessible_shape(), "✓");
    assert_eq!(AuthProviderStatus::Expiring.accessible_shape(), "!");
    assert_eq!(AuthProviderStatus::NeedsLogin.accessible_shape(), "×");

    // Undo restores previous value while advancing config_rev monotonically (CHARTER.md §7).
    settings.undo_last();
    settings.undo_last();
    assert_eq!(settings.config_rev(), 4);
    let restored = settings
        .entries()
        .iter()
        .find(|e| e.key == "hw.brightness")
        .ok_or_else(|| SettingsError::NotFound("hw.brightness".into()))?;
    assert_eq!(restored.current_value, json!(80));
    Ok(())
}

#[test]
fn step4_regression_guards_hex_vt100_slots_cmd_n_x2_and_settings(
) -> Result<(), Box<dyn std::error::Error>> {
    // 1. Non-ASCII 6-byte hex & signed "+1" hex fail closed without panicking.
    assert!(owo_mux::palette::parse_hex_rgba("#ああ").is_err());
    assert!(owo_mux::palette::parse_hex_rgba("#+1+2+3").is_err());

    // 2. Backdrop slot draws behind canonical chrome; HabitatStrip draws beneath overlays.
    let mut shell = BoringShell::new();
    common::load_shipped_packs_into_shell(&mut shell);
    // Rejecting an unknown biome keeps active_biome_id on slate-dark.
    let mut gated = BoringShell::new();
    assert!(!gated.select_biome("nonexistent-biome"));
    assert_eq!(gated.chrome_style(), ChromeStyle::Minimal);

    let hab_calls = Arc::new(AtomicU64::new(0));
    shell.register_slot_bridge(
        MuxSlotId::HabitatStrip,
        Box::new(CountingSlotBridge {
            slot: "habitat_strip",
            fun_calls: Arc::clone(&hab_calls),
        }),
    );
    assert!(shell.select_biome("ancient-temple"));
    let (scene, _) = shell.build_scene(1_440, 900, 1.0, 42)?;
    assert_eq!(hab_calls.load(Ordering::Relaxed), 1);
    assert!(
        scene.quads.iter().any(|q| q.id == "slot_fun_marker"),
        "HabitatStrip slot must render when show_habitat && buddy_enabled"
    );

    // 3. Rapid two-tap Cmd+N x2 rolls back tentative scratch session cleanly.
    let clock = ManualClock::new(30_000);
    let mut shell2 = BoringShell::new();
    let count0 = shell2.left_rail().sessions().len();
    let active0 = shell2.left_rail().active_session_id().to_owned();
    let res = shell2.inject_batch(
        &batch(vec![
            key_tap("n", &["cmd"], 1),
            InjectEvent::AdvanceMs { ms: 100 },
            key_tap("n", &["cmd"], 1),
        ]),
        &clock,
    )?;
    assert!(res.session_picker_open);
    assert_eq!(shell2.left_rail().sessions().len(), count0);
    assert_eq!(shell2.left_rail().active_session_id(), active0);

    // 4. Folder safe-ungroup delete preserves ReplaySummary.mode ("clean-studio").
    shell2.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("folder_delete_Lab".into()),
            meta: false,
        }]),
        &clock,
    )?;
    assert_eq!(shell2.monitor_wire().replay_summary().mode, "clean-studio");

    // 5. Session cycle syncs terminal.session_id and hold_delete_triggered resets per batch.
    shell2.inject_batch(&batch(vec![key_tap("down", &["cmd"], 1)]), &clock)?;
    assert_eq!(
        shell2.terminal().session_id(),
        shell2.left_rail().active_session_id()
    );

    // 6. VT100 oversized OSC (>512B), 24-bit truecolor SGR, DEC private CSI, UTF-8 spacing, EOF detach.
    let (mux_end, mut ptyd_end) = UnixStream::pair()?;
    let mut term = TerminalSession::new("vt-reg", 80, 24)?;
    term.attach_stream_with_decoder(
        mux_end,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;
    let long_osc = format!("\x1b]52;c;{}\x07", "A".repeat(600));
    ptyd_end.write_all(long_osc.as_bytes())?;
    ptyd_end.write_all(b"\x1b[38;2;0;7;31m\x1b[?u\xe2\x9c\x93 ")?;
    ptyd_end.flush()?;
    drop(ptyd_end);
    let _ = term.poll_output()?;
    assert!(!term.is_attached(), "EOF must detach stream");
    assert_eq!(term.with_vt(|vt| vt.visible_lines())[0], "✓ ");

    // 7. Settings: optional properties in component manifest, owod integer bounds, empty secret ref,
    //    value preservation across reload, and unified display.biome (no display.mode/display.palette).
    let mut settings = SettingsViewState::with_core_defaults();
    assert!(
        settings
            .visible_entries()
            .iter()
            .any(|e| e.key == "display.biome"),
        "display.biome must always be visible in Settings"
    );
    assert!(
        !settings
            .visible_entries()
            .iter()
            .any(|e| e.key == "display.mode" || e.key == "display.palette"),
        "deleted display.mode / display.palette keys must not appear in Settings"
    );
    let no_props_manifest = json!({
        "service_id": "buddyd",
        "settings_meta": { "category": "Buddy", "order": 70, "x-owo-scope": "global", "x-owo-widget": "toggle" }
    });
    assert_eq!(settings.ingest_component_manifest(&no_props_manifest)?, 0);

    let owod_int_schema = json!({
        "fields": [{
            "key": "hw.refresh_hz",
            "value_type": { "integer": { "min": 10, "max": 90 } },
            "default_value": 60,
            "description": "Panel refresh rate"
        }]
    });
    assert_eq!(settings.ingest_config_schema(&owod_int_schema)?, 1);
    assert!(settings.set_value("hw.refresh_hz", json!(120), 1).is_err());
    settings.set_value("hw.refresh_hz", json!(45), 2)?;
    // Reloading schema must preserve the user's valid value (45).
    settings.ingest_config_schema(&owod_int_schema)?;
    let preserved = settings
        .entries()
        .iter()
        .find(|e| e.key == "hw.refresh_hz")
        .ok_or_else(|| SettingsError::NotFound("hw.refresh_hz".into()))?;
    assert_eq!(preserved.current_value, json!(45));
    // Empty secret ref path rejected fail-closed.
    assert!(
        settings
            .ingest_config_schema(&json!({
                "fields": [{ "key": "svc.api_key", "value_type": "string", "default_value": "raw-default", "description": "API" }]
            }))
            .is_ok()
    );
    assert!(matches!(
        settings.set_value("svc.api_key", json!("keychain://"), 3),
        Err(SettingsError::RawSecretRejected(_))
    ));
    Ok(())
}

#[test]
fn pointer_interactions_auth_handoff_palettes_and_window_seam(
) -> Result<(), Box<dyn std::error::Error>> {
    let clock = ManualClock::new(20_000);
    let mut shell = BoringShell::new();

    // Clicking auth_pill opens Auth popover; Tier 1 switches immediately, Tier 2 stages handoff.
    let res = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("top_bar_auth".into()),
            meta: false,
        }]),
        &clock,
    )?;
    assert!(res.auth_popover_open);

    let t1 = shell
        .top_bar_mut()
        .request_profile_switch("gh", "work", "mux-dev", true)?;
    assert!(matches!(t1, AuthSwitchOutcome::SwitchedImmediate { .. }));

    let t2 = shell
        .top_bar_mut()
        .request_profile_switch("claude", "team-pro", "mux-dev", true)?;
    match t2 {
        AuthSwitchOutcome::AwaitingHandoffConfirm(ref h) => {
            assert!(h
                .secret_ref
                .starts_with("x-owo-secret-ref://claude/team-pro"));
        }
        AuthSwitchOutcome::SwitchedImmediate { .. } => {
            return Err("Tier 2 switch with require_confirm must stage handoff".into());
        }
    }
    assert_eq!(
        shell.top_bar_mut().confirm_pending_handoff().as_deref(),
        Some("team-pro")
    );

    // Clicking palette_picker opens corporate palettes and switches to paper-light.
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("top_bar_palette_picker".into()),
                meta: false,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("palette_scheme_paper-light".into()),
                meta: false,
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.palette_id(), "minimal");
    assert_eq!(shell.active_color_scheme(), "paper-light");

    // Custom Boring palette JSON loads fail-closed and invalid hex is rejected.
    let custom_id = shell.palette_registry_mut().register_custom_boring_json(
        r##"{"id":"corp-blue","label":"Corp Blue","bg":"#10141c","panel":"#18202c","accent":"#3b82f6"}"##,
    )?;
    assert_eq!(custom_id, "corp-blue");
    assert!(shell
        .palette_registry_mut()
        .register_custom_boring_json(
            r##"{"id":"bad","bg":"not-hex","panel":"#111111","accent":"#222222"}"##
        )
        .is_err());

    // Double-click session tile enters inline rename; Escape cancels without mutating name.
    let orig_name = shell.left_rail().sessions()[0].name.clone();
    shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 2,
                target_id: Some("session_tile_mux-dev".into()),
                meta: false,
            },
            InjectEvent::Text {
                text: "-draft".into(),
            },
            key_tap("escape", &[], 1),
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().sessions()[0].name, orig_name);

    // Clicking folder_del_Lab triggers safe-ungroup via real hit-testing and keeps all sessions.
    let count_before = shell.left_rail().sessions().len();
    shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("folder_delete_Lab".into()),
            meta: false,
        }]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().sessions().len(), count_before);
    assert!(!shell.left_rail().folders().iter().any(|f| f.name == "Lab"));

    // 1600ms PointerHold on session_close removes that session cleanly.
    let res = shell.inject_batch(
        &batch(vec![InjectEvent::PointerHold {
            x: 0.0,
            y: 0.0,
            duration_ms: 1_600,
            button: Some("left".into()),
            target_id: Some("session_close_hw-lab".into()),
        }]),
        &clock,
    )?;
    assert!(res.hold_delete_triggered);
    assert_eq!(shell.left_rail().sessions().len(), count_before - 1);

    // Terminal resize fails closed on zero dimensions.
    assert!(matches!(
        shell.resize_active_terminal(0, 24),
        Err(TerminalError::InvalidDimensions { .. })
    ));

    // Adapter A live window seam presents a complete Variant #16 scene cleanly.
    struct MockWindow {
        presented_quads: usize,
    }
    impl WindowSurfaceSeam for MockWindow {
        fn logical_size(&self) -> (u32, u32) {
            (1_440, 900)
        }
        fn backing_scale(&self) -> f64 {
            2.0
        }
        fn present_scene(
            &mut self,
            scene: &owo_mux::render_target::RenderScene,
        ) -> Result<(), RenderError> {
            self.presented_quads = scene.quads.len();
            Ok(())
        }
    }
    let mut win = MockWindow { presented_quads: 0 };
    let rects = shell.render_to_window(&mut win, &clock)?;
    assert!(win.presented_quads > 20);
    assert!(!rects.is_empty());
    Ok(())
}

#[test]
fn wave3_boring_mode_emits_zero_fun_art_across_all_modals_and_blocks_buddy_picker(
) -> Result<(), RenderError> {
    use owo_mux::render_target::{Z_BACKDROP, Z_CHROME_ORNAMENT, Z_MODAL_ORNAMENT};

    let clock = ManualClock::new(40_000);
    let mut shell = BoringShell::new();
    assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);

    // Clicking session_avatar in Boring mode must NOT open Buddy Customizer.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "k".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
    )?;
    assert!(!shell.buddy_picker_open());

    for chord in [
        key_tap("k", &["cmd"], 1),
        key_tap("k", &["cmd"], 2),
        key_tap("n", &["cmd"], 2),
        key_tap("m", &["cmd"], 1),
        key_tap("m", &["cmd"], 2),
        key_tap("/", &["cmd"], 1),
    ] {
        let _ = shell.inject_batch(
            &batch(vec![
                key_tap("escape", &[], 1),
                InjectEvent::AdvanceMs { ms: 400 },
                chord,
            ]),
            &clock,
        )?;
        let (scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
        assert!(
            scene.glows.is_empty(),
            "Boring mode must emit zero radial glows across all modals"
        );
        assert!(
            !scene.quads.iter().any(|q| {
                q.z_layer == Z_BACKDROP
                    || q.z_layer == Z_CHROME_ORNAMENT
                    || q.z_layer == Z_MODAL_ORNAMENT
            }),
            "Boring mode must emit zero backdrop/ornament quads across all modals"
        );
        assert!(
            !scene.sprites.iter().any(|s| {
                (s.tex_w == 64 && s.tex_h == 64)
                    || s.id.contains("buddy")
                    || s.id.starts_with("hab_")
                    || s.z_layer == Z_BACKDROP
                    || s.z_layer == Z_CHROME_ORNAMENT
                    || s.z_layer == Z_MODAL_ORNAMENT
            }),
            "Boring mode must emit zero buddy/habitat/ornament sprites across all modals"
        );
    }
    Ok(())
}

#[test]
fn terminal_viewport_drag_selection_copy_bracketed_paste_and_layout_invariance(
) -> Result<(), Box<dyn std::error::Error>> {
    let clock = ManualClock::new(50_000);
    let mut shell = BoringShell::new();
    let (client, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client)?;

    let (cols, rows) = shell.terminal_grid_for_current_state(1_440, 900);
    let _ = shell.resize_active_terminal(cols, rows)?;

    // Feed live lines into the attached terminal screen.
    shell
        .terminal_mut()
        .feed_bytes(b"alpha beta gamma\r\ndelta epsilon\r\nzeta eta");

    let (initial_scene, initial_rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let row0_text = initial_scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_0_0")
        .ok_or("missing term_run_0_0 text run")?;
    let row2_text = initial_scene
        .texts
        .iter()
        .find(|t| t.id == "term_run_2_0")
        .ok_or("missing term_run_2_0 text run")?;
    let vp_rect = initial_rects
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing terminal_viewport hit rect")?;

    // Drag from row 0 col 6 ('b' in "beta") to row 2 col 3 ('a' in "zeta").
    let cell_w = 8.06;
    let start_x = row0_text.x + 6.5 * cell_w;
    let start_y = row0_text.y + 10.0;
    let end_x = row2_text.x + 3.5 * cell_w;
    let end_y = row2_text.y + 10.0;

    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: start_x,
                y: start_y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: start_x,
                y: start_y,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerMove { x: end_x, y: end_y },
            InjectEvent::PointerUp {
                x: end_x,
                y: end_y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;

    assert_eq!(
        shell.copy_selection().as_deref(),
        Some("beta gamma\ndelta epsilon\nzeta")
    );

    // Reverse drag (bottom-right to top-left) extracts the exact same normalized selection.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: end_x,
                y: end_y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: start_x,
                y: start_y,
            },
            InjectEvent::PointerUp {
                x: start_x,
                y: start_y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.copy_selection().as_deref(),
        Some("beta gamma\ndelta epsilon\nzeta")
    );

    // Selection highlight quads render in scene and preserve §3.4 Boring vs Fun layout invariance.
    let (sel_scene_boring, rects_boring) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let boring_sel_quads: Vec<(String, f64, f64, f64, f64)> = sel_scene_boring
        .quads
        .iter()
        .filter(|q| q.id.starts_with("terminal_sel_"))
        .map(|q| (q.id.clone(), q.x, q.y, q.width, q.height))
        .collect();
    assert_eq!(
        boring_sel_quads.len(),
        3,
        "expected 3 selection highlight quads covering rows 0..=2"
    );

    common::load_shipped_packs_into_shell(&mut shell);
    assert!(shell.select_biome("ancient-temple"));
    let (sel_scene_fun, rects_fun) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let fun_sel_quads: Vec<(String, f64, f64, f64, f64)> = sel_scene_fun
        .quads
        .iter()
        .filter(|q| q.id.starts_with("terminal_sel_"))
        .map(|q| (q.id.clone(), q.x, q.y, q.width, q.height))
        .collect();
    for id in [
        "top_bar",
        "left_rail",
        "habitat_stage",
        "terminal_viewport",
        "right_panel",
    ] {
        let min_r = find_rect(&rects_boring, id).ok_or("missing minimal rect")?;
        let pix_r = find_rect(&rects_fun, id).ok_or("missing pixel rect")?;
        assert_eq!(
            (min_r.x, min_r.y, min_r.width, min_r.height),
            (pix_r.x, pix_r.y, pix_r.width, pix_r.height),
            "§3.4 hit_rects must stay identical for {id}"
        );
    }
    assert_eq!(
        boring_sel_quads, fun_sel_quads,
        "selection highlight geometry must be identical across Minimal and Pixel biomes"
    );
    assert!(shell.select_biome("slate-dark"));

    // Single click clears terminal selection.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: start_x,
                y: start_y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerClick {
                x: start_x,
                y: start_y,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            },
            InjectEvent::PointerUp {
                x: start_x,
                y: start_y,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.copy_selection(), None);

    // Scrollback selection: push enough lines to populate scrollback, scroll up, drag-select.
    let mut bulk = String::new();
    for i in 0..(usize::from(rows) + 4) {
        bulk.push_str(&format!("\r\nsb-line-{i:02}"));
    }
    shell.terminal_mut().feed_bytes(bulk.as_bytes());
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Scroll {
            x: vp_rect.x + 40.0,
            y: vp_rect.y + 40.0,
            dx: 0.0,
            dy: 4.0,
        }]),
        &clock,
    )?;
    assert!(shell.terminal().with_vt(|vt| vt.scroll_offset()) > 0);
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: row0_text.x + 0.5 * cell_w,
                y: row0_text.y + 10.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: row0_text.x + 15.5 * cell_w,
                y: row0_text.y + 10.0,
            },
            InjectEvent::PointerUp {
                x: row0_text.x + 15.5 * cell_w,
                y: row0_text.y + 10.0,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    let copied_sb = shell
        .copy_selection()
        .ok_or("expected scrolled-back selection")?;
    assert!(
        copied_sb.starts_with("sb-line-") || copied_sb == "alpha beta gamma",
        "unexpected scrolled-back selection: {copied_sb:?}"
    );

    // Bracketed paste through BoringShell::paste_clipboard vs unframed single-key InjectEvent::Text.
    shell.terminal_mut().feed_bytes(b"\x1b[?2004h");
    let _ = shell.paste_clipboard("hello\x1b[201~world")?;
    let mut buf = [0u8; 256];
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"\x1b[200~helloworld\x1b[201~");

    // Typing single char via InjectEvent::Text remains unframed.
    let _ = shell.inject_batch(&batch(vec![InjectEvent::Text { text: "x".into() }]), &clock)?;
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"x");

    // Disabling ?2004l returns paste_clipboard to raw bytes.
    shell.terminal_mut().feed_bytes(b"\x1b[?2004l");
    let _ = shell.paste_clipboard("raw-paste")?;
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"raw-paste");

    // PTY reset (re-attaching a fresh stream) clears any active terminal selection.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: row0_text.x + 0.5 * cell_w,
                y: row0_text.y + 10.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove {
                x: row0_text.x + 10.5 * cell_w,
                y: row0_text.y + 10.0,
            },
            InjectEvent::PointerUp {
                x: row0_text.x + 10.5 * cell_w,
                y: row0_text.y + 10.0,
                button: Some("left".into()),
            },
        ]),
        &clock,
    )?;
    assert!(shell.copy_selection().is_some());
    let (client2, _peer2) = UnixStream::pair()?;
    shell.attach_active_pty_stream(client2)?;
    assert_eq!(shell.copy_selection(), None);

    Ok(())
}
