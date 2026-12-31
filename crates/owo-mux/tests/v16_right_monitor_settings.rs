//! TDD integration tests for Variant `#16` Wave 2D:
//! - Right Panel (Tickets + Biome-Overgrown Ticket Detail Modal, Speak Floating Pill + 4 Transcripts
//!   with `speak_insert_<idx>`, Files + Inline Preview, Contextual Agent mode)
//! - Biome-Overgrown System Monitor (`Cmd+M`)
//! - Biome-Overgrown Control Plane Wire Inspector (`Cmd+M x2`)
//! - Biome-Overgrown Unified Settings (`Cmd+/`, `reduce_motion`, `Undo`, snapshot rollback, segmented controls)
//!
//! (`OwO-Workshop/owo-core-v2#64`, `#76`).

mod common;

use owo_ctl::{InjectBatchParams, InjectEvent, LayoutRect};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::headless::encode_rgba_png;
use owo_mux::monitor_wire::MonitorWireState;
use owo_mux::palette::PaletteRegistry;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MetalOffscreenTarget, MuxRenderTarget, RenderScene, DEFAULT_CAPTURE_HEIGHT,
    DEFAULT_CAPTURE_WIDTH, Z_MODAL, Z_MODAL_ORNAMENT, Z_MODAL_SCRIM, Z_PANEL,
};
use owo_mux::right_panel::{RightPanelState, RightPanelTab, SpeakStatus};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::settings_view::{SettingWidget, SettingsError, SettingsViewState};
use owo_mux::shell::{BoringShell, LivePluginSlot, LiveRemoteHostSlot, PtyShellAction};
use owo_mux::ChromeStyle;
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn assert_valid_png(bytes: &[u8]) {
    assert!(bytes.len() > 33, "PNG too small: {} bytes", bytes.len());
    assert_eq!(
        &bytes[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );
}

fn count_matching_pixels(
    frame: &owo_mux::render_target::RenderedFrame,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    pred: impl Fn(ColorRgba) -> bool,
) -> usize {
    let mut hits = 0usize;
    for y in y0..y1.min(frame.height) {
        for x in x0..x1.min(frame.width) {
            if let Some(px) = frame.pixel_at(x, y) {
                if pred(px) {
                    hits += 1;
                }
            }
        }
    }
    hits
}

fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
    rects.iter().rev().find(|r| r.id == id)
}

fn has_modal_ornaments(scene: &RenderScene) -> bool {
    scene.sprites.iter().any(|s| s.z_layer == Z_MODAL_ORNAMENT)
        || scene.quads.iter().any(|q| q.z_layer == Z_MODAL_ORNAMENT)
        || scene.glows.iter().any(|g| g.z_layer == Z_MODAL_ORNAMENT)
}

#[test]
fn right_panel_tickets_tab_and_overgrown_ticket_detail_modal() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = common::registry_with_shipped_biomes();
    let fun = reg.resolve("ancient-temple");
    let boring = reg.resolve("slate-dark");

    let mut panel = RightPanelState::default_seeded();
    panel.set_tab(RightPanelTab::Tickets);

    // 1. Fun Tickets tab: .v16-frame, PxIcon tabs, ACTIVE TICKETS / 3 ITEMS, #140/#141/#139, biome status pips.
    let mut scene = RenderScene::new(
        340,
        840,
        2.0,
        fun.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut hits = Vec::new();
    panel.append_right_panel_scene(8.0, 8.0, 316.0, 820.0, &fun, &mut scene, &mut hits);

    let panel_quad = scene
        .quads
        .iter()
        .find(|q| q.id == "right_panel")
        .ok_or("missing right_panel quad")?;
    assert_eq!(panel_quad.z_layer, Z_PANEL);
    assert!(
        panel_quad.outer_outline_color.is_some() && panel_quad.bevel_top_left.is_some(),
        "expected SceneQuad::v16_frame chrome in Fun mode"
    );
    assert!(find_rect(&hits, "right_tab_tickets").is_some());
    assert!(find_rect(&hits, "right_tab_speak").is_some());
    assert!(find_rect(&hits, "right_tab_files").is_some());
    assert!(scene
        .sprites
        .iter()
        .any(|s| s.id == "right_tab_tickets_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "right_tab_speak_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "right_tab_files_icon"));
    assert!(scene.texts.iter().any(|t| t.text == "Tickets"));
    assert!(scene.texts.iter().any(|t| t.text == "Speak"));
    assert!(scene.texts.iter().any(|t| t.text == "Artifacts"));
    assert!(!scene.texts.iter().any(|t| t.text == "Files"));
    assert_eq!(RightPanelTab::Files.label(), "Artifacts");
    assert!(scene.texts.iter().any(|t| t.text == "ACTIVE TICKETS"));
    assert!(scene.texts.iter().any(|t| t.text == "3 ITEMS"));
    assert!(find_rect(&hits, "right_ticket_fold_0").is_some());
    assert!(find_rect(&hits, "right_ticket_fold_1").is_some());
    assert!(find_rect(&hits, "right_ticket_fold_2").is_some());
    assert!(find_rect(&hits, "right_ticket_detail_0").is_some());
    assert!(scene
        .sprites
        .iter()
        .any(|s| s.id == "right_ticket_fold_0_chevron"));
    assert!(!scene.sprites.iter().any(|s| s.id.contains("_pip")));
    assert!(!scene.texts.iter().any(|t| t.text == "#140"));
    assert!(!scene.texts.iter().any(|t| t.text == "in_progress"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text.contains("Warm launchd peer")));

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    let tab_text_px = count_matching_pixels(&frame, 24, 24, 620, 92, |px| {
        px == fun.tokens.accent || px == fun.tokens.muted || px == fun.tokens.text
    });
    assert!(tab_text_px > 40, "expected crisp tab icons & glyphs");

    // 2. Ticket Detail Modal in Fun mode (Z_MODAL_SCRIM + Z_MODAL + Z_MODAL_ORNAMENT).
    assert!(panel.open_ticket_by_id("#140"));
    assert_eq!(panel.open_ticket_idx, Some(0));
    let mut modal_scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        fun.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut modal_hits = Vec::new();
    panel.append_ticket_detail_modal(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &fun,
        &mut modal_scene,
        &mut modal_hits,
    );
    assert!(modal_scene
        .quads
        .iter()
        .any(|q| q.id == "ticket_modal_scrim" && q.z_layer == Z_MODAL_SCRIM));
    assert!(modal_scene
        .quads
        .iter()
        .any(|q| q.id == "ticket_detail_modal" && q.z_layer == Z_MODAL));
    assert!(
        has_modal_ornaments(&modal_scene),
        "Fun Ticket Detail Modal must emit Z_MODAL_ORNAMENT biome ornaments"
    );
    assert!(find_rect(&modal_hits, "ticket_modal_close").is_some());
    assert!(find_rect(&modal_hits, "ticket_modal_open_github").is_some());
    assert!(modal_scene
        .texts
        .iter()
        .any(|t| t.text.contains("#140 WARM LAUNCHD PEER HANDOFF")));
    assert!(modal_scene
        .texts
        .iter()
        .any(|t| t.text == "OwO-Workshop/owo-spec"));
    assert!(modal_scene
        .texts
        .iter()
        .any(|t| t.text.contains("LOCAL_PEERTOKEN")));
    let modal_frame = target.render_frame(&modal_scene)?;
    assert!(modal_frame.has_non_empty_pixels());

    // 3. Boring mode Ticket Detail Modal emits zero Z_MODAL_ORNAMENT.
    let mut boring_modal = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        boring.tokens.bg,
        "clean-studio",
        ChromeStyle::Minimal,
    );
    let mut boring_hits = Vec::new();
    panel.append_ticket_detail_modal(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &boring,
        &mut boring_modal,
        &mut boring_hits,
    );
    assert!(
        !has_modal_ornaments(&boring_modal),
        "Boring mode must emit zero modal ornaments"
    );
    panel.close_ticket();
    assert_eq!(panel.open_ticket_idx, None);

    Ok(())
}

#[test]
fn right_panel_speak_pill_waveforms_and_4_transcripts_with_insert_targets() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = common::registry_with_shipped_biomes();
    let catalog = common::catalog_with_shipped_buddies();
    let fun = reg.resolve("ancient-temple");
    let boring = reg.resolve("slate-dark");

    let mut panel = RightPanelState::default_seeded();
    panel.set_tab(RightPanelTab::Speak);

    // Fun mode idle: OWO SPEAK + READY + Dictate & Meeting buttons (zero buddy sprite) + 4 transcripts.
    let mut fun_scene = RenderScene::new(
        340,
        840,
        2.0,
        fun.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut fun_hits = Vec::new();
    panel.append_right_panel_scene_with_catalog(
        8.0,
        8.0,
        316.0,
        820.0,
        &fun,
        &catalog,
        &mut fun_scene,
        &mut fun_hits,
    );

    assert!(fun_scene.texts.iter().any(|t| t.text == "OWO SPEAK"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "READY"));
    assert!(
        !fun_scene
            .sprites
            .iter()
            .any(|s| s.id == "right_speak_pill_buddy"),
        "Speak tab must not render the little buddy preview"
    );
    assert!(fun_scene
        .quads
        .iter()
        .any(|q| q.id == "right_speak_dictate_btn"));
    assert!(fun_scene
        .quads
        .iter()
        .any(|q| q.id == "right_speak_meeting_btn"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "Dictate"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "Meeting"));
    assert!(find_rect(&fun_hits, "right_speak_dictate_btn").is_some());
    assert!(find_rect(&fun_hits, "right_speak_meeting_btn").is_some());
    assert!(fun_scene
        .texts
        .iter()
        .any(|t| t.text == "OWO SPEAK TRANSCRIPTS"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "4 RECENT"));
    for idx in 0..4 {
        assert!(
            find_rect(&fun_hits, &format!("speak_insert_{idx}")).is_some(),
            "missing speak_insert_{idx} hit target"
        );
        assert!(
            fun_scene
                .sprites
                .iter()
                .any(|s| s.id == format!("right_dict_{idx}_mic")),
            "missing mic icon on transcript {idx}"
        );
    }
    let fun_frame = target.render_frame(&fun_scene)?;
    let fun_png = encode_rgba_png(fun_frame.width, fun_frame.height, &fun_frame.rgba_pixels)?;
    assert_valid_png(&fun_png);

    // Boring mode Listening + active meeting: LISTENING/MEETING + Stop Dictate & Stop Meeting labels.
    panel.speak_status = SpeakStatus::Listening;
    panel.speak_meeting_active = true;
    let mut boring_scene = RenderScene::new(
        340,
        840,
        2.0,
        boring.tokens.bg,
        "clean-studio",
        ChromeStyle::Minimal,
    );
    let mut boring_hits = Vec::new();
    panel.append_right_panel_scene(
        8.0,
        8.0,
        316.0,
        820.0,
        &boring,
        &mut boring_scene,
        &mut boring_hits,
    );
    assert!(boring_scene.texts.iter().any(|t| t.text == "MEETING"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "Stop Dictate"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "Stop Meeting"));
    assert!(find_rect(&boring_hits, "right_speak_dictate_btn").is_some());
    assert!(find_rect(&boring_hits, "right_speak_meeting_btn").is_some());
    assert!(find_rect(&boring_hits, "speak_insert_0").is_some());
    let boring_frame = target.render_frame(&boring_scene)?;
    assert!(boring_frame.has_non_empty_pixels());

    Ok(())
}

#[test]
fn right_panel_files_tab_preview_and_contextual_agent_mode() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = common::registry_with_shipped_biomes();
    let fun = reg.resolve("ancient-temple");

    let mut panel = RightPanelState::default_seeded();
    panel.set_tab(RightPanelTab::Files);
    panel.select_artifact(1);

    let mut scene = RenderScene::new(
        340,
        840,
        2.0,
        fun.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut hits = Vec::new();
    panel.append_right_panel_scene(8.0, 8.0, 316.0, 820.0, &fun, &mut scene, &mut hits);

    assert!(scene.texts.iter().any(|t| t.text == "ARTIFACTS"));
    assert!(scene.texts.iter().any(|t| t.text == "3 ITEMS"));
    assert!(scene.texts.iter().any(|t| t.text == "plan.md"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text.contains("critique-") || t.text.contains("digest.md")));
    assert!(scene.texts.iter().any(|t| t.text.contains("0xProto Font")));
    assert!(scene.texts.iter().any(|t| t.text == "Plan"));
    assert!(scene.texts.iter().any(|t| t.text == "Design Audit"));
    assert!(scene.texts.iter().any(|t| t.text == "Tokens"));
    assert!(scene.texts.iter().any(|t| t.text == "2m ago"));
    assert!(scene.texts.iter().any(|t| t.text == "just now"));
    assert!(scene.texts.iter().any(|t| t.text == "5m ago"));
    assert!(find_rect(&hits, "right_artifact_0").is_some());
    assert!(find_rect(&hits, "right_artifact_1").is_some());
    assert!(find_rect(&hits, "right_artifact_2").is_some());
    assert!(find_rect(&hits, "right_artifact_preview").is_some());
    assert!(scene
        .sprites
        .iter()
        .any(|s| s.id == "right_artifact_0_icon"));

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);

    Ok(())
}

#[test]
fn overgrown_monitor_modal_renders_cores_ram_ssd_pace_7_daemons_and_ornaments() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = common::registry_with_shipped_biomes();
    let fun = reg.resolve("ancient-temple");
    let boring = reg.resolve("slate-dark");

    let mut mw = MonitorWireState::new();
    assert!(!mw.has_tab_bar(), "Monitor must remain strictly tab-less");
    let daemon_names: Vec<String> = mw
        .snapshot()
        .daemons
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(
        daemon_names,
        [
            "owod",
            "owo-ptyd",
            "owo-authd",
            "owo-buddyd",
            "owo-hw-broker",
            "owo-speak",
            "owo-macros",
        ],
        "MonitorSnapshot must match exact 7-daemon baseline order"
    );

    mw.on_cmd_m(false);
    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        fun.tokens.bg,
        &fun.skin,
        fun.chrome_style,
    );
    let mut hits = Vec::new();
    mw.append_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &fun,
        &mut scene,
        &mut hits,
    );

    let modal_rect = find_rect(&hits, "monitor_modal").ok_or("missing monitor_modal rect")?;
    assert!((modal_rect.width - 680.0).abs() < 1.0);
    assert!(find_rect(&hits, "monitor_close").is_some());
    assert!(scene
        .quads
        .iter()
        .any(|q| q.id == "monitor_scrim" && q.z_layer == Z_MODAL_SCRIM));
    assert!(scene
        .quads
        .iter()
        .any(|q| q.id == "monitor_modal" && q.z_layer == Z_MODAL));
    assert!(
        has_modal_ornaments(&scene),
        "Fun System Monitor must emit Z_MODAL_ORNAMENT biome ornaments"
    );
    assert!(scene.sprites.iter().any(|s| s.id == "monitor_modal_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "monitor_close_icon"));
    assert!(scene.texts.iter().any(|t| t.text == "SYSTEM MONITOR"));
    assert!(scene.texts.iter().any(|t| t.text == "COMPUTE & MEMORY"));
    assert!(scene.texts.iter().any(|t| t.text == "CPU 18% | 8 CORES"));
    assert!(scene.texts.iter().any(|t| t.text == "22.4 / 64 GB"));
    assert!(scene.texts.iter().any(|t| t.text == "External SSD"));
    assert!(scene.texts.iter().any(|t| t.text == "612 GB / 1.8 TB"));
    assert!(scene.texts.iter().any(|t| t.text == "System SSD"));
    assert!(scene.texts.iter().any(|t| t.text == "148 / 228 GB"));
    assert!(scene.texts.iter().any(|t| t.text == "AGENT CONTEXT & PACE"));
    assert!(scene.texts.iter().any(|t| t.text == "OWO-MUX · CLAUDE"));
    assert!(scene.texts.iter().any(|t| t.text == "5H PACE"));
    assert!(scene.texts.iter().any(|t| t.text == "7D PACE"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "SYSTEM HEALTH & VERSIONS"));
    assert!(scene.texts.iter().any(|t| t.text == "7 / 7 ONLINE"));
    for name in &daemon_names {
        assert!(
            scene.texts.iter().any(|t| t.text == *name),
            "missing daemon row {name}"
        );
    }
    for idx in 0..8 {
        assert!(scene.texts.iter().any(|t| t.text == format!("C{idx}")));
    }

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    let bar_pixels = count_matching_pixels(&frame, 760, 140, 2120, 1420, |px| {
        px == fun.tokens.ok || px == fun.tokens.accent || px == fun.tokens.warn
    });
    assert!(bar_pixels > 500, "expected rendered bars, got {bar_pixels}");

    // Boring mode System Monitor emits zero modal ornaments.
    let mut boring_scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        boring.tokens.bg,
        &boring.skin,
        boring.chrome_style,
    );
    let mut boring_hits = Vec::new();
    mw.append_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &boring,
        &mut boring_scene,
        &mut boring_hits,
    );
    assert!(!has_modal_ornaments(&boring_scene));

    Ok(())
}

#[test]
fn overgrown_wire_inspector_ingests_scrubs_and_renders_replay_thumb() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = common::registry_with_shipped_biomes();
    let theme = reg.resolve("ancient-temple");

    let mut mw = MonitorWireState::new();
    mw.on_cmd_m(true);
    assert!(!mw.has_tab_bar());

    let mut record: Map<String, Value> = Map::new();
    record.insert("seq".into(), json!(42));
    record.insert("ts_ms".into(), json!(1_734_000_000_123u64));
    record.insert("service".into(), json!("owod"));
    record.insert("level".into(), json!("debug"));
    record.insert("kind".into(), json!("event"));
    record.insert("message".into(), json!("metric.rpc.dispatch"));
    record.insert(
        "payload".into(),
        json!({
            "metric": "rpc.dispatch",
            "metric_kind": "timing_us",
            "duration_us": 247,
            "api_token": "ghp_super_secret_value_1234",
            "route": "mux->ptyd"
        }),
    );
    mw.ingest_log_record(&record);

    let last_seq = {
        let last = mw
            .wire_frames()
            .last()
            .ok_or("expected ingested WireFrame")?;
        assert_eq!(last.method, "metric.rpc.dispatch");
        assert_eq!(last.latency_us, 247);
        assert_eq!(
            last.payload.pointer("/payload/api_token"),
            Some(&json!("[REDACTED]"))
        );
        last.seq
    };

    mw.toggle_wire_paused();
    mw.ingest_log_record(&record);
    let count_while_paused = mw.wire_frames().len();
    mw.toggle_wire_paused();
    assert_eq!(mw.wire_frames().len(), count_while_paused);

    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    mw.append_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &theme,
        &mut scene,
        &mut hits,
    );

    assert!(has_modal_ornaments(&scene));
    assert!(find_rect(&hits, "monitor_close").is_some());
    assert!(find_rect(&hits, "wire_toggle_pause").is_some());
    assert!(find_rect(&hits, "wire_add_frame").is_none());
    assert!(find_rect(&hits, "wire_replay_prev").is_some());
    assert!(find_rect(&hits, "wire_replay_track").is_some());
    assert!(find_rect(&hits, "wire_replay_next").is_some());
    assert!(find_rect(&hits, "wire_replay_live").is_some());
    assert!(find_rect(&hits, &format!("wire_row_{last_seq}")).is_some());
    assert!(scene.quads.iter().any(|q| q.id == "wire_replay_thumb"));

    assert!(scene.texts.iter().any(|t| t.text == "CONTROL PLANE WIRE"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "OWOD.SOCK CONTROL-PLANE STREAM"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "Redacted JSON Payload Inspector"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "SCM_RIGHTS vt100 socketpair"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "SCM_RIGHTS rms 4KiB shm"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "Deterministic Time-Travel Replay: step(state, event)"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "metric.rpc.dispatch" && t.color == theme.tokens.accent_2));
    assert!(!scene
        .texts
        .iter()
        .any(|t| t.text.contains("ghp_super_secret_value_1234")));
    assert!(scene.texts.iter().any(|t| t.text.contains("[REDACTED]")));

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    let accent_px = count_matching_pixels(&frame, 760, 140, 2120, 1420, |px| {
        px == theme.tokens.accent || px == theme.tokens.accent_2 || px == theme.tokens.ok
    });
    assert!(accent_px > 400);

    Ok(())
}

#[test]
fn overgrown_unified_settings_segmented_controls_reduce_motion_undo_and_rollback() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = common::registry_with_shipped_biomes();
    let fun = reg.resolve("ancient-temple");
    let paper = reg.resolve("paper-light");

    let mut settings = SettingsViewState::with_core_defaults();
    assert_eq!(settings.categories().len(), 8);
    assert_eq!(
        settings
            .categories()
            .iter()
            .map(|c| c.label.as_str())
            .collect::<Vec<_>>(),
        [
            "Display & Identity",
            "Auth & Providers",
            "OwO Mux",
            "OwO Speak",
            "OwO Hardware",
            "OwO Macros",
            "OwO Buddy",
            "Control Plane / owod",
        ]
    );
    assert_eq!(settings.visible_entries().len(), 34);
    assert!(!settings.reduce_motion());
    settings.sync_available_biomes(&[
        "minimal".to_owned(),
        "ancient-temple".to_owned(),
        "space".to_owned(),
    ]);

    // Segmented/toggle button clicks: biome cycle x2, audio, reduce_motion -> 4 revisions.
    assert!(settings.apply_click("settings_val_display.biome_cycle", 100));
    assert!(settings.apply_click("settings_val_display.biome_cycle", 200));
    assert!(settings.apply_click("settings_toggle_display.audio", 300));
    assert!(settings.apply_click("settings_toggle_display.reduce_motion", 400));
    assert!(settings.reduce_motion());
    assert_eq!(settings.config_rev(), 4);

    // Closed state emits nothing.
    let mut closed_scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        fun.tokens.bg,
        &fun.skin,
        fun.chrome_style,
    );
    let mut closed_hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &fun,
        &mut closed_scene,
        &mut closed_hits,
    );
    assert!(closed_scene.quads.is_empty());

    // Open Pixel Settings modal with biome ornaments & all controls.
    settings.toggle_open();
    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        fun.tokens.bg,
        &fun.skin,
        fun.chrome_style,
    );
    let mut hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &fun,
        &mut scene,
        &mut hits,
    );

    let modal_rect = find_rect(&hits, "settings_view").ok_or("missing settings_view rect")?;
    assert!((modal_rect.width - 780.0).abs() < 1.0);
    assert!(scene
        .quads
        .iter()
        .any(|q| q.id == "settings_scrim" && q.z_layer == Z_MODAL_SCRIM));
    assert!(scene
        .quads
        .iter()
        .any(|q| q.id == "settings_view" && q.z_layer == Z_MODAL));
    assert!(
        has_modal_ornaments(&scene),
        "Pixel Settings modal must emit Z_MODAL_ORNAMENT biome ornaments"
    );
    assert!(scene.sprites.iter().any(|s| s.id == "settings_title_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "settings_search_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "settings_close_icon"));
    assert!(find_rect(&hits, "settings_close").is_some());
    assert!(find_rect(&hits, "settings_undo").is_some());
    assert!(find_rect(&hits, "settings_rev_3").is_some());
    assert!(find_rect(&hits, "settings_rev_2").is_some());
    assert!(find_rect(&hits, "settings_rev_1").is_some());
    assert!(find_rect(&hits, "settings_val_display.mode_fun").is_none());
    assert!(find_rect(&hits, "settings_val_display.mode_boring").is_none());
    assert!(find_rect(&hits, "settings_val_display.biome_cycle").is_some());
    assert!(find_rect(&hits, "settings_toggle_display.reduce_motion").is_some());
    assert!(scene.texts.iter().any(|t| t.text == "UNIFIED OWO SETTINGS"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text == "Storage: ~/.owo/db/owo.db (SQLite WAL)"));
    let db_head = scene
        .texts
        .iter()
        .find(|t| t.id == "settings_dbbar_head")
        .ok_or("missing settings_dbbar_head")?;
    let db_rev = scene
        .texts
        .iter()
        .find(|t| t.id == "settings_dbbar_txt")
        .ok_or("missing settings_dbbar_txt")?;
    let db_tail = scene
        .texts
        .iter()
        .find(|t| t.id == "settings_dbbar_tail")
        .ok_or("missing settings_dbbar_tail")?;
    assert_eq!(db_head.text, "config_rev: ");
    assert_eq!(db_head.color, fun.tokens.muted);
    assert!(!db_head.bold);
    assert_eq!(db_rev.text, "#4");
    assert_eq!(db_rev.color, fun.tokens.accent);
    assert!(db_rev.bold);
    assert_eq!(db_tail.text, " · history: 4 snapshots");
    assert_eq!(db_tail.color, fun.tokens.muted);
    assert!(!db_tail.bold);
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text.contains("Last change (rev #4)")));

    // Clicking a left-rail category or pressing Cmd+1..8 must clear search_query immediately.
    settings.set_search_query("encrypt");
    assert_eq!(settings.search_query(), "encrypt");
    assert!(settings.apply_click("settings_cat_display", 450));
    assert!(
        settings.search_query().is_empty(),
        "clicking a category must clear active search_query"
    );
    assert_eq!(settings.active_category(), "display");
    settings.set_search_query("motion");
    settings.select_category_shortcut(2);
    assert!(
        settings.search_query().is_empty(),
        "Cmd+1..8 category shortcut must clear active search_query"
    );
    assert_eq!(settings.active_category(), "auth");
    settings.select_category("all");

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    let text_px = count_matching_pixels(&frame, 660, 140, 2220, 1420, |px| {
        px == fun.tokens.text || px == fun.tokens.accent
    });
    assert!(text_px > 120);

    // Undo restores reduce_motion -> false; rollback_to_rev(1) restores palette + biome while advancing config_rev.
    assert!(settings.apply_click("settings_undo", 500));
    assert!(!settings.reduce_motion());
    assert_eq!(settings.config_rev(), 5);

    assert!(settings.apply_click("settings_rev_1", 600));
    assert_eq!(settings.config_rev(), 7);
    let biome_entry = settings
        .entries()
        .iter()
        .find(|e| e.key == "display.biome")
        .ok_or("missing display.biome")?;
    assert_eq!(biome_entry.current_value, json!("ancient-temple"));

    // Secret redaction + Boring mode zero ornaments check.
    settings.ingest_component_manifest(&json!({
        "service_id": "owo-speak",
        "settings_meta": {
            "category": "Speak",
            "order": 40,
            "properties": {
                "speak.api_token": {
                    "type": "string",
                    "title": "Deepgram Token",
                    "description": "Keychain secret ref",
                    "x-owo-secret-ref": true,
                    "default": "raw-secret-must-drop"
                }
            }
        }
    }))?;
    let mut paper_scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        paper.tokens.bg,
        &paper.skin,
        paper.chrome_style,
    );
    let mut paper_hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &paper,
        &mut paper_scene,
        &mut paper_hits,
    );
    assert!(!has_modal_ornaments(&paper_scene));
    assert!(!paper_scene
        .texts
        .iter()
        .any(|t| t.text.contains("raw-secret-must-drop")));

    Ok(())
}

#[test]
fn non_finite_and_tiny_viewports_fail_closed_without_overflow() {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");

    let mut panel = RightPanelState::default_seeded();
    panel.open_ticket(0);
    let mut mw = MonitorWireState::new();
    mw.on_cmd_m(false);
    let mut settings = SettingsViewState::with_core_defaults();
    settings.toggle_open();

    for &(w, h) in &[(f64::NAN, 800.0), (1200.0, f64::INFINITY), (40.0, 40.0)] {
        let mut scene = RenderScene::new(
            200,
            200,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        panel.append_right_panel_scene(0.0, 0.0, w, h, &theme, &mut scene, &mut hits);
        panel.append_ticket_detail_modal(w, h, &theme, &mut scene, &mut hits);
        mw.append_modal_scene(w, h, &theme, &mut scene, &mut hits);
        settings.append_settings_modal_scene(w, h, &theme, &mut scene, &mut hits);
        assert!(scene.quads.is_empty(), "expected no quads for ({w}, {h})");
        assert!(scene.texts.is_empty(), "expected no texts for ({w}, {h})");
        assert!(hits.is_empty(), "expected no hit rects for ({w}, {h})");
    }

    let mut narrow_scene = RenderScene::new(
        260,
        260,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut narrow_hits = Vec::new();
    panel.append_right_panel_scene(
        0.0,
        0.0,
        180.0,
        260.0,
        &theme,
        &mut narrow_scene,
        &mut narrow_hits,
    );
    panel.append_ticket_detail_modal(260.0, 260.0, &theme, &mut narrow_scene, &mut narrow_hits);
    mw.append_modal_scene(260.0, 260.0, &theme, &mut narrow_scene, &mut narrow_hits);
    settings.append_settings_modal_scene(260.0, 260.0, &theme, &mut narrow_scene, &mut narrow_hits);
    for rect in &narrow_hits {
        assert!(
            rect.x >= 0.0 && rect.y >= 0.0,
            "negative origin in {rect:?}"
        );
        assert!(
            rect.x + rect.width <= 260.5 && rect.y + rect.height <= 260.5,
            "hit rect exceeded narrow viewport bounds: {rect:?}"
        );
    }
}

#[test]
fn ticket_684_title_only_ticket_cards_and_session_fold_down_across_biomes_and_short_viewports() {
    use owo_mux::left_rail::SessionStatus;
    use owo_mux::render_target::Rect;
    use owo_mux::right_panel::{TicketEntry, TicketSessionRef};

    let reg = common::registry_with_shipped_biomes();
    let fun_theme = reg.resolve("ancient-temple");
    let boring_theme = reg.resolve("slate-dark");

    let mut panel = RightPanelState::default_seeded();
    assert!(
        !panel.has_blinking_pip(),
        "title-only ticket cards must never report a blinking pip"
    );
    panel.tickets[0].sessions = vec![
        TicketSessionRef {
            session_id: "sess-main".into(),
            title: "owo-core".into(),
            monogram: "CLD".into(),
            status: SessionStatus::Running,
            is_active: true,
        },
        TicketSessionRef {
            session_id: "sess-wt".into(),
            title: "owo-core-684".into(),
            monogram: "SHE".into(),
            status: SessionStatus::NeedsAttention,
            is_active: false,
        },
    ];
    assert!(panel.toggle_ticket_expanded(0));

    for theme in [&fun_theme, &boring_theme] {
        let mut scene = RenderScene::new(
            340,
            760,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        panel.append_right_panel_scene(
            10.0,
            10.0,
            316.0,
            720.0,
            theme,
            &mut scene,
            &mut hits,
        );
        assert!(find_rect(&hits, "right_ticket_fold_0").is_some());
        assert!(find_rect(&hits, "right_ticket_detail_0").is_some());
        assert!(find_rect(&hits, "right_ticket_session_0_sess-main").is_some());
        assert!(find_rect(&hits, "right_ticket_session_0_sess-wt").is_some());
        assert!(!scene.texts.iter().any(|t| t.text == "#140"));
        assert!(!scene.texts.iter().any(|t| t.text == "done"));
        assert!(!scene.glows.iter().any(|g| g.id.contains("_pip_glow")));
        assert!(scene.texts.iter().any(|t| t.text == "owo-core" && t.bold));
        assert!(scene.texts.iter().any(|t| t.text == "CLD"));
    }

    let mut dense = RightPanelState::empty_live();
    dense.tickets = vec![TicketEntry {
        id: "#684".into(),
        title: "Cross-session tickets".into(),
        status: "open".into(),
        repo: "OwO-Workshop/owo-core".into(),
        body: String::new(),
        labels: Vec::new(),
        url: None,
        sessions: (0..24)
            .map(|i| TicketSessionRef {
                session_id: format!("sess-{i:02}"),
                title: format!("shell-{i:02}"),
                monogram: "SHE".into(),
                status: SessionStatus::Running,
                is_active: i == 0,
            })
            .collect(),
        stable_key: "owo-workshop/owo-core#684".into(),
    }];
    assert!(dense.toggle_ticket_expanded(0));
    let short_bounds = Rect::new(10.0, 10.0, 316.0, 260.0);
    let mut hits = Vec::new();
    dense.append_right_panel_scene(
        short_bounds.x,
        short_bounds.y,
        short_bounds.width,
        short_bounds.height,
        &boring_theme,
        &mut RenderScene::new(
            340,
            300,
            1.0,
            boring_theme.tokens.bg,
            &boring_theme.skin,
            boring_theme.chrome_style,
        ),
        &mut hits,
    );
    assert!(find_rect(&hits, "right_ticket_session_0_sess-00").is_some());
    assert!(find_rect(&hits, "right_ticket_session_0_sess-23").is_none());
    dense.scroll_by_px(10_000.0, short_bounds);
    let mut bottom_hits = Vec::new();
    dense.append_right_panel_scene(
        short_bounds.x,
        short_bounds.y,
        short_bounds.width,
        short_bounds.height,
        &boring_theme,
        &mut RenderScene::new(
            340,
            300,
            1.0,
            boring_theme.tokens.bg,
            &boring_theme.skin,
            boring_theme.chrome_style,
        ),
        &mut bottom_hits,
    );
    assert!(find_rect(&bottom_hits, "right_ticket_session_0_sess-23").is_some());
}

#[test]
fn ticket_134_right_panel_per_tab_scrolling_and_bounded_artifact_preview() -> TestResult {
    use owo_mux::render_target::Rect;
    use owo_mux::right_panel::{ArtifactEntry, DictationEntry, TicketEntry};

    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");
    let panel_bounds = Rect::new(10.0, 10.0, 316.0, 620.0);
    let panel_bottom = panel_bounds.bottom();

    let mut panel = RightPanelState::empty_live();
    panel.tickets = (0..25)
        .map(|i| TicketEntry {
            id: format!("#{}", 200 + i),
            title: format!("Ticket item {i:02} title"),
            status: "todo".into(),
            repo: "OwO-Workshop/owo-core-v2".into(),
            body: format!("Body {i}"),
            labels: Vec::new(),
            url: None,
            ..TicketEntry::default()
        })
        .collect();
    panel.dictations = (0..20)
        .map(|i| DictationEntry {
            id: format!("dict-{i:02}"),
            time_label: format!("{i}m ago"),
            duration_label: "3.0s".into(),
            text: format!("dictation transcript entry {i:02}"),
        })
        .collect();
    panel.artifacts = (0..25)
        .map(|i| ArtifactEntry {
            title: format!("artifact-{i:02}.md"),
            kind: "Plan".into(),
            updated_label: "now".into(),
            preview: format!("Preview body for artifact #{i:02}"),
            path: None,
            remote_ref: None,
        })
        .collect();

    // 1. Tickets tab scrolls independently with 6px scrollbar and reveals ticket #224.
    panel.set_tab(RightPanelTab::Tickets);
    let tickets_max = panel.max_scroll_px(panel_bounds);
    assert!(tickets_max > 200.0);
    let t_scrolled = panel.scroll_by_px(10_000.0, panel_bounds);
    assert!((t_scrolled - tickets_max).abs() < 1e-6);

    let mut t_scene = RenderScene::new(
        340,
        660,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut t_hits = Vec::new();
    panel.append_right_panel_scene(
        panel_bounds.x,
        panel_bounds.y,
        panel_bounds.width,
        panel_bounds.height,
        &theme,
        &mut t_scene,
        &mut t_hits,
    );
    assert!(
        t_scene.quads.iter().any(|q| q.id == "right_ticket_fold_24"),
        "last ticket #224 must be visible at bottom scroll"
    );
    assert!(!t_scene.quads.iter().any(|q| q.id == "right_ticket_fold_0"));
    let t_track = t_scene
        .quads
        .iter()
        .find(|q| q.id == "right_panel_scrollbar_track")
        .ok_or("missing right_panel_scrollbar_track on Tickets")?;
    assert!((t_track.width - 6.0).abs() < f64::EPSILON);

    // 2. Speak tab has independent scroll offset (starts at 0), scrolls to last dictation.
    panel.set_tab(RightPanelTab::Speak);
    assert_eq!(panel.scroll_offset_px(), 0.0);
    let speak_max = panel.max_scroll_px(panel_bounds);
    assert!(speak_max > 200.0);
    let _ = panel.scroll_by_px(10_000.0, panel_bounds);
    let mut s_scene = RenderScene::new(
        340,
        660,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    panel.append_right_panel_scene(
        panel_bounds.x,
        panel_bounds.y,
        panel_bounds.width,
        panel_bounds.height,
        &theme,
        &mut s_scene,
        &mut Vec::new(),
    );
    assert!(
        s_scene
            .quads
            .iter()
            .any(|q| q.id == "right_speak_dictate_btn")
            && s_scene
                .quads
                .iter()
                .any(|q| q.id == "right_speak_meeting_btn"),
        "Speak Dictate and Meeting buttons must remain pinned at top while transcripts scroll"
    );
    assert!(
        s_scene.quads.iter().any(|q| q.id == "right_dict_19"),
        "last dictation must be visible at bottom scroll"
    );
    assert!(!s_scene.quads.iter().any(|q| q.id == "right_dict_0"));

    // 3. Artifacts tab with 25 artifacts + active preview: preview stays pinned & bounded at bottom
    //    at BOTH scroll=0 and scroll=max, with zero overlap from artifact rows.
    panel.set_tab(RightPanelTab::Files);
    assert_eq!(panel.scroll_offset_px(), 0.0);
    panel.select_artifact(0);
    let mut a0_scene = RenderScene::new(
        340,
        660,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut a0_hits = Vec::new();
    panel.append_right_panel_scene(
        panel_bounds.x,
        panel_bounds.y,
        panel_bounds.width,
        panel_bounds.height,
        &theme,
        &mut a0_scene,
        &mut a0_hits,
    );
    let preview0 = a0_scene
        .quads
        .iter()
        .find(|q| q.id == "right_artifact_preview")
        .ok_or("artifact preview must stay visible even with 25 artifacts at scroll 0")?;
    assert!(
        preview0.y >= panel_bounds.y && preview0.y + preview0.height <= panel_bottom,
        "preview ({}..{}) must stay within panel bounds ({}..{})",
        preview0.y,
        preview0.y + preview0.height,
        panel_bounds.y,
        panel_bottom
    );
    for row in a0_scene
        .quads
        .iter()
        .filter(|q| q.id.starts_with("right_artifact_") && q.id != "right_artifact_preview")
    {
        assert!(
            row.y + row.height <= preview0.y + 1e-6,
            "artifact row '{}' bottom {} overlapped preview y {}",
            row.id,
            row.y + row.height,
            preview0.y
        );
    }

    // Scroll Artifacts tab to bottom: last artifact #24 visible above preview, preview still bounded.
    let art_max = panel.max_scroll_px(panel_bounds);
    assert!(art_max > 200.0);
    let _ = panel.scroll_by_px(10_000.0, panel_bounds);
    let mut a1_scene = RenderScene::new(
        340,
        660,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    panel.append_right_panel_scene(
        panel_bounds.x,
        panel_bounds.y,
        panel_bounds.width,
        panel_bounds.height,
        &theme,
        &mut a1_scene,
        &mut Vec::new(),
    );
    let preview1 = a1_scene
        .quads
        .iter()
        .find(|q| q.id == "right_artifact_preview")
        .ok_or("artifact preview must remain visible when scrolled to bottom")?;
    assert!(preview1.y + preview1.height <= panel_bottom);
    let last_art = a1_scene
        .quads
        .iter()
        .find(|q| q.id == "right_artifact_24")
        .ok_or("last artifact #24 must be visible when scrolled to bottom")?;
    assert!(
        last_art.y + last_art.height <= preview1.y + 1e-6,
        "last artifact row must stay cleanly above pinned preview"
    );
    let a_track = a1_scene
        .quads
        .iter()
        .find(|q| q.id == "right_panel_scrollbar_track")
        .ok_or("missing scrollbar on overflowing Artifacts tab")?;
    assert!((a_track.width - 6.0).abs() < f64::EPSILON);
    assert!(a_track.y + a_track.height <= preview1.y + 1e-6);

    // Switching back to Tickets preserves Tickets scroll offset independently.
    panel.set_tab(RightPanelTab::Tickets);
    assert!((panel.scroll_offset_px() - tickets_max).abs() < 1e-6);

    Ok(())
}

#[test]
fn ticket_123_settings_renders_more_than_8_categories_and_shortcuts_do_not_panic() -> TestResult {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");

    let mut settings = SettingsViewState::with_core_defaults();
    settings.toggle_open();
    assert_eq!(settings.categories().len(), 8);

    // Ingest owod config.schema + 4 component manifests so total categories reach 13 (>8).
    settings.ingest_config_schema(&json!({
        "fields": [
            {
                "key": "logging.level",
                "value_type": { "enum": ["debug", "info", "warn", "error"] },
                "default_value": "info",
                "description": "Control plane log level"
            }
        ]
    }))?;
    for (idx, (svc, cat, key)) in [
        ("synth", "Audio Plugins", "synth.polyphony"),
        ("net", "Networking", "net.keepalive_s"),
        ("vault", "Vault Backup", "vault.auto_snapshot"),
        ("labs", "Experimental Labs", "labs.preview_flags"),
    ]
    .iter()
    .enumerate()
    {
        settings.ingest_component_manifest(&json!({
            "service_id": svc,
            "settings_meta": {
                "category": cat,
                "order": 110 + (idx as u64) * 10,
                "properties": {
                    (*key): {
                        "type": "boolean",
                        "default": true,
                        "description": format!("Dynamic plugin setting for {svc}")
                    }
                }
            }
        }))?;
    }
    assert!(
        settings.categories().len() >= 13,
        "expected >=13 categories, got {}",
        settings.categories().len()
    );

    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &theme,
        &mut scene,
        &mut hits,
    );

    let rendered_cats: Vec<&LayoutRect> = hits
        .iter()
        .filter(|r| r.id.starts_with("settings_cat_") && r.id != "settings_cat_all")
        .collect();
    assert!(
        rendered_cats.len() > 8,
        "category rail must render >8 categories without .take(8) truncation; got {}",
        rendered_cats.len()
    );
    assert!(
        find_rect(&hits, "settings_cat_logging").is_some(),
        "9th category (logging) must render in category rail"
    );
    assert!(
        find_rect(&hits, "settings_cat_audio plugins").is_some(),
        "10th+ plugin category must render in category rail"
    );
    // Cmd+1..8 badges only appear on first 8 categories; 9th+ category shows item count (not Cmd+9).
    let display_kb = scene
        .texts
        .iter()
        .find(|t| t.id == "settings_cat_display_kb")
        .ok_or("missing settings_cat_display_kb")?;
    assert_eq!(display_kb.text, "1", "1st category must show shortcut '1'");
    assert!(
        scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("settings_cat_display_cmd"))
            || scene
                .sprites
                .iter()
                .any(|s| s.id == "settings_cat_display_cmd"),
        "1st category must keep Cmd+1 icon"
    );
    assert!(
        !scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("settings_cat_logging_cmd"))
            && !scene
                .sprites
                .iter()
                .any(|s| s.id == "settings_cat_logging_cmd"),
        "9th+ category must not draw bogus Cmd+9 icon"
    );
    let logging_kb = scene
        .texts
        .iter()
        .find(|t| t.id == "settings_cat_logging_kb")
        .ok_or("missing settings_cat_logging_kb")?;
    assert_eq!(
        logging_kb.text, "1",
        "9th category must show matching item count instead of Cmd+9"
    );

    // Cmd+1..8 map cleanly, Cmd+9 -> "all", out-of-range shortcuts never panic.
    for n in 0..=15 {
        settings.select_category_shortcut(n);
    }
    settings.select_category_shortcut(9);
    assert_eq!(settings.active_category(), "all");
    settings.select_category_shortcut(1);
    assert_eq!(settings.active_category(), "display");

    // Stepping categories traverses beyond 8 into plugin categories.
    settings.select_category("all");
    let mut seen_cats = Vec::new();
    for _ in 0..=settings.categories().len() {
        seen_cats.push(settings.step_category(1));
    }
    assert!(
        seen_cats.iter().any(|c| c == "experimental labs"),
        "step_category must traverse categories beyond 8; visited: {seen_cats:?}"
    );

    // Selecting the final overflow category in a tight viewport keeps it scrolled into rail bounds.
    settings.select_category("experimental labs");
    let mut tight_scene = RenderScene::new(
        900,
        420,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut tight_hits = Vec::new();
    settings.append_settings_modal_scene(900.0, 420.0, &theme, &mut tight_scene, &mut tight_hits);
    let rail = tight_scene
        .quads
        .iter()
        .find(|q| q.id == "settings_category_rail")
        .ok_or("missing settings_category_rail")?;
    let active_cat_rect = find_rect(&tight_hits, "settings_cat_experimental labs")
        .ok_or("active overflow category must remain visible inside tight rail")?;
    assert!(
        active_cat_rect.y >= rail.y
            && active_cat_rect.y + active_cat_rect.height <= rail.y + rail.height + 0.5,
        "overflow category rect {active_cat_rect:?} must stay within rail {rail:?}"
    );
    assert_eq!(settings.visible_entries().len(), 1);
    assert_eq!(settings.visible_entries()[0].key, "labs.preview_flags");

    Ok(())
}

#[test]
fn ticket_123_runtime_bridge_ingests_live_schema_manifests_and_config_values() -> TestResult {
    let tmp_dir = std::env::temp_dir().join(format!(
        "owo-mux-123-manifest-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir)?;
    let manifest_file = tmp_dir.join("owo-component.json");
    std::fs::write(
        &manifest_file,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "name": "OwO Synth",
            "description": "Polyphonic audio studio plugin",
            "settings_meta": {
                "category": "Audio Plugins",
                "order": 95,
                "properties": {
                    "synth.polyphony": {
                        "type": "integer",
                        "title": "Synth Polyphony",
                        "minimum": 1,
                        "maximum": 64,
                        "default": 8,
                        "x-owo-scope": "product",
                        "x-owo-widget": "slider"
                    },
                    "synth.api_token": {
                        "type": "string",
                        "title": "Synth Token",
                        "x-owo-secret-ref": true,
                        "default": "raw-must-not-stick"
                    }
                }
            }
        }))?,
    )?;

    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(1_000),
        target,
        MockAudioBackend::new(),
        Some(tmp_dir.clone()),
    )?;

    // 1. Apply owod config.schema (generic string for display.biome must NOT erase built-in enum options).
    let schema_val = json!({
        "fields": [
            {
                "key": "display.biome",
                "value_type": "string",
                "default_value": "slate-dark",
                "description": "Active Biome slug"
            },
            {
                "key": "logging.level",
                "value_type": { "enum": ["trace", "debug", "info", "warn", "error"] },
                "default_value": "info",
                "description": "Global control-plane log level"
            },
            {
                "key": "telemetry.flush_ms",
                "value_type": { "integer": { "min": 100, "max": 10000 } },
                "default_value": 500,
                "description": "Telemetry flush cadence in ms"
            }
        ]
    });
    let schema_added = rt.apply_config_schema(schema_val.as_object().ok_or("schema obj")?);
    assert_eq!(schema_added, 3);

    // 2. Apply service.component.list with both manifest_path (real file) and inline settings_meta.
    let comp_list = json!({
        "components": [
            {
                "service_id": "synth",
                "display_name": "OwO Synth",
                "state": "running",
                "cold_start_supported": true,
                "manifest_path": manifest_file.to_string_lossy()
            },
            {
                "service_id": "custom-studio",
                "display_name": "Custom Studio",
                "state": "stopped",
                "cold_start_supported": true,
                "settings_meta": {
                    "category": "Custom Studio",
                    "order": 105,
                    "properties": {
                        "custom_studio.autosave": {
                            "type": "boolean",
                            "title": "Auto Save",
                            "default": false
                        }
                    }
                }
            }
        ]
    });
    let comp_added = rt.apply_component_list(comp_list.as_object().ok_or("comp list obj")?);
    assert!(
        comp_added >= 3,
        "expected >=3 ingested manifest settings, got {comp_added}"
    );

    // 3. Apply service.discover with a live plugin surface + ptyd box_status with SSH/SSM hosts.
    let discover = json!({
        "products": [
            {
                "service_id": "synth",
                "version": "2.0.0",
                "online": true,
                "abilities": {
                    "commands": [{ "name": "synth.open", "description": "Open synth studio" }],
                    "surfaces": [{ "surface": "synth", "title": "OwO Synth Studio", "description": "Live synth" }]
                }
            }
        ]
    });
    let _ = rt.apply_service_discover(discover.as_object().ok_or("discover obj")?);
    let boxes = json!({
        "boxes": [
            { "host_id": "local", "transport": "local", "link_state": "connected" },
            { "host_id": "build-ssh", "transport": "ssh", "ssh_target": "dev@10.0.0.8", "link_state": "connected" },
            { "host_id": "prod-ssm", "transport": "ssm", "ssh_target": "i-0123456789abcdef0", "link_state": "connected" }
        ]
    });
    assert_eq!(
        rt.apply_ptyd_boxes(boxes.as_object().ok_or("boxes obj")?),
        2
    );

    // 4. Apply config.get response values including ingested keys AND an unknown key.
    let cfg = json!({
        "display.biome": "nord-clean",
        "logging.level": "debug",
        "telemetry.flush_ms": 1250,
        "synth.polyphony": 24,
        "synth.api_token": "raw-secret-from-wire-must-not-leak",
        "custom_studio.autosave": true,
        "ext.unknown_toggle": true
    });
    let _ = rt.apply_config_map(cfg.as_object().ok_or("cfg obj")?)?;

    let settings = rt.shell().settings();
    // Built-in Mux enum options must survive owod generic string schema, and legacy alias
    // `display.biome = "nord-clean"` normalizes to Biome #1 (`minimal`) + `display.color_scheme = "nord-clean"`.
    let biome_e = settings
        .entries()
        .iter()
        .find(|e| e.key == "display.biome")
        .ok_or("missing display.biome")?;
    assert!(biome_e.options.contains(&"minimal".to_owned()));
    assert_eq!(biome_e.current_value, json!("minimal"));
    assert_eq!(settings.display_color_scheme(), "nord-clean");

    let log_lvl = settings
        .entries()
        .iter()
        .find(|e| e.key == "logging.level")
        .ok_or("missing logging.level")?;
    assert_eq!(log_lvl.current_value, json!("debug"));

    let poly = settings
        .entries()
        .iter()
        .find(|e| e.key == "synth.polyphony")
        .ok_or("missing synth.polyphony")?;
    assert_eq!(poly.current_value, json!(24));

    let tok = settings
        .entries()
        .iter()
        .find(|e| e.key == "synth.api_token")
        .ok_or("missing synth.api_token")?;
    assert_eq!(tok.display_value(), "[REDACTED]");

    let auto = settings
        .entries()
        .iter()
        .find(|e| e.key == "custom_studio.autosave")
        .ok_or("missing custom_studio.autosave")?;
    assert_eq!(auto.current_value, json!(true));

    // Unknown key from config.get must NOT be dropped.
    let unknown = settings
        .entries()
        .iter()
        .find(|e| e.key == "ext.unknown_toggle")
        .ok_or("unknown config.get key must be preserved in SettingsViewState")?;
    assert_eq!(unknown.current_value, json!(true));

    // Deprecated display.mode/display.palette in remote config.get are ignored cleanly while advancing config_rev.
    let mut synced = SettingsViewState::with_core_defaults();
    let _ = synced.sync_from_config_map(
        json!({ "display.mode": "fun", "display.biome": "nord-clean" })
            .as_object()
            .ok_or("obj")?,
        Some(9),
    );
    assert!(!synced.entries().iter().any(|e| e.key == "display.mode"));
    let synced_biome = synced
        .entries()
        .iter()
        .find(|e| e.key == "display.biome")
        .ok_or("missing display.biome")?;
    assert_eq!(synced_biome.current_value, json!("nord-clean"));
    assert_eq!(synced.config_rev(), 9);

    // Plugin & SSH/SSM host slots populated cleanly.
    assert!(rt
        .shell()
        .live_plugin_slots()
        .iter()
        .any(|p| p.service_id == "synth"));
    assert!(rt
        .shell()
        .live_plugin_slots()
        .iter()
        .any(|p| p.service_id == "custom-studio"));
    assert_eq!(rt.shell().live_remote_hosts().len(), 2);

    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}

#[test]
fn ticket_123_live_session_picker_agent_ssh_ssm_and_plugin_slots() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "owo-mux-123-picker-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir)?;

    let mut shell = BoringShell::with_v16_live_workspace(Some(dir.clone()), None);
    let clock = ManualClock::new(10_000);

    // Initially zero hardcoded fake hosts or plugins.
    assert!(shell.live_remote_hosts().is_empty());
    assert!(shell.live_plugin_slots().is_empty());

    // Populate live SSH/SSM remote hosts and a discovered plugin slot.
    shell.set_live_remote_hosts(vec![
        LiveRemoteHostSlot {
            host_id: "dev-box".into(),
            transport: "ssh".into(),
            target: Some("dev@10.0.0.5".into()),
            link_state: Some("connected".into()),
        },
        LiveRemoteHostSlot {
            host_id: "edge-node".into(),
            transport: "ssm".into(),
            target: Some("i-0abcdef1234567890".into()),
            link_state: Some("connected".into()),
        },
    ]);
    shell.set_live_plugin_slots(vec![LivePluginSlot {
        service_id: "synth".into(),
        display_name: "OwO Synth".into(),
        description: "Audio studio plugin".into(),
        launch_action: Some("open".into()),
        running: true,
        icon_key: None,
        surface_kind: None,
        start_without_launch_action: false,
    }]);

    // Open Session Picker via Cmd+P.
    let open = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "p".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(open.session_picker_open);

    let (scene, hits) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 10_100)?;
    let modal_rect = find_rect(&hits, "session_picker").ok_or("missing session_picker")?;

    // Verify zero legacy 9-model AGENT selector pills render in the live Session Picker.
    assert!(
        !hits
            .iter()
            .any(|r| r.id.starts_with("session_picker_agent_")),
        "live Session Picker must not render legacy 9-model AGENT pills"
    );
    assert!(
        !scene
            .texts
            .iter()
            .any(|t| t.id == "session_picker_agent_lbl"),
        "live Session Picker must not render AGENT label"
    );

    // Verify only the single built-in shell tile plus SSH/SSM Host and Plugin slots render inside modal bounds.
    for slot_id in [
        "session_picker_core_live-local-cwd",
        "session_picker_default_shell",
        "session_picker_core_live-host-dev-box",
        "session_picker_core_live-host-edge-node",
        "session_picker_core_live-plugin-synth",
    ] {
        let r = find_rect(&hits, slot_id).ok_or_else(|| format!("missing slot {slot_id}"))?;
        assert!(
            r.y + r.height <= modal_rect.y + modal_rect.height + 0.5,
            "slot {slot_id} overflowed modal bottom"
        );
    }
    for removed_slot_id in [
        "session_picker_core_live-workspace",
        "session_picker_core_live-home",
        "session_picker_core_live-agent-claude",
        "session_picker_core_live-agent-codex",
        "session_picker_core_live-agent-agy",
        "session_picker_core_live-agent-kimi",
        "session_picker_core_live-agent-grok",
    ] {
        assert!(
            find_rect(&hits, removed_slot_id).is_none(),
            "unexpected legacy built-in slot {removed_slot_id}"
        );
    }
    assert!(scene.texts.iter().any(|t| t.text == "SSH / SSM HOSTS"));
    assert!(scene.texts.iter().any(|t| t.text == "PLUGIN SLOTS"));

    // Tab cycles tile selection (0 -> 1) while keeping picker open.
    assert_eq!(shell.session_picker_selected_idx(), 0);
    let tab_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "Tab".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(tab_res.session_picker_open);
    assert_eq!(shell.session_picker_selected_idx(), 1);

    // Clicking the built-in shell tile spawns a local shell PTY session cleanly.
    let shell_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("session_picker_core_live-local-cwd".into()),
                meta: false,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(!shell_res.session_picker_open);
    assert!(!shell_res
        .dispatched
        .iter()
        .any(|d| d.action.contains("unknown")));
    let actions = shell.take_pty_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                agent: Some(ag),
                program: None,
                host_id: None,
                ..
            } if ag == "shell"
        )),
        "expected shell CreateSession action, got {actions:?}"
    );

    // Reopen picker and click SSH remote host (`dev-box`).
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "p".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("session_picker_core_live-host-dev-box".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let ssh_actions = shell.take_pty_actions();
    assert!(
        ssh_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                host_id: Some(h),
                transport: Some(tr),
                ssh_target: Some(tgt),
                agent: Some(ag),
                program: None,
                ..
            } if h == "dev-box" && tr == "ssh" && tgt == "dev@10.0.0.5" && ag == "shell"
        )),
        "expected SSH CreateSession with host_id/transport/ssh_target/agent, got {ssh_actions:?}"
    );

    // Reopen picker, navigate via keyboard arrows to SSM host (`edge-node`, index 9) and press Enter.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "p".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                // 11 slots total (3 local + 5 agent + 2 remote + 1 plugin):
                // ArrowLeft x2 wraps 0 -> 10 (plugin) -> 9 (edge-node SSM host).
                InjectEvent::KeyTap {
                    key: "ArrowLeft".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "ArrowLeft".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "Enter".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let ssm_actions = shell.take_pty_actions();
    assert!(
        ssm_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                host_id: Some(h),
                transport: Some(tr),
                ssh_target: Some(tgt),
                ..
            } if h == "edge-node" && tr == "ssm" && tgt == "i-0abcdef1234567890"
        )),
        "expected SSM CreateSession via keyboard Enter, got {ssm_actions:?}"
    );

    // Reopen picker, ArrowLeft once wraps 0 -> 10 (plugin slot `synth`), Enter dispatches LaunchPlugin.
    let plugin_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "p".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "ArrowLeft".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "Enter".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(!plugin_res.session_picker_open);
    let plugin_actions = shell.take_pty_actions();
    assert!(
        plugin_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::LaunchPlugin {
                service_id,
                action: Some(act),
            } if service_id == "synth" && act == "open"
        )),
        "expected LaunchPlugin action for synth, got {plugin_actions:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_123_demo_session_picker_preserves_6_core_v2_cards_unchanged() -> TestResult {
    let mut shell = BoringShell::with_v16_demo_workspace();
    let clock = ManualClock::new(5_000);
    let open = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "p".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(open.session_picker_open);

    let (scene, hits) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 5_100)?;
    let core_cards: Vec<&LayoutRect> = hits
        .iter()
        .filter(|r| r.id.starts_with("session_picker_core_"))
        .collect();
    assert_eq!(
        core_cards.len(),
        6,
        "demo mode must preserve exact 6 CORE_V2_SESSIONS cards"
    );
    assert!(scene.texts.iter().any(|t| t.text == "CORE V2 SESSIONS"));
    assert!(scene.texts.iter().any(|t| t.text == "6 BUILT-IN"));
    assert!(
        !hits
            .iter()
            .any(|r| r.id.starts_with("session_picker_agent_")),
        "demo mode must not inject live agent selector pills"
    );
    Ok(())
}

#[test]
fn ticket_123_owod_loop_fetches_schema_components_discover_boxes_and_routes_picker_actions(
) -> TestResult {
    use owo_ctl::{
        read_frame, write_frame, Envelope, HelloResult, HelloSnapshot, ThemePreset,
        MAX_FRAME_BYTES, PROTOCOL_NAME, PROTOCOL_VERSION,
    };
    use owo_mux::runtime_bridge::run_owod_mux_loop;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let tmp_dir = std::env::temp_dir().join(format!(
        "owo-mux-123-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir)?;
    std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700))?;
    let sock_path = tmp_dir.join("owod.sock");
    let listener = UnixListener::bind(&sock_path)?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
    let seen_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_calls);
    let srv_stop = Arc::new(AtomicBool::new(false));
    let srv_stop_clone = Arc::clone(&srv_stop);

    let srv_handle = std::thread::spawn(move || -> Result<(), String> {
        let (mut conn, _) = listener.accept().map_err(|e| e.to_string())?;
        conn.set_read_timeout(Some(Duration::from_millis(50)))
            .map_err(|e| e.to_string())?;
        // 1. Handshake
        let hello_env = read_frame(&mut conn, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        if let Envelope::Req { id, .. } = hello_env {
            let hello_res = HelloResult {
                protocol: PROTOCOL_NAME.to_owned(),
                negotiated_protocol_version: PROTOCOL_VERSION,
                server_protocol_version: PROTOCOL_VERSION,
                server_min_protocol_version: PROTOCOL_VERSION,
                protocol_compat: None,
                daemon_version: "2.0.0".to_owned(),
                session_id: "ses_0123456789abcdef".to_owned(),
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                ping_interval_ms: 15_000,
                idle_timeout_ms: 60_000,
                capabilities: vec!["commands".into(), "state".into(), "events".into()],
                snapshot: HelloSnapshot {
                    config_rev: 7,
                    theme_preset: Some(ThemePreset::OwoBrass),
                },
                features: Vec::new(),
                client_id: Some("owo-mux-test".to_owned()),
                hub_epoch: Some(1),
            };
            let res_map = match serde_json::to_value(&hello_res) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            };
            write_frame(
                &mut conn,
                &Envelope::ResOk {
                    id,
                    result: res_map,
                },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
        }

        while !srv_stop_clone.load(Ordering::Acquire) {
            let env = match read_frame(&mut conn, MAX_FRAME_BYTES) {
                Ok(e) => e,
                Err(_) => continue,
            };
            if let Envelope::Req { id, method, params } = env {
                if let Ok(mut log) = seen_srv.lock() {
                    log.push((method.clone(), Value::Object(params.clone())));
                }
                let result: Map<String, Value> = match method.as_str() {
                    "config.get" => match json!({
                        "config_rev": 7,
                        "config": {
                            "logging.level": "warn",
                            "synth.gain": 75
                        }
                    }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "config.schema" => match json!({
                        "fields": [{
                            "key": "logging.level",
                            "value_type": { "enum": ["info", "warn", "error"] },
                            "default_value": "info",
                            "description": "Hub log level"
                        }]
                    }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "service.component.list" => match json!({
                        "components": [{
                            "service_id": "synth",
                            "display_name": "OwO Synth",
                            "state": "stopped",
                            "cold_start_supported": true,
                            "settings_meta": {
                                "category": "Audio Plugins",
                                "order": 95,
                                "properties": {
                                    "synth.gain": {
                                        "type": "integer",
                                        "title": "Master Gain",
                                        "minimum": 0,
                                        "maximum": 100,
                                        "default": 50
                                    }
                                }
                            }
                        }]
                    }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "service.discover" => match json!({
                        "products": [{
                            "service_id": "synth",
                            "version": "2.0.0",
                            "online": true,
                            "abilities": {
                                "commands": [{ "name": "synth.open" }],
                                "surfaces": [{ "surface": "synth", "title": "OwO Synth" }]
                            }
                        }]
                    }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "state.watch" => match json!({
                        "snapshot": [{
                            "service_id": "ptyd",
                            "key": "ptyd.ready",
                            "payload": { "online": true }
                        }]
                    }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "service.call" => {
                        let svc = params
                            .get("service_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let act = params.get("action").and_then(Value::as_str).unwrap_or("");
                        match (svc, act) {
                            ("ptyd", "box_status") => match json!({
                                "boxes": [{
                                    "host_id": "gpu-ssh",
                                    "transport": "ssh",
                                    "ssh_target": "ml@gpu.internal",
                                    "link_state": "connected"
                                }]
                            }) {
                                Value::Object(m) => m,
                                _ => Map::new(),
                            },
                            ("ptyd", "session_list") => match json!({ "sessions": [] }) {
                                Value::Object(m) => m,
                                _ => Map::new(),
                            },
                            _ => Map::new(),
                        }
                    }
                    _ => Map::new(),
                };
                let _ = write_frame(&mut conn, &Envelope::ResOk { id, result }, MAX_FRAME_BYTES);
            }
        }
        Ok(())
    });

    let target = MetalOffscreenTarget::new()?;
    let runtime = Arc::new(Mutex::new(owo_mux::mux_controller::MuxController::new(
        MuxRuntime::new_live(
            ManualClock::new(1_000),
            target,
            MockAudioBackend::new(),
            Some(tmp_dir.clone()),
        )?,
    )));
    let rt_loop = Arc::clone(&runtime);
    let sock_loop = sock_path.clone();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);

    let loop_handle = std::thread::spawn(move || {
        let _ = run_owod_mux_loop(&sock_loop, rt_loop, shutdown_loop);
    });

    // Wait until startup schema/component/discover/box_status all hydrate into MuxRuntime.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut hydrated = false;
    while Instant::now() < deadline {
        if let Ok(ctrl) = runtime.lock() {
            let guard = ctrl.runtime();
            let has_log = guard
                .shell()
                .settings()
                .entries()
                .iter()
                .any(|e| e.key == "logging.level" && e.current_value == json!("warn"));
            let has_gain = guard
                .shell()
                .settings()
                .entries()
                .iter()
                .any(|e| e.key == "synth.gain" && e.current_value == json!(75));
            let has_host = guard
                .shell()
                .live_remote_hosts()
                .iter()
                .any(|h| h.host_id == "gpu-ssh" && h.transport == "ssh");
            let has_plugin = guard
                .shell()
                .live_plugin_slots()
                .iter()
                .any(|p| p.service_id == "synth");
            if has_log && has_gain && has_host && has_plugin {
                hydrated = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        hydrated,
        "live owod loop must hydrate config.schema, service.component.list, service.discover, config.get, and ptyd box_status"
    );

    // Queue SSH session creation + plugin launch via live Session Picker clicks and verify wire RPCs.
    {
        let mut ctrl = runtime.lock().map_err(|_| "lock poisoned")?;
        let _ = ctrl.handle_inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "p".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("session_picker_core_live-host-gpu-ssh".into()),
                    meta: false,
                },
                InjectEvent::KeyTap {
                    key: "p".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("session_picker_core_live-plugin-synth".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        })?;
    }

    let wire_deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_ssh_create = false;
    let mut saw_plugin_call = false;
    while Instant::now() < wire_deadline {
        if let Ok(calls) = seen_calls.lock() {
            saw_ssh_create = calls.iter().any(|(m, p)| {
                m == "service.call"
                    && p.get("service_id").and_then(Value::as_str) == Some("ptyd")
                    && p.get("action").and_then(Value::as_str) == Some("session_create")
                    && p.get("arguments")
                        .and_then(|a| a.get("host_id"))
                        .and_then(Value::as_str)
                        == Some("gpu-ssh")
                    && p.get("arguments")
                        .and_then(|a| a.get("transport"))
                        .and_then(Value::as_str)
                        == Some("ssh")
                    && p.get("arguments").and_then(|a| a.get("provider")).is_none()
                    && p.get("arguments").and_then(|a| a.get("program")).is_none()
            });
            saw_plugin_call = calls.iter().any(|(m, p)| {
                m == "service.call"
                    && p.get("service_id").and_then(Value::as_str) == Some("synth")
                    && p.get("action").and_then(Value::as_str) == Some("open")
            });
            if saw_ssh_create && saw_plugin_call {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    shutdown.store(true, Ordering::Release);
    srv_stop.store(true, Ordering::Release);
    let _ = loop_handle.join();
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&tmp_dir);

    assert!(
        saw_ssh_create,
        "expected remote SSH session_create RPC with host_id/transport/provider and omitted program"
    );
    assert!(
        saw_plugin_call,
        "expected synth.open service.call RPC on plugin slot click"
    );
    Ok(())
}

#[test]
fn ticket_144_wire_scroll_omitted_pace_box_and_clean_live_replay() -> TestResult {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");

    // 1. Live MonitorSnapshot::empty_live() renders ZERO monitor_pace_sec quads or texts.
    let mut live_mw = MonitorWireState::new_live();
    assert_eq!(live_mw.replay_summary().active_session, "—");
    assert_ne!(live_mw.replay_summary().active_session, "mux-dev");

    live_mw.set_live_pty_info(Some("live-shell-42".into()), Some(17));
    assert_eq!(live_mw.replay_summary().active_session, "live-shell-42");

    live_mw.on_cmd_m(false);
    let mut mon_scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut mon_hits = Vec::new();
    live_mw.append_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &theme,
        &mut mon_scene,
        &mut mon_hits,
    );
    assert!(
        !mon_scene.quads.iter().any(|q| q.id == "monitor_pace_sec"),
        "live monitor without agent telemetry must emit zero monitor_pace_sec quads"
    );
    assert!(
        !mon_scene
            .texts
            .iter()
            .any(|t| t.id.starts_with("monitor_pace")),
        "live monitor without agent telemetry must emit zero monitor_pace texts"
    );

    // 2. Wire Inspector scales visible rows dynamically from viewport height and scrolls cleanly.
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let _ = shell.monitor_wire_mut().on_cmd_m(true);
    let total_frames = 20u64;
    for idx in 1..=total_frames {
        shell.monitor_wire_mut().record_wire_frame(
            10_000 + idx,
            "owo-mux",
            "owod",
            &format!("rpc.sample_{idx}"),
            (idx * 10) as u32,
            (idx * 32) as usize,
            json!({ "idx": idx }),
        );
    }

    let visible_wire_rows = |scene: &RenderScene| -> Vec<String> {
        scene
            .quads
            .iter()
            .filter(|q| q.id.starts_with("wire_row_"))
            .map(|q| q.id.clone())
            .collect()
    };

    let (scene0, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 10_050)?;
    let rows0 = visible_wire_rows(&scene0);
    let visible_count = rows0.len();
    assert!(
        visible_count > 6 && visible_count < total_frames as usize,
        "1440x900 viewport should dynamically fit more than 6 rows (got {visible_count})"
    );
    let expected_slice = |offset: usize| -> Vec<String> {
        (0..visible_count)
            .map(|i| format!("wire_row_{}", total_frames as usize - offset - i))
            .collect()
    };
    assert_eq!(rows0, expected_slice(0));

    let scroll_down = |dy: f64| InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::Scroll {
            x: 640.0,
            y: 360.0,
            dx: 0.0,
            dy,
        }],
        extra: Map::new(),
    };

    let res = shell.inject_batch(&scroll_down(-3.0), &clock)?;
    assert_eq!(res.dispatched[0].action, "scroll:wire_inspector=3");
    assert_eq!(shell.monitor_wire().wire_scroll_offset(), 3);
    let (scene1, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 10_060)?;
    assert_eq!(visible_wire_rows(&scene1), expected_slice(3));

    // Clamp at max bound (total_frames - visible_count).
    let max_offset = total_frames as usize - visible_count;
    let res_max = shell.inject_batch(&scroll_down(-24.0), &clock)?;
    assert_eq!(
        res_max.dispatched[0].action,
        format!("scroll:wire_inspector={max_offset}")
    );
    assert_eq!(shell.monitor_wire().wire_scroll_offset(), max_offset);
    let (scene2, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 10_070)?;
    assert_eq!(visible_wire_rows(&scene2), expected_slice(max_offset));

    // Clamp back at 0 on scroll up.
    let res_min = shell.inject_batch(&scroll_down(24.0), &clock)?;
    assert_eq!(res_min.dispatched[0].action, "scroll:wire_inspector=0");
    assert_eq!(shell.monitor_wire().wire_scroll_offset(), 0);
    Ok(())
}

#[test]
fn ticket_144_lazy_log_subscribe_real_rpc_frames_and_live_daemon_rusage() -> TestResult {
    use owo_ctl::{
        read_frame, write_frame, Envelope, ErrorCode, ErrorObject, HelloResult, HelloSnapshot,
        ThemePreset, MAX_FRAME_BYTES, PROTOCOL_NAME, PROTOCOL_VERSION,
    };
    use owo_mux::runtime_bridge::run_owod_mux_loop;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let tmp_dir = std::env::temp_dir().join(format!(
        "owo-mux-144-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir)?;
    std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700))?;
    let sock_path = tmp_dir.join("owod.sock");
    let listener = UnixListener::bind(&sock_path)?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;

    let seen_methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_methods);
    let srv_stop = Arc::new(AtomicBool::new(false));
    let srv_stop_clone = Arc::clone(&srv_stop);
    let live_pid = std::process::id();

    let delta_params_ref = json!({
        "service_id": "ptyd",
        "key": "ptyd.ready",
        "removed": false,
        "payload": { "online": true, "note": "ticket-144-real-byte-length-check-payload" }
    });
    let expected_delta_bytes = serde_json::to_vec(&delta_params_ref)?.len();
    let event_params_ref = json!({
        "topic": "config.changed",
        "payload": { "origin": "external-cli", "config_rev": 19, "detail": "ticket-144-real-event-bytes" }
    });
    let expected_event_bytes = serde_json::to_vec(&event_params_ref)?.len();

    let srv_handle = std::thread::spawn(move || -> Result<(), String> {
        let (mut conn, _) = listener.accept().map_err(|e| e.to_string())?;
        conn.set_read_timeout(Some(Duration::from_millis(40)))
            .map_err(|e| e.to_string())?;

        // Handshake
        let hello_env = read_frame(&mut conn, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
        if let Envelope::Req { id, .. } = hello_env {
            let hello_res = HelloResult {
                protocol: PROTOCOL_NAME.to_owned(),
                negotiated_protocol_version: PROTOCOL_VERSION,
                server_protocol_version: PROTOCOL_VERSION,
                server_min_protocol_version: PROTOCOL_VERSION,
                protocol_compat: None,
                daemon_version: "2.0.0".to_owned(),
                session_id: "ses_0123456789abcdef".to_owned(),
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                ping_interval_ms: 15_000,
                idle_timeout_ms: 60_000,
                capabilities: vec!["commands".into(), "state".into(), "events".into()],
                snapshot: HelloSnapshot {
                    config_rev: 19,
                    theme_preset: Some(ThemePreset::OwoBrass),
                },
                features: Vec::new(),
                client_id: Some("owo-mux-144".to_owned()),
                hub_epoch: Some(1),
            };
            let res_map = match serde_json::to_value(&hello_res) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            };
            write_frame(
                &mut conn,
                &Envelope::ResOk {
                    id,
                    result: res_map,
                },
                MAX_FRAME_BYTES,
            )
            .map_err(|e| e.to_string())?;
        }

        let mut sent_notifies = false;
        while !srv_stop_clone.load(Ordering::Acquire) {
            let env = match read_frame(&mut conn, MAX_FRAME_BYTES) {
                Ok(e) => e,
                Err(_) => continue,
            };
            if let Envelope::Req { id, method, params } = env {
                if let Ok(mut log) = seen_srv.lock() {
                    log.push(method.clone());
                }
                if method == "service.call"
                    && params.get("action").and_then(Value::as_str) == Some("box_status")
                {
                    let _ = write_frame(
                        &mut conn,
                        &Envelope::ResErr {
                            id,
                            error: ErrorObject::new(
                                ErrorCode::Unavailable,
                                "simulated box_status unavailable",
                            ),
                        },
                        MAX_FRAME_BYTES,
                    );
                    continue;
                }
                let result: Map<String, Value> = match method.as_str() {
                    "service.health" => match json!({
                        "service": "owod",
                        "hub_pid": live_pid,
                        "services": [
                            { "service_id": "ptyd", "online": true, "owner": { "pid": live_pid, "pidversion": 1 } },
                            { "service_id": "hw", "online": true, "owner": { "pid": 999_999_999u32, "pidversion": 1 } }
                        ]
                    }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "config.get" => match json!({
                        "config_rev": 19,
                        "config": { "display.biome": "slate-dark" }
                    }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "log.subscribe" => match json!({ "subscribed": true, "hub_epoch": 1 }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    "log.unsubscribe" => match json!({ "unsubscribed": true, "hub_epoch": 1 }) {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    },
                    _ => Map::new(),
                };
                let _ = write_frame(&mut conn, &Envelope::ResOk { id, result }, MAX_FRAME_BYTES);

                if method == "service.health" && !sent_notifies {
                    sent_notifies = true;
                    if let Value::Object(dp) = delta_params_ref.clone() {
                        let _ = write_frame(
                            &mut conn,
                            &Envelope::Notify {
                                method: "state.delta".into(),
                                seq: Some(1),
                                ts_ms: None,
                                params: dp,
                            },
                            MAX_FRAME_BYTES,
                        );
                    }
                    if let Value::Object(ep) = event_params_ref.clone() {
                        let _ = write_frame(
                            &mut conn,
                            &Envelope::Notify {
                                method: "event.emit".into(),
                                seq: Some(2),
                                ts_ms: None,
                                params: ep,
                            },
                            MAX_FRAME_BYTES,
                        );
                    }
                }
            }
        }
        Ok(())
    });

    let target = MetalOffscreenTarget::new()?;
    let runtime = Arc::new(Mutex::new(owo_mux::mux_controller::MuxController::new(
        MuxRuntime::new_live(
            ManualClock::new(2_000),
            target,
            MockAudioBackend::new(),
            Some(tmp_dir.clone()),
        )?,
    )));
    let rt_loop = Arc::clone(&runtime);
    let sock_loop = sock_path.clone();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);
    let loop_handle = std::thread::spawn(move || {
        let _ = run_owod_mux_loop(&sock_loop, rt_loop, shutdown_loop);
    });

    // Wait for service.health, state.delta, event.emit -> config.get, and ResErr service.call.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Ok(ctrl) = runtime.lock() {
            let frames = ctrl.runtime().shell().monitor_wire().wire_frames();
            let has_health = frames.iter().any(|f| f.method == "service.health");
            let has_cfg = frames.iter().any(|f| f.method == "config.get");
            let has_call = frames.iter().any(|f| f.method == "service.call");
            let has_delta = frames.iter().any(|f| f.method == "state.delta");
            let has_event = frames.iter().any(|f| f.method == "config.changed");
            if has_health && has_cfg && has_call && has_delta && has_event {
                ready = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !ready {
        let recorded: Vec<String> = runtime
            .lock()
            .map(|c| {
                c.runtime()
                    .shell()
                    .monitor_wire()
                    .wire_frames()
                    .iter()
                    .map(|f| f.method.clone())
                    .collect()
            })
            .unwrap_or_default();
        let seen = seen_methods.lock().map(|m| m.clone()).unwrap_or_default();
        return Err(format!(
            "expected real RPC frames and notifies; recorded={recorded:?}, seen={seen:?}"
        )
        .into());
    }

    // 1. While MonitorOverlay is Closed -> Monitor, ZERO `log.subscribe` requests were sent!
    {
        let mut ctrl = runtime.lock().map_err(|_| "rt lock poisoned")?;
        let _ = ctrl.runtime_mut().shell_mut().monitor_wire_mut().on_cmd_m(false);
    }
    std::thread::sleep(Duration::from_millis(80));
    {
        let methods = seen_methods.lock().map_err(|_| "seen lock poisoned")?;
        assert!(
            !methods.iter().any(|m| m == "log.subscribe"),
            "log.subscribe must NOT be sent while MonitorOverlay is Closed or Monitor (got {methods:?})"
        );
    }

    // 2. Verify real RPC WireFrames + zero hardcoded 24/18 us or 128/96 B notify stubs + live daemon RAM/hw.
    {
        let ctrl = runtime.lock().map_err(|_| "rt lock poisoned")?;
        let guard = ctrl.runtime();
        let frames = guard.shell().monitor_wire().wire_frames();
        for method in ["service.health", "config.get", "service.call"] {
            let frame = frames
                .iter()
                .find(|f| f.method == method)
                .ok_or_else(|| format!("missing WireFrame for RPC method {method}"))?;
            assert!(
                frame.bytes > 0,
                "RPC WireFrame for {method} must record real byte length > 0"
            );
        }
        let delta_frame = frames
            .iter()
            .find(|f| f.method == "state.delta")
            .ok_or("missing state.delta WireFrame")?;
        assert_eq!(
            delta_frame.latency_us, 0,
            "one-way state.delta must record 0 us instead of hardcoded 24 us"
        );
        assert_eq!(
            delta_frame.bytes, expected_delta_bytes,
            "state.delta must record real serialized byte length instead of hardcoded 128 B"
        );
        let event_frame = frames
            .iter()
            .find(|f| f.method == "config.changed")
            .ok_or("missing config.changed event WireFrame")?;
        assert_eq!(
            event_frame.latency_us, 0,
            "one-way event.emit must record 0 us instead of hardcoded 18 us"
        );
        assert_eq!(
            event_frame.bytes, expected_event_bytes,
            "event.emit must record real serialized byte length instead of hardcoded 96 B"
        );

        let daemons = &guard.shell().monitor_wire().snapshot().daemons;
        let owod = daemons
            .iter()
            .find(|d| d.name == "owod")
            .ok_or("missing owod daemon row")?;
        let ptyd = daemons
            .iter()
            .find(|d| d.name == "owo-ptyd")
            .ok_or("missing owo-ptyd daemon row")?;
        let hw = daemons
            .iter()
            .find(|d| d.name == "owo-hw-broker")
            .ok_or("missing owo-hw-broker daemon row")?;
        assert!(owod.online && ptyd.online);
        assert!(
            hw.online,
            "service_id=\"hw\" must show owo-hw-broker online"
        );
        assert_eq!(hw.cpu_pct, 0.0);
        assert_eq!(hw.mem_mb, 0);
        #[cfg(target_os = "macos")]
        {
            assert!(
                owod.mem_mb > 0,
                "live hub_pid must populate owod mem_mb > 0"
            );
            assert!(
                ptyd.mem_mb > 0,
                "live ptyd owner.pid must populate mem_mb > 0"
            );
        }
    }

    // 3. Enter WireInspector -> sends `log.subscribe`.
    {
        let mut ctrl = runtime.lock().map_err(|_| "rt lock poisoned")?;
        let _ = ctrl.runtime_mut().shell_mut().monitor_wire_mut().on_cmd_m(true);
    }
    let sub_deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_subscribe = false;
    while Instant::now() < sub_deadline {
        if let Ok(methods) = seen_methods.lock() {
            if methods.iter().any(|m| m == "log.subscribe") {
                saw_subscribe = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_subscribe,
        "entering MonitorOverlay::WireInspector must send log.subscribe"
    );

    // 4. Close WireInspector -> sends `log.unsubscribe`.
    {
        let mut ctrl = runtime.lock().map_err(|_| "rt lock poisoned")?;
        ctrl.runtime_mut().shell_mut().monitor_wire_mut().close();
    }
    let unsub_deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_unsubscribe = false;
    while Instant::now() < unsub_deadline {
        if let Ok(methods) = seen_methods.lock() {
            if methods.iter().any(|m| m == "log.unsubscribe") {
                saw_unsubscribe = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_unsubscribe,
        "closing MonitorOverlay::WireInspector must send log.unsubscribe"
    );

    shutdown.store(true, Ordering::Release);
    srv_stop.store(true, Ordering::Release);
    let _ = loop_handle.join();
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}

fn ticket_145_schema() -> Value {
    json!({
        "fields": [
            {
                "key": "custom.enabled",
                "title": "Custom Enabled",
                "value_type": "bool",
                "default_value": false,
                "description": "Generic toggle widget"
            },
            {
                "key": "custom.log_level",
                "title": "Custom Log Level",
                "value_type": { "enum": ["debug", "info", "warn"] },
                "default_value": "info",
                "description": "Generic select widget"
            },
            {
                "key": "custom.opacity",
                "title": "Custom Opacity",
                "value_type": { "float": { "min": 0.0, "max": 1.0 } },
                "x-owo-widget": "slider",
                "default_value": 0.5,
                "description": "Generic slider widget"
            },
            {
                "key": "custom.max_tabs",
                "title": "Custom Max Tabs",
                "value_type": { "integer": { "min": 1, "max": 3 } },
                "default_value": 2,
                "description": "Generic number widget"
            },
            {
                "key": "custom.label",
                "title": "Custom Label",
                "value_type": "string",
                "default_value": "alpha",
                "description": "Generic text widget"
            },
            {
                "key": "custom.work_dir",
                "title": "Custom Work Dir",
                "value_type": "string",
                "x-owo-widget": "path",
                "default_value": "~/.owo/work",
                "description": "Generic path widget"
            },
            {
                "key": "custom.provider_credential",
                "title": "Custom Provider Ref",
                "value_type": "string",
                "x-owo-secret-ref": true,
                "description": "Generic secret widget"
            },
            {
                "key": "custom.build_id",
                "title": "Custom Build ID",
                "value_type": "string",
                "default_value": "v2-locked",
                "readOnly": true,
                "description": "Generic read-only widget"
            }
        ]
    })
}

#[test]
fn ticket_145_generic_schema_widgets_hit_rects_click_and_validation() -> TestResult {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");

    let mut settings = SettingsViewState::with_core_defaults();
    let added = settings.ingest_config_schema(&ticket_145_schema())?;
    assert_eq!(added, 8);
    settings.toggle_open();
    settings.select_category("custom");
    assert_eq!(settings.visible_entries().len(), 8);

    // Verify parsed widget variants.
    let expected_widgets = [
        ("custom.enabled", SettingWidget::Toggle),
        ("custom.log_level", SettingWidget::Select),
        ("custom.opacity", SettingWidget::Slider),
        ("custom.max_tabs", SettingWidget::Number),
        ("custom.label", SettingWidget::Text),
        ("custom.work_dir", SettingWidget::Path),
        ("custom.provider_credential", SettingWidget::Secret),
        ("custom.build_id", SettingWidget::ReadOnly),
    ];
    for (key, expected) in expected_widgets {
        let entry = settings
            .entries()
            .iter()
            .find(|e| e.key == key)
            .ok_or_else(|| format!("missing entry {key}"))?;
        assert_eq!(entry.widget, expected, "unexpected widget for {key}");
    }

    // Collect rendered quads + hit_rects across scroll offsets 0 and 4 so all 8 cards render.
    let mut all_quad_kinds: Vec<(String, String)> = Vec::new();
    let mut all_hit_ids: Vec<String> = Vec::new();
    for offset in [0usize, 4usize] {
        settings.set_scroll_offset(offset);
        let mut scene = RenderScene::new(
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        settings.append_settings_modal_scene(
            f64::from(DEFAULT_CAPTURE_WIDTH),
            f64::from(DEFAULT_CAPTURE_HEIGHT),
            &theme,
            &mut scene,
            &mut hits,
        );
        for q in &scene.quads {
            all_quad_kinds.push((q.id.clone(), q.kind.clone()));
        }
        for r in &hits {
            all_hit_ids.push(r.id.clone());
        }
    }
    settings.set_scroll_offset(0);

    let expected_actions = [
        "settings_toggle_custom.enabled",
        "settings_select_custom.log_level",
        "settings_dec_custom.opacity",
        "settings_edit_custom.opacity",
        "settings_inc_custom.opacity",
        "settings_dec_custom.max_tabs",
        "settings_edit_custom.max_tabs",
        "settings_inc_custom.max_tabs",
        "settings_edit_custom.label",
        "settings_edit_custom.work_dir",
        "settings_edit_custom.provider_credential",
    ];
    for action_id in expected_actions {
        assert!(
            all_quad_kinds
                .iter()
                .any(|(id, kind)| id == action_id && kind == "settings_action"),
            "expected settings_action quad for {action_id}"
        );
        assert!(
            all_hit_ids.iter().any(|id| id == action_id),
            "expected hit_rect for {action_id}"
        );
    }

    // ReadOnly must remain decoration and non-clickable.
    assert!(
        all_quad_kinds
            .iter()
            .any(|(id, kind)| id == "settings_ctrl_custom.build_id" && kind == "decoration"),
        "ReadOnly control must stay decoration"
    );
    assert!(
        !all_hit_ids.iter().any(
            |id| id == "settings_ctrl_custom.build_id" || id == "settings_edit_custom.build_id"
        ),
        "ReadOnly control must not emit an interactive hit_rect"
    );

    // 1. Toggle click flips bool and bumps config_rev.
    let rev0 = settings.config_rev();
    assert!(settings.apply_click("settings_toggle_custom.enabled", 100));
    assert_eq!(settings.config_rev(), rev0 + 1);
    assert_eq!(
        settings
            .entries()
            .iter()
            .find(|e| e.key == "custom.enabled")
            .map(|e| &e.current_value),
        Some(&json!(true))
    );

    // 2. Select click cycles options and bumps config_rev.
    assert!(settings.apply_click("settings_select_custom.log_level", 110));
    assert_eq!(settings.config_rev(), rev0 + 2);
    assert_eq!(
        settings
            .entries()
            .iter()
            .find(|e| e.key == "custom.log_level")
            .map(|e| &e.current_value),
        Some(&json!("warn"))
    );

    // 3. Slider inc/dec steps within [0.0, 1.0].
    assert!(settings.apply_click("settings_inc_custom.opacity", 120));
    let op_inc = settings
        .entries()
        .iter()
        .find(|e| e.key == "custom.opacity")
        .and_then(|e| e.current_value.as_f64())
        .ok_or("missing custom.opacity")?;
    assert!((op_inc - 0.6).abs() < 1e-6, "expected 0.6, got {op_inc}");
    assert!(settings.apply_click("settings_dec_custom.opacity", 130));
    let op_dec = settings
        .entries()
        .iter()
        .find(|e| e.key == "custom.opacity")
        .and_then(|e| e.current_value.as_f64())
        .ok_or("missing custom.opacity")?;
    assert!((op_dec - 0.5).abs() < 1e-6, "expected 0.5, got {op_dec}");

    // 4. Number inc/dec steps and clamps to [1, 3].
    assert!(settings.apply_click("settings_inc_custom.max_tabs", 140));
    assert_eq!(
        settings
            .entries()
            .iter()
            .find(|e| e.key == "custom.max_tabs")
            .map(|e| &e.current_value),
        Some(&json!(3))
    );
    let rev_at_max = settings.config_rev();
    assert!(settings.apply_click("settings_inc_custom.max_tabs", 150));
    assert_eq!(
        settings
            .entries()
            .iter()
            .find(|e| e.key == "custom.max_tabs")
            .map(|e| &e.current_value),
        Some(&json!(3)),
        "inc must clamp at max=3"
    );
    assert_eq!(settings.config_rev(), rev_at_max);
    assert!(settings.apply_click("settings_dec_custom.max_tabs", 160));
    assert!(settings.apply_click("settings_dec_custom.max_tabs", 170));
    assert!(settings.apply_click("settings_dec_custom.max_tabs", 180));
    assert_eq!(
        settings
            .entries()
            .iter()
            .find(|e| e.key == "custom.max_tabs")
            .map(|e| &e.current_value),
        Some(&json!(1)),
        "dec must clamp at min=1"
    );

    // 5. Inline edit for Text, Path, Number (valid & invalid), and Secret (raw rejected + valid ref accepted).
    assert!(settings.apply_click("settings_edit_custom.label", 200));
    assert!(settings.has_active_edit());
    settings.append_edit_text("-beta");
    let committed = settings.commit_active_edit(210)?;
    assert_eq!(committed.as_deref(), Some("custom.label"));
    assert!(!settings.has_active_edit());
    assert_eq!(
        settings
            .entries()
            .iter()
            .find(|e| e.key == "custom.label")
            .map(|e| &e.current_value),
        Some(&json!("alpha-beta"))
    );

    assert!(settings.apply_click("settings_edit_custom.work_dir", 220));
    for _ in 0..4 {
        settings.backspace_edit_text();
    }
    settings.append_edit_text("repo");
    assert_eq!(
        settings.commit_active_edit(230)?.as_deref(),
        Some("custom.work_dir")
    );
    assert_eq!(
        settings
            .entries()
            .iter()
            .find(|e| e.key == "custom.work_dir")
            .map(|e| &e.current_value),
        Some(&json!("~/.owo/repo"))
    );

    // Number inline edit rejects out-of-bounds value with inline error & no rev bump.
    assert!(settings.apply_click("settings_edit_custom.max_tabs", 240));
    settings.backspace_edit_text();
    settings.append_edit_text("99");
    let rev_before_bad_num = settings.config_rev();
    assert!(matches!(
        settings.commit_active_edit(250),
        Err(SettingsError::InvalidValue(_))
    ));
    assert_eq!(settings.config_rev(), rev_before_bad_num);
    assert!(settings
        .active_edit()
        .and_then(|d| d.error.as_ref())
        .is_some());
    settings.backspace_edit_text();
    settings.backspace_edit_text();
    settings.append_edit_text("2");
    assert_eq!(
        settings.commit_active_edit(260)?.as_deref(),
        Some("custom.max_tabs")
    );
    assert_eq!(settings.config_rev(), rev_before_bad_num + 1);

    // Secret inline edit: raw value rejected with inline validation error, masked in rendered card,
    // no config_rev mutation; valid reference commits cleanly.
    settings.set_scroll_offset(4);
    assert!(settings.apply_click("settings_edit_custom.provider_credential", 270));
    settings.append_edit_text("plain-unwrapped-input-value");
    let rev_before_bad_ref = settings.config_rev();
    let bad_res = settings.commit_active_edit(280);
    assert!(matches!(bad_res, Err(SettingsError::RawSecretRejected(_))));
    assert_eq!(settings.config_rev(), rev_before_bad_ref);
    assert!(settings.has_active_edit());

    let mut err_scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut err_hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &theme,
        &mut err_scene,
        &mut err_hits,
    );
    assert!(
        err_scene
            .texts
            .iter()
            .any(|t| t.id == "settings_edit_err_custom.provider_credential"),
        "inline validation error must render on the card"
    );
    assert!(
        !err_scene
            .texts
            .iter()
            .any(|t| t.text.contains("plain-unwrapped-input-value")),
        "raw typed value on Secret card must stay masked and never render in SceneText"
    );

    // Cancel and re-open to commit a valid keychain reference.
    assert!(settings.cancel_active_edit());
    assert!(!settings.has_active_edit());
    assert!(settings.apply_click("settings_edit_custom.provider_credential", 290));
    settings.append_edit_text("keychain://owo/anthropic_api_key");
    assert_eq!(
        settings.commit_active_edit(300)?.as_deref(),
        Some("custom.provider_credential")
    );
    assert_eq!(settings.config_rev(), rev_before_bad_ref + 1);
    assert!(!settings.has_active_edit());

    // Category change and close cancel active edit cleanly.
    assert!(settings.apply_click("settings_edit_custom.label", 310));
    assert!(settings.has_active_edit());
    settings.select_category("display");
    assert!(!settings.has_active_edit());

    settings.select_category("custom");
    assert!(settings.apply_click("settings_edit_custom.label", 320));
    assert!(settings.has_active_edit());
    settings.close();
    assert!(!settings.has_active_edit());

    Ok(())
}

#[test]
fn ticket_145_history_bar_and_card_preview_redact_secret_uris() -> TestResult {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");

    let mut settings = SettingsViewState::with_core_defaults();
    let _ = settings.ingest_config_schema(&ticket_145_schema())?;
    settings.toggle_open();
    settings.select_category("custom");
    settings.set_scroll_offset(4);

    for candidate in [
        "keychain://owo/anthropic_api_key",
        "x-owo-secret-ref://owo/provider_slot",
    ] {
        let _ = settings.set_value("custom.provider_credential", json!(candidate), 400)?;
        let mut scene = RenderScene::new(
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        settings.append_settings_modal_scene(
            f64::from(DEFAULT_CAPTURE_WIDTH),
            f64::from(DEFAULT_CAPTURE_HEIGHT),
            &theme,
            &mut scene,
            &mut hits,
        );
        let last_change = scene
            .texts
            .iter()
            .find(|t| t.id == "settings_last_change_txt")
            .ok_or("missing settings_last_change_txt")?;
        assert!(
            last_change.text.contains("[REDACTED]"),
            "history bar must display [REDACTED] for secret change"
        );
        assert!(
            !last_change.text.contains("keychain://")
                && !last_change.text.contains("x-owo-secret-ref://"),
            "history bar must never expose raw reference URIs"
        );
        assert!(
            !scene
                .texts
                .iter()
                .any(|t| t.text.contains("keychain://") || t.text.contains("x-owo-secret-ref://")),
            "no SceneText in Settings modal may expose raw reference URIs"
        );
    }

    // Even if a generic Text entry stores a keychain URI string, both card preview and history bar redact it.
    let _ = settings.set_value("custom.label", json!("keychain://owo/accidental_ref"), 410)?;
    let label_entry = settings
        .entries()
        .iter()
        .find(|e| e.key == "custom.label")
        .ok_or("missing custom.label")?;
    assert_eq!(label_entry.display_value(), "[REDACTED]");

    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &theme,
        &mut scene,
        &mut hits,
    );
    let last_change = scene
        .texts
        .iter()
        .find(|t| t.id == "settings_last_change_txt")
        .ok_or("missing settings_last_change_txt")?;
    assert!(last_change.text.contains("[REDACTED]"));
    assert!(!last_change.text.contains("keychain://"));

    Ok(())
}

#[test]
fn ticket_145_shell_keyboard_routing_for_inline_edit_and_card_activation() -> TestResult {
    let clock = ManualClock::new(5_000);
    let mut shell = BoringShell::new();
    let _ = shell
        .settings_mut()
        .ingest_config_schema(&ticket_145_schema())?;
    shell.settings_mut().is_open = true;
    shell.settings_mut().select_category("custom");

    let send_events = |shell: &mut BoringShell, events: Vec<InjectEvent>| {
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events,
                extra: Map::new(),
            },
            &clock,
        )
    };
    let key_tap = |key: &str| InjectEvent::KeyTap {
        key: key.into(),
        modifiers: Vec::new(),
        count: 1,
    };

    // 1. Click settings_edit_custom.label via PointerClick on rendered hit rect -> typing mutates
    //    draft (not search_query), backspace edits draft, Escape cancels edit without closing modal.
    let (_, hits0) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 5_000)?;
    let edit_rect = find_rect(&hits0, "settings_edit_custom.label")
        .ok_or("missing settings_edit_custom.label hit rect")?;
    let click_res = send_events(
        &mut shell,
        vec![InjectEvent::PointerClick {
            target_id: None,
            x: edit_rect.x + edit_rect.width * 0.5,
            y: edit_rect.y + edit_rect.height * 0.5,
            button: Some("left".into()),
            count: 1,
            meta: false,
        }],
    )?;
    assert_eq!(
        click_res.dispatched[0].action,
        "click:settings:settings_edit_custom.label"
    );
    assert!(shell.settings().has_active_edit());
    assert!(shell.settings().search_query().is_empty());

    let text_res = send_events(
        &mut shell,
        vec![InjectEvent::Text {
            text: "-draft".into(),
        }],
    )?;
    assert_eq!(text_res.dispatched[0].action, "text:settings_edit");
    assert!(
        shell.settings().search_query().is_empty(),
        "typing during active edit must NOT mutate search_query"
    );
    assert_eq!(
        shell.settings().active_edit().map(|d| d.buffer.as_str()),
        Some("alpha-draft")
    );

    let bs_res = send_events(&mut shell, vec![key_tap("backspace")])?;
    assert_eq!(
        bs_res.dispatched[0].action,
        "key_tap:backspace->settings_edit"
    );
    assert_eq!(
        shell.settings().active_edit().map(|d| d.buffer.as_str()),
        Some("alpha-draf")
    );

    let esc_res = send_events(&mut shell, vec![key_tap("escape")])?;
    assert_eq!(
        esc_res.dispatched[0].action,
        "key_tap:escape->settings_cancel_edit"
    );
    assert!(!shell.settings().has_active_edit());
    assert!(
        shell.settings().is_open,
        "Escape during active edit must cancel edit WITHOUT closing Settings modal"
    );

    // 2. Focus card list -> Enter on custom.label (index 4) starts edit, type, Enter commits.
    shell.settings_mut().set_focus_in_cards(true);
    let rev_before = shell.settings().config_rev();
    let open_edit = send_events(&mut shell, vec![key_tap("enter")])?;
    assert_eq!(
        open_edit.dispatched[0].action,
        "key_tap:enter->settings_activate:custom.label"
    );
    assert!(shell.settings().has_active_edit());

    let commit_res = send_events(
        &mut shell,
        vec![
            InjectEvent::Text {
                text: "-saved".into(),
            },
            key_tap("enter"),
        ],
    )?;
    assert_eq!(
        commit_res.dispatched[1].action,
        "key_tap:enter->settings_commit:custom.label"
    );
    assert!(!shell.settings().has_active_edit());
    assert_eq!(shell.settings().config_rev(), rev_before + 1);
    assert_eq!(
        shell
            .settings()
            .entries()
            .iter()
            .find(|e| e.key == "custom.label")
            .map(|e| &e.current_value),
        Some(&json!("alpha-saved"))
    );

    // 3. Keyboard Right on focused Number card (custom.max_tabs at index 3) steps value.
    let _ = shell.settings_mut().step_focused_card(-1);
    let rev_num = shell.settings().config_rev();
    let step_res = send_events(&mut shell, vec![key_tap("arrowright")])?;
    assert_eq!(
        step_res.dispatched[0].action,
        "nav:right->settings_cycle:custom.max_tabs"
    );
    assert_eq!(shell.settings().config_rev(), rev_num + 1);
    assert_eq!(
        shell
            .settings()
            .entries()
            .iter()
            .find(|e| e.key == "custom.max_tabs")
            .map(|e| &e.current_value),
        Some(&json!(3))
    );

    // 4. Keyboard Enter on Secret card (index 6): invalid raw input stays open with inline error,
    //    Escape cancels without closing modal, then valid reference commits and renders redacted.
    for _ in 0..3 {
        let _ = shell.settings_mut().step_focused_card(1);
    }
    let rev_sec = shell.settings().config_rev();
    let bad_sec = send_events(
        &mut shell,
        vec![
            key_tap("enter"),
            InjectEvent::Text {
                text: "not-a-valid-ref".into(),
            },
            key_tap("enter"),
        ],
    )?;
    assert_eq!(
        bad_sec.dispatched[2].action,
        "key_tap:enter->settings_edit_invalid"
    );
    assert!(shell.settings().has_active_edit());
    assert_eq!(shell.settings().config_rev(), rev_sec);

    let _ = send_events(&mut shell, vec![key_tap("escape")])?;
    assert!(shell.settings().is_open);
    assert!(!shell.settings().has_active_edit());

    let good_sec = send_events(
        &mut shell,
        vec![
            key_tap("enter"),
            InjectEvent::Text {
                text: "keychain://owo/anthropic_api_key".into(),
            },
            key_tap("enter"),
        ],
    )?;
    assert_eq!(
        good_sec.dispatched[2].action,
        "key_tap:enter->settings_commit:custom.provider_credential"
    );
    assert_eq!(shell.settings().config_rev(), rev_sec + 1);
    let (sec_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 5_100)?;
    let last_change = sec_scene
        .texts
        .iter()
        .find(|t| t.id == "settings_last_change_txt")
        .ok_or("missing settings_last_change_txt")?;
    assert!(last_change.text.contains("[REDACTED]"));
    assert!(!last_change.text.contains("keychain://"));

    // 5. Keyboard Enter on ReadOnly card (index 7) is a no-op.
    let _ = shell.settings_mut().step_focused_card(1);
    let ro_res = send_events(&mut shell, vec![key_tap("enter")])?;
    assert_eq!(ro_res.dispatched[0].action, "key_tap:enter->settings_noop");
    assert!(!shell.settings().has_active_edit());

    // 6. Escape when no active edit closes the Settings modal.
    let close_res = send_events(&mut shell, vec![key_tap("escape")])?;
    assert_eq!(
        close_res.dispatched[0].action,
        "key_tap:escape->close_overlays"
    );
    assert!(!shell.settings().is_open);

    Ok(())
}

#[test]
fn ticket_245_cmd_n_double_tap_preset_creator_launch_default_and_delete() -> TestResult {
    let parent_dir = std::env::temp_dir().join(format!(
        "owo-mux-245-modal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&parent_dir)?;
    let parent_str = parent_dir.to_string_lossy().into_owned();

    let mut shell = BoringShell::with_v16_live_workspace(Some(parent_dir.clone()), None);
    let clock = ManualClock::new(1_770_000_010_000);

    // 1. Double-tap Cmd+N opens Session Picker without spawning a stray session.
    let open = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "n".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(open.session_picker_open);
    assert!(shell.take_pty_actions().is_empty());

    // 2. Click "+ New Preset", fill out preset fields, cycle to New Folder, set as Cmd+N default, Save.
    let click = |id: &str| InjectEvent::PointerClick {
        x: 0.0,
        y: 0.0,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.to_owned()),
        meta: false,
    };
    let text = |s: &str| InjectEvent::Text { text: s.to_owned() };
    let cmd_a_bs = |_: ()| {
        vec![
            InjectEvent::KeyTap {
                key: "a".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "backspace".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ]
    };

    let mut create_events = vec![
        click("session_picker_new_preset"),
        text("Agy + Matt Pocock Skills"),
        click("session_picker_preset_cmd"),
    ];
    create_events.extend(cmd_a_bs(()));
    create_events.push(text("agy --dangerously-skip-permissions"));
    create_events.push(click("session_picker_preset_ws_mode")); // Current -> New Folder
    create_events.push(click("session_picker_preset_ws_path"));
    create_events.extend(cmd_a_bs(()));
    create_events.push(text(&parent_str));
    create_events.push(click("session_picker_preset_ws_prefix"));
    create_events.extend(cmd_a_bs(()));
    create_events.push(text("agy-ws"));
    create_events.push(click("session_picker_preset_setup"));
    create_events.push(text("mkdir -p .skills && echo ready > .skills/ok"));
    create_events.push(click("session_picker_preset_icon_helper"));
    create_events.push(click("session_picker_preset_default_toggle"));
    create_events.push(click("session_picker_preset_save"));

    let saved = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: create_events,
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(saved.session_picker_open);
    assert!(!shell.session_picker_creating_preset());
    assert_eq!(shell.custom_session_presets().len(), 1);
    let preset_id = shell.custom_session_presets()[0].id.clone();
    assert_eq!(preset_id, "agy-matt-pocock-skills");
    assert_eq!(
        shell.custom_session_presets()[0].icon.as_deref(),
        Some("helper")
    );
    assert_eq!(shell.default_session_preset(), Some(preset_id.as_str()));

    // Verify custom preset card, ★ default button, Edit, × delete button, and icon render inside modal bounds.
    let (scene, hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        1_770_000_010_100,
    )?;
    let modal_rect = find_rect(&hits, "session_picker").ok_or("missing session_picker")?;
    for id in [
        format!("session_picker_custom_{preset_id}"),
        format!("session_picker_custom_default_{preset_id}"),
        format!("session_picker_edit_{preset_id}"),
        format!("session_picker_custom_del_{preset_id}"),
    ] {
        let r = find_rect(&hits, &id).ok_or_else(|| format!("missing hit rect {id}"))?;
        assert!(
            r.x >= modal_rect.x
                && r.y >= modal_rect.y
                && r.x + r.width <= modal_rect.x + modal_rect.width + 0.5
                && r.y + r.height <= modal_rect.y + modal_rect.height + 0.5,
            "hit rect {id} overflowed modal bounds"
        );
    }
    let icon_id = format!("session_picker_custom_{preset_id}_icon");
    let icon_px_prefix = format!("{icon_id}_px_");
    assert!(
        scene.sprites.iter().any(|s| s.id == icon_id)
            || scene
                .quads
                .iter()
                .any(|q| q.id.starts_with(&icon_px_prefix)),
        "custom tile card must render its chosen PxIcon"
    );
    assert!(scene.texts.iter().any(|t| t.text == "CUSTOM PRESETS"));
    assert!(scene.texts.iter().any(|t| t.text == "★ ⌘N"));

    // 3. Type optional name override and launch the custom preset directly from Cmd+N x2 modal.
    let launch_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                text("Sprint 42"),
                click(&format!("session_picker_custom_{preset_id}")),
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(!launch_res.session_picker_open);
    let modal_actions = shell.take_pty_actions();
    assert!(
        matches!(modal_actions.as_slice(), [PtyShellAction::CreateSession {
        preset_id: Some(id), title, agent: Some(agent), program: None, args, ..
    }] if id == &preset_id && title == "Sprint 42" && agent == "agy" && args.is_empty())
    );
    assert_eq!(std::fs::read_dir(&parent_dir)?.count(), 0);

    // Single-tap dispatches one launch by ID. Only ptyd creates directories.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "n".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(shell.has_pending_chords());
    assert!(shell.poll_pending_chords(1_770_000_010_000 + owo_mux::headless::DOUBLE_TAP_WINDOW_MS));
    let quick_actions = shell.take_pty_actions();
    assert!(
        matches!(quick_actions.as_slice(), [PtyShellAction::CreateSession {
        preset_id: Some(id), title, program: None, args, ..
    }] if id == &preset_id && title == "Agy + Matt Pocock Skills" && args.is_empty())
    );
    assert_eq!(std::fs::read_dir(&parent_dir)?.count(), 0);

    // 5. Reopen Cmd+N x2 and delete the custom preset; default resets cleanly to shell.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "n".into(),
                    modifiers: vec!["cmd".into()],
                    count: 2,
                },
                click(&format!("session_picker_custom_del_{preset_id}")),
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(shell.custom_session_presets().is_empty());
    assert_eq!(shell.default_session_preset(), None);

    let _ = std::fs::remove_dir_all(&parent_dir);
    Ok(())
}

#[test]
fn ticket_245_settings_default_cmd_n_selector_and_preset_controls() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "owo-mux-245-settings-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir)?;

    let mut shell = BoringShell::with_v16_live_workspace(Some(dir.clone()), None);
    let clock = ManualClock::new(20_000);

    let custom = owo_mux::session_presets::CustomSessionPreset {
        id: "agy-fast".into(),
        name: "Agy Fast".into(),
        agent_kind: "agy".into(),
        icon: Some("buddy".into()),
        workspace_mode: owo_mux::session_presets::SessionWorkspaceMode::Current,
        setup_commands: Vec::new(),
        command: "agy".into(),
        args: vec!["--dangerously-skip-permissions".into()],
        auth_providers: Vec::new(),
    };
    shell.upsert_custom_session_preset(custom, false, 20_000)?;
    assert_eq!(shell.default_session_preset(), None);
    let default_entry = shell
        .settings()
        .entries()
        .iter()
        .find(|e| e.key == "mux.default_session_preset")
        .ok_or("missing mux.default_session_preset entry")?;
    assert_eq!(
        default_entry.options,
        vec!["shell".to_owned(), "agy-fast".to_owned()],
        "Settings default preset options must list only real tiles (shell + custom presets), not 9 models"
    );

    // Open Global Settings (Cmd+,) and select OwO Mux category.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: ",".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_cat_mux".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(shell.settings().is_open);

    // Scroll to ensure both preset cards are visible and inspect hitboxes.
    shell.settings_mut().set_scroll_offset(2);
    let (_scene, hits) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 20_100)?;
    for expected_id in [
        "settings_val_mux.default_session_preset_cycle",
        "settings_preset_default_agy-fast",
        "settings_preset_delete_agy-fast",
    ] {
        assert!(
            find_rect(&hits, expected_id).is_some(),
            "missing settings control hitbox {expected_id}"
        );
    }

    // One-click Set Default in Settings immediately drives subsequent single-tap Cmd+N.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_preset_default_agy-fast".into()),
                    meta: false,
                },
                InjectEvent::KeyTap {
                    key: "escape".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(!shell.settings().is_open);
    assert_eq!(shell.default_session_preset(), Some("agy-fast"));

    let _ = shell.take_pty_actions();
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "n".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(shell.poll_pending_chords(20_000 + owo_mux::headless::DOUBLE_TAP_WINDOW_MS));
    let actions = shell.take_pty_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                title,
                agent: Some(ag),
                preset_id: Some(id),
                program: None,
                args,
                ..
            } if title == "Agy Fast"
                && ag == "agy"
                && id == "agy-fast"
                && args.is_empty()
        )),
        "expected Cmd+N to execute Settings-chosen Agy Fast preset, got {actions:?}"
    );

    // Cycle Default Cmd+N Action in Settings & delete custom preset.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: ",".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_val_mux.default_session_preset_cycle".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    // Cycling past last custom preset wraps back to "shell" (None).
    assert_eq!(shell.default_session_preset(), None);

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("settings_preset_delete_agy-fast".into()),
                meta: false,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert!(shell.custom_session_presets().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_479_dynamic_auth_provider_chips_height_toggles_and_no_agy_gemini_collision() -> TestResult
{
    use owo_ctl::agent_registry::{AgentManifest, AgentRegistry};

    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let clock = ManualClock::new(30_000);

    // Register a custom agent declaring its own auth_provider to prove dynamic chip expansion.
    let reg = AgentRegistry::from_manifests([AgentManifest {
        schema_version: 1,
        id: "pi".into(),
        name: "Pi Coding Agent".into(),
        short_label: Some("Pi".into()),
        monogram: Some("PI".into()),
        command: Some("pi".into()),
        args: Vec::new(),
        process_aliases: vec!["pi".into()],
        icon: Some("helper".into()),
        auth_provider: Some("pi_cloud".into()),
        show_in_picker: true,
        effort_args: Default::default(),
        initial_prompt_mode: None,
    }]);
    shell.set_agent_registry(reg);

    // Must include `gemini`, all decoupled `ModelApi`/`CloudAuth` providers, and `pi_cloud`.
    let provider_ids: Vec<&str> = shell
        .settings()
        .available_auth_providers()
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    for expected in [
        "gh",
        "aws",
        "tailscale",
        "anthropic",
        "openai",
        "google",
        "bedrock",
        "vertex",
        "openrouter",
        "xai",
        "kimi",
        "local",
        "agy",
        "gemini",
        "claude",
        "codex",
        "grok",
        "pi_cloud",
    ] {
        assert!(
            provider_ids.contains(&expected),
            "available_auth_providers missing expected provider"
        );
    }

    // Open Settings -> Auth category and verify dynamic card height > legacy 104px + every chip fits.
    shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: ",".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_cat_auth".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let (scene, hits) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 30_100)?;
    let card = scene
        .quads
        .iter()
        .find(|q| q.id == "settings_row_auth.enabled_providers")
        .ok_or("missing auth.enabled_providers card quad")?;
    assert!(
        card.height > 104.0,
        "dynamic auth card height ({}) must grow beyond legacy 104.0px for 18 providers",
        card.height
    );
    for pid in [
        "gemini",
        "agy",
        "anthropic",
        "openai",
        "openrouter",
        "pi_cloud",
    ] {
        let chip = find_rect(&hits, &format!("settings_auth_prov_{pid}"))
            .ok_or_else(|| format!("missing chip hitbox for {pid}"))?;
        assert!(
            chip.y >= card.y && chip.y + chip.height <= card.y + card.height + 0.5,
            "chip {pid} ({}..{}) overflowed card ({}..{})",
            chip.y,
            chip.y + chip.height,
            card.y,
            card.y + card.height
        );
    }

    // Toggling `gemini` off must leave `agy` enabled; toggling `anthropic` on adds it cleanly.
    shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_auth_prov_gemini".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_auth_prov_anthropic".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let enabled: Vec<String> = shell
        .settings()
        .entries()
        .iter()
        .find(|e| e.key == "auth.enabled_providers")
        .and_then(|e| e.current_value.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    assert!(!enabled.iter().any(|p| p == "gemini"));
    assert!(enabled.iter().any(|p| p == "agy"));
    assert!(enabled.iter().any(|p| p == "anthropic"));

    // Untrusted/unknown/secret provider click targets must fail closed without mutating config.
    assert!(!shell
        .settings_mut()
        .apply_click("settings_auth_prov_unknown_rogue", 30_200));
    assert!(!shell
        .settings_mut()
        .apply_click("settings_auth_prov_", 30_201));

    // Removing the custom agent cleans up its custom auth chip from Settings.
    shell.set_agent_registry(AgentRegistry::with_builtins());
    assert!(!shell
        .settings()
        .available_auth_providers()
        .iter()
        .any(|(id, _)| id == "pi_cloud"));
    Ok(())
}

#[test]
fn monitor_renders_pe_cluster_cpu_header_core_labels_and_activity_monitor_ram_legend() -> TestResult
{
    let registry = common::registry_with_shipped_biomes();
    let boring = registry.resolve("slate-dark");
    let mut mw = MonitorWireState::new();
    {
        let snap = mw.snapshot_mut();
        // 4 pegged E-cores + 8 idle P-cores
        snap.cpu_cores = vec![100, 100, 100, 100, 0, 0, 0, 0, 0, 0, 0, 0];
        snap.cpu_p_core_count = 8;
        snap.cpu_e_core_count = 4;
        snap.ram_active_gb = 12.0;
        snap.ram_wired_gb = 4.5;
        snap.ram_cached_gb = 3.5;
        snap.ram_total_gb = 64.0;
    }
    mw.on_cmd_m(false);
    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        boring.tokens.bg,
        &boring.skin,
        boring.chrome_style,
    );
    let mut hits = Vec::new();
    mw.append_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &boring,
        &mut scene,
        &mut hits,
    );
    assert!(
        scene
            .texts
            .iter()
            .any(|t| t.text == "P:0% E:100% | 12 CORES"),
        "heterogeneous P/E topology must display P:0% E:100% | 12 CORES"
    );
    assert!(scene.texts.iter().any(|t| t.text == "E0"));
    assert!(scene.texts.iter().any(|t| t.text == "E3"));
    assert!(scene.texts.iter().any(|t| t.text == "P0"));
    assert!(scene.texts.iter().any(|t| t.text == "P7"));
    assert!(scene.texts.iter().any(|t| t.text == "20.0 / 64 GB"));
    assert!(scene.texts.iter().any(|t| t.text == "App 12.0 GB"));
    assert!(scene.texts.iter().any(|t| t.text == "Wired 4.5 GB"));
    assert!(scene.texts.iter().any(|t| t.text == "Compressed 3.5 GB"));
    Ok(())
}

#[test]
fn ticket_577_print_session_shows_contextual_agent_and_terminal_keeps_tabs() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;

    let clock = ManualClock::new(50_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let term_sid = shell.left_rail().active_session_id().to_owned();

    // 1. Baseline terminal session renders Tickets | Speak | Artifacts tabs (no ctx_agent).
    let (term_scene, term_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    assert!(find_rect(&term_hits, "right_tab_tickets").is_some());
    assert!(find_rect(&term_hits, "right_tab_speak").is_some());
    assert!(find_rect(&term_hits, "right_tab_files").is_some());
    assert!(find_rect(&term_hits, "ctx_agent_terminal").is_none());
    assert!(term_scene.texts.iter().any(|t| t.text == "ACTIVE TICKETS"));
    assert!(!shell.right_panel().is_contextual_agent_active());

    // 2. Register and focus a `print:h2c` session grounded in live PrintViewState.
    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 64,
        "layer_current": 96,
        "layer_total": 150,
        "remaining_mins": 22,
        "nozzle_c": 220.0,
        "nozzle_target_c": 220.0,
        "bed_c": 60.0,
        "bed_target_c": 60.0,
        "active_job": "benchy.3mf",
        "ams": [
            {"slot": 1, "material": "PLA", "color": "#FF5500"},
            {"slot": 2, "material": "PETG", "color": "#00AAFF"}
        ]
    });
    let obj = payload.as_object().ok_or("print payload object")?;
    let pv = PrintViewState::from_state_payload(obj).ok_or("valid print view")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(shell.active_is_print_surface());

    let (print_scene, print_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    assert!(shell.right_panel().is_contextual_agent_active());
    assert!(
        find_rect(&print_hits, "right_tab_tickets").is_none(),
        "print:* must NOT render Tickets tab"
    );
    assert!(
        find_rect(&print_hits, "right_tab_speak").is_none(),
        "print:* must NOT render Speak tab"
    );
    assert!(
        find_rect(&print_hits, "right_tab_files").is_none(),
        "print:* must NOT render Artifacts tab"
    );
    assert!(
        !print_scene.texts.iter().any(|t| t.text == "ACTIVE TICKETS"),
        "print:* must NOT render ACTIVE TICKETS header"
    );
    let input_rect = find_rect(&print_hits, "ctx_agent_terminal")
        .ok_or("print:* must render ctx_agent_terminal viewport")?
        .clone();
    assert!(find_rect(&print_hits, "ctx_agent_pop_out").is_some());
    assert!(find_rect(&print_hits, "ctx_agent_reset").is_some());
    let ensure = shell.take_pty_actions();
    assert!(
        ensure.iter().any(|action| matches!(
            action,
            PtyShellAction::EnsureContextual { context_key, .. } if context_key == "print:h2c"
        )),
        "opening print:h2c must queue an idempotent contextual ensure: {ensure:?}"
    );
    shell.bind_contextual_pty_session("print:h2c", "ctx-print-h2c", Some("CLAUDE · LOW"));
    assert!(print_scene
        .texts
        .iter()
        .any(|t| t.id == "right_ctx_agent_title" && t.text == "Bambu H2C Agent"));
    assert!(print_scene
        .texts
        .iter()
        .any(|t| t.id == "right_ctx_agent_badge_txt" && t.text == "PRINTING"));
    assert!(print_scene
        .texts
        .iter()
        .any(|t| t.id == "right_ctx_agent_context_hdr" && t.text == "LIVE CONTEXT · Bambu H2C"));
    assert!(print_scene
        .texts
        .iter()
        .any(|t| t.id == "right_ctx_agent_context_status"
            && t.text.contains("Printing 64%")
            && t.text.contains("benchy.3mf")));
    assert!(print_scene.texts.iter().any(
        |t| t.id == "right_ctx_agent_context_temps" && t.text == "Nozzle 220/220C · Bed 60/60C"
    ));
    assert!(print_scene
        .quads
        .iter()
        .any(|q| q.id == "right_ctx_agent_ams_swatch_1"));

    // 3. Unfocused typing on print:* stays strictly read-only.
    let ro_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::Text {
                text: "noop".into(),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(ro_res.dispatched[0].action, "text:print_readonly");

    // 4. Click the embedded terminal, type, and submit into the contextual PTY.
    let click_x = input_rect.x + 24.0;
    let click_y = input_rect.y + 18.0;
    let submit_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: click_x,
                    y: click_y,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: None,
                },
                InjectEvent::Text {
                    text: "Why is layer 96 slow?".into(),
                },
                InjectEvent::KeyTap {
                    key: "enter".into(),
                    modifiers: vec![],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(submit_res.dispatched[0].action, "click:ctx_agent_terminal");
    assert_eq!(submit_res.dispatched[1].action, "text:ctx_agent_terminal");
    assert_eq!(
        submit_res.dispatched[2].action,
        "key_tap:enter->ctx_agent_terminal"
    );
    assert!(
        shell.take_helper_agent_requests().is_empty(),
        "contextual terminal input must not queue a one-shot helper turn"
    );
    assert_eq!(
        shell.contextual_session_id_for_key("print:h2c"),
        Some("ctx-print-h2c")
    );

    // File drop onto the contextual terminal writes into the PTY path.
    let drop_res = shell.handle_dropped_files(
        &["/tmp/benchy.3mf".to_owned()],
        (click_x, click_y),
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    );
    assert_eq!(drop_res, "drop_files:ctx_agent_terminal:1");

    // 5. Switching back to the terminal session restores Tickets | Speak | Artifacts tabs,
    //    and switching back to print:h2c preserves conversation logs and draft.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some(format!("session_tile_{term_sid}")),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let (restored_term_scene, restored_term_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    assert!(!shell.right_panel().is_contextual_agent_active());
    assert!(find_rect(&restored_term_hits, "right_tab_tickets").is_some());
    assert!(find_rect(&restored_term_hits, "right_tab_speak").is_some());
    assert!(find_rect(&restored_term_hits, "right_tab_files").is_some());
    assert!(find_rect(&restored_term_hits, "ctx_agent_terminal").is_none());
    assert!(restored_term_scene
        .texts
        .iter()
        .any(|t| t.text == "ACTIVE TICKETS"));

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let (returned_print_scene, returned_print_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    assert!(find_rect(&returned_print_hits, "ctx_agent_terminal").is_some());
    assert!(find_rect(&returned_print_hits, "right_tab_tickets").is_none());
    assert_eq!(
        shell.contextual_session_id_for_key("print:h2c"),
        Some("ctx-print-h2c"),
        "tab switch must reattach the same contextual PTY"
    );
    let _ = returned_print_scene;

    Ok(())
}

#[test]
fn ticket_577_step4_ratchet_regressions_isolation_focus_tab_drop_and_buddy() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;
    use owo_mux::right_panel::RightPanelTab;

    let clock = ManualClock::new(60_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 50,
        "layer_current": 50,
        "layer_total": 100,
        "remaining_mins": 15,
        "nozzle_c": 220.0,
        "nozzle_target_c": 220.0,
        "bed_c": 60.0,
        "bed_target_c": 60.0,
        "active_job": "benchy.3mf",
        "ams": [{"slot": 1, "material": "PLA", "color": "#FF5500"}]
    });
    let obj = payload.as_object().ok_or("payload obj")?;
    let pv = PrintViewState::from_state_payload(obj).ok_or("valid pv")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let (_, hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    let input_rect = find_rect(&hits, "ctx_agent_terminal")
        .ok_or("ctx_agent_terminal")?
        .clone();
    let click_x = input_rect.x + 20.0;
    let click_y = input_rect.y + 16.0;
    let _ = shell.take_pty_actions();
    shell.bind_contextual_pty_session("print:h2c", "ctx-print-h2c", Some("CLAUDE · LOW"));

    // 1. Focus the contextual terminal: Tab stays on print:h2c, Cmd+Enter writes a newline,
    //    and a file drop outside the viewport still routes into the focused contextual PTY.
    let res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: click_x,
                    y: click_y,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: None,
                },
                InjectEvent::Text {
                    text: "line1".into(),
                },
                InjectEvent::KeyTap {
                    key: "enter".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::Text {
                    text: "line2".into(),
                },
                InjectEvent::KeyTap {
                    key: "tab".into(),
                    modifiers: vec![],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(
        res.dispatched[2].action,
        "chord:cmd+enter->ctx_agent_terminal"
    );
    assert_eq!(res.dispatched[4].action, "key_tap:tab->ctx_agent_terminal");
    assert!(
        shell.active_is_print_surface(),
        "Tab must not cycle away from print:*"
    );
    let outside_drop = shell.handle_dropped_files(
        &["/tmp/part.stl".to_owned()],
        (500.0, 300.0),
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    );
    assert_eq!(outside_drop, "drop_files:ctx_agent_terminal:1");
    assert!(
        shell.take_helper_agent_requests().is_empty(),
        "focused contextual terminal must not queue helper turns"
    );
    assert!(
        shell.take_buddy_actions().is_empty(),
        "focused contextual terminal must not queue buddy.ask"
    );

    // 3. Cmd+B close -> reopen clears ctx_agent_focused cleanly.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "b".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "b".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(shell.right_panel().is_open);
    assert!(
        !shell.right_panel().ctx_agent_focused,
        "Cmd+B close/reopen must not leave ctx_agent_focused stuck true"
    );

    // 4. RightPanel focus + Cmd+Up/Down never mutates hidden Tickets | Speak | Artifacts tabs.
    let tab_before = shell.right_panel().active_tab;
    assert_eq!(tab_before, RightPanelTab::Tickets);
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "right".into(),
                    modifiers: vec!["cmd".into()],
                    count: 2,
                },
                InjectEvent::KeyTap {
                    key: "down".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "right".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(shell.right_panel().active_tab, tab_before);
    assert_eq!(shell.right_panel().focused_item_idx, None);

    // 5. POP and RST queue promote/reset against the bound contextual PTY.
    let pop = find_rect(&hits, "ctx_agent_pop_out")
        .ok_or("ctx_agent_pop_out")?
        .clone();
    let rst = find_rect(&hits, "ctx_agent_reset")
        .ok_or("ctx_agent_reset")?
        .clone();
    let _ = shell.take_pty_actions();
    let pop_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: pop.x + 8.0,
                y: pop.y + 8.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("ctx_agent_pop_out".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(pop_res.dispatched[0].action, "click:ctx_agent_pop_out");
    assert!(shell.take_pty_actions().iter().any(|action| matches!(
        action,
        PtyShellAction::PromoteContextual { session_id, .. } if session_id == "ctx-print-h2c"
    )));
    let rst_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: rst.x + 8.0,
                y: rst.y + 8.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("ctx_agent_reset".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(rst_res.dispatched[0].action, "click:ctx_agent_reset");
    assert!(shell.take_pty_actions().iter().any(|action| matches!(
        action,
        PtyShellAction::ResetContextual { context_key, session_id }
            if context_key == "print:h2c" && session_id == "ctx-print-h2c"
    )));

    Ok(())
}

#[test]
fn ticket_594_contextual_ensure_is_idempotent_and_settings_expose_agent_effort() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;

    let clock = ManualClock::new(70_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 64,
        "nozzle_c": 220.0,
        "bed_c": 60.0,
        "active_job": "benchy.3mf"
    });
    let obj = payload.as_object().ok_or("payload obj")?;
    let pv = PrintViewState::from_state_payload(obj).ok_or("valid pv")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    let first = shell.take_pty_actions();
    let ensure_count = first
        .iter()
        .filter(|action| {
            matches!(
                action,
                PtyShellAction::EnsureContextual { context_key, briefing, .. }
                    if context_key == "print:h2c" && !briefing.contains("access_code=")
            )
        })
        .count();
    assert_eq!(ensure_count, 1, "first open queues one ensure: {first:?}");
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 16,
    )?;
    let second = shell.take_pty_actions();
    assert!(
        second.iter().all(|action| !matches!(
            action,
            PtyShellAction::EnsureContextual { context_key, .. } if context_key == "print:h2c"
        )),
        "rebuild must not spawn a second ensure while the first is in flight: {second:?}"
    );
    shell.bind_contextual_pty_session("print:h2c", "ctx-print-h2c", None);
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 32,
    )?;
    let third = shell.take_pty_actions();
    assert!(
        third.iter().all(|action| !matches!(
            action,
            PtyShellAction::EnsureContextual { context_key, .. } if context_key == "print:h2c"
        )),
        "bound contextual session must not re-ensure: {third:?}"
    );

    assert!(shell
        .settings()
        .entries()
        .iter()
        .any(|entry| entry.key == "context_agent.agent"));
    assert!(shell
        .settings()
        .entries()
        .iter()
        .any(|entry| entry.key == "context_agent.effort"));
    Ok(())
}

#[test]
fn ticket_594_hidden_contextual_slot_stays_inactive_while_visible_slot_wakes() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;
    use std::os::unix::net::UnixStream;

    let clock = ManualClock::new(80_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    for device in ["h2c", "x1c"] {
        let payload = json!({
            "device_id": device,
            "device_name": device,
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 10
        });
        let obj = payload.as_object().ok_or("payload obj")?;
        let pv = PrintViewState::from_state_payload(obj).ok_or("valid pv")?;
        shell.surfaces_mut().insert_print_view(pv);
        shell
            .left_rail_mut()
            .upsert_surface_tile(owo_mux::surface_registry::print_tile_from_rail_args(
                &format!("print:{device}"),
                device,
                "printing",
            ));
    }
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    shell.bind_contextual_pty_session("print:h2c", "ctx-h2c", None);
    shell.bind_contextual_pty_session("print:x1c", "ctx-x1c", None);
    let (visible_client, _visible_peer) = UnixStream::pair()?;
    let (hidden_client, _hidden_peer) = UnixStream::pair()?;
    shell.attach_pty_stream_for_session("ctx-h2c", visible_client)?;
    shell.attach_pty_stream_for_session("ctx-x1c", hidden_client)?;
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 16,
    )?;
    let visible_active = shell
        .terminal_for_session("ctx-h2c")
        .map(|term| term.surface().slot().is_active())
        .unwrap_or(false);
    let hidden_active = shell
        .terminal_for_session("ctx-x1c")
        .map(|term| term.surface().slot().is_active())
        .unwrap_or(true);
    assert!(
        visible_active,
        "visible contextual slot must be pool-active"
    );
    assert!(
        !hidden_active,
        "hidden contextual slot must stay inactive with zero wakeups"
    );
    Ok(())
}

#[test]
fn ticket_594_contextual_terminal_capture_standard_and_narrow() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;

    let clock = ManualClock::new(90_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 64,
        "nozzle_c": 220.0,
        "bed_c": 60.0
    });
    let obj = payload.as_object().ok_or("payload obj")?;
    let pv = PrintViewState::from_state_payload(obj).ok_or("valid pv")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    shell.bind_contextual_pty_session("print:h2c", "ctx-print-h2c", Some("CLAUDE · LOW"));
    for (width, height) in [
        (DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT),
        (900, DEFAULT_CAPTURE_HEIGHT),
    ] {
        let (scene, hits) = shell.build_scene(width, height, 1.0, clock.now_ms())?;
        let term = find_rect(&hits, "ctx_agent_terminal").ok_or("ctx_agent_terminal")?;
        let pop = find_rect(&hits, "ctx_agent_pop_out").ok_or("ctx_agent_pop_out")?;
        let rst = find_rect(&hits, "ctx_agent_reset").ok_or("ctx_agent_reset")?;
        assert!(term.width > 40.0 && term.height > 40.0);
        assert!(pop.y + pop.height <= term.y + 1.0 || pop.y < term.y);
        assert!(rst.y + rst.height <= term.y + 1.0 || rst.y < term.y);
        assert!(scene
            .texts
            .iter()
            .any(|t| t.id == "right_ctx_agent_title" && t.text.contains("Agent")));
        assert!(find_rect(&hits, "right_tab_tickets").is_none());
    }
    Ok(())
}

#[test]
fn ticket_683_contextual_terminal_renders_embedded_surface_without_click_hijack() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let clock = ManualClock::new(91_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 64
    });
    let obj = payload.as_object().ok_or("payload obj")?;
    let pv = PrintViewState::from_state_payload(obj).ok_or("valid pv")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    shell.bind_contextual_pty_session("print:h2c", "ctx-print-h2c", Some("CLAUDE · LOW"));
    let (client, mut peer) = UnixStream::pair()?;
    peer.set_read_timeout(Some(Duration::from_millis(250)))?;
    shell.attach_pty_stream_for_session("ctx-print-h2c", client)?;
    peer.write_all(b"ctx-ready> \r\n")?;
    let _ = shell.poll_terminal_result()?;

    let (scene, hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;

    assert!(
        !hits
            .iter()
            .any(|h| matches!(h.id.as_str(), "terminal_pane" | "terminal_viewport" | "telemetry_bar")),
        "contextual terminal overlay must not emit center chrome hit rects: {:?}",
        hits.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
    assert!(
        !scene.quads.iter().any(|q| q.id == "telemetry_bar"),
        "contextual terminal overlay must not emit duplicate telemetry_bar quad"
    );
    assert!(
        !scene
            .texts
            .iter()
            .any(|t| t.id == "ctx_agent_terminal_placeholder"),
        "attached contextual terminal must suppress placeholder text"
    );

    let term_rect = find_rect(&hits, "ctx_agent_terminal")
        .ok_or("ctx_agent_terminal")?
        .clone();
    let click_x = term_rect.x + term_rect.width * 0.5;
    let click_y = term_rect.y + term_rect.height * 0.5;
    let click_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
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
                InjectEvent::PointerClick {
                    x: click_x,
                    y: click_y,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: None,
                },
                InjectEvent::Text {
                    text: "hello".into(),
                },
                InjectEvent::KeyTap {
                    key: "enter".into(),
                    modifiers: vec![],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(click_res.dispatched[2].action, "click:ctx_agent_terminal");
    assert_eq!(click_res.dispatched[3].action, "text:ctx_agent_terminal");
    assert_eq!(
        click_res.dispatched[4].action,
        "key_tap:enter->ctx_agent_terminal"
    );
    assert!(
        shell.right_panel().ctx_agent_focused,
        "coordinate click inside contextual terminal must keep ctx_agent_focused=true"
    );
    let mut got = [0u8; 32];
    let n = peer.read(&mut got)?;
    assert_eq!(&got[..n], b"hello\r");

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    shell.bind_contextual_pty_session("buddy:workspace", "ctx-buddy", Some("CLAUDE · LOW"));
    let (buddy_client, mut buddy_peer) = UnixStream::pair()?;
    buddy_peer.set_read_timeout(Some(Duration::from_millis(250)))?;
    shell.attach_pty_stream_for_session("ctx-buddy", buddy_client)?;
    buddy_peer.write_all(b"buddy-ready> ")?;
    let _ = shell.poll_terminal_result()?;
    let (buddy_scene, buddy_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 16,
    )?;
    assert!(
        !buddy_hits
            .iter()
            .any(|h| matches!(h.id.as_str(), "terminal_pane" | "terminal_viewport" | "telemetry_bar")),
        "buddy modal contextual terminal must not emit center chrome hit rects"
    );
    assert!(
        buddy_scene
            .texts
            .iter()
            .any(|t| t.text.contains("buddy-ready") && t.z_layer > Z_MODAL),
        "buddy modal contextual terminal text must render above Z_MODAL"
    );
    let helper_rect = find_rect(&buddy_hits, "helper_terminal")
        .ok_or("helper_terminal")?
        .clone();
    let hclick = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: helper_rect.x + 24.0,
                    y: helper_rect.y + 24.0,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: None,
                },
                InjectEvent::Text {
                    text: "hi".into(),
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(hclick.dispatched[0].action, "click:helper_terminal");
    assert_eq!(hclick.dispatched[1].action, "text:helper_terminal");
    let mut bgot = [0u8; 16];
    let bn = buddy_peer.read(&mut bgot)?;
    assert_eq!(&bgot[..bn], b"hi");
    Ok(())
}

#[test]
fn ticket_683_contextual_pty_live_output_wakes_ui_and_survives_session_list_sync() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::left_rail::SessionLinkState;
    use owo_mux::live_data::LivePtySessionMeta;
    use owo_mux::print_view::PrintViewState;
    use owo_mux::pty_pool::PtyWorkerPool;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let clock = ManualClock::new(92_000);
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let pool = PtyWorkerPool::new(
        2,
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )?;

    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    shell.set_pty_worker_pool(Arc::clone(&pool));
    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 64
    });
    let obj = payload.as_object().ok_or("payload obj")?;
    let pv = PrintViewState::from_state_payload(obj).ok_or("valid pv")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;

    // Bind THEN attach stream (production order when PtyContextualCreate completes before PtyStreamOpen).
    shell.bind_contextual_pty_session("print:h2c", "ctx-print-h2c", Some("CLAUDE · LOW"));
    let (client, mut peer) = UnixStream::pair()?;
    shell.attach_pty_stream_for_session("ctx-print-h2c", client)?;
    assert!(
        shell
            .terminal_for_session("ctx-print-h2c")
            .is_some_and(|t| t.surface().slot().is_active()),
        "visible contextual PTY must attach with pool is_active=true immediately"
    );

    shell.bind_contextual_pty_session("print:x1c", "ctx-print-x1c", Some("CLAUDE · LOW"));
    let (hidden_client, mut hidden_peer) = UnixStream::pair()?;
    shell.attach_pty_stream_for_session("ctx-print-x1c", hidden_client)?;
    assert!(
        shell
            .terminal_for_session("ctx-print-x1c")
            .is_some_and(|t| !t.surface().slot().is_active()),
        "hidden contextual PTY must stay pool-inactive"
    );

    shell.hydrate_live_pty_sessions(&[LivePtySessionMeta {
        session_id: "primary-1".into(),
        title: "Primary".into(),
        folder_id: None,
        host: "local".into(),
        workspace: "/tmp".into(),
        cwd: None,
        live: true,
        disconnected: false,
        link_state: SessionLinkState::Connected,
        child_pid: Some(42),
        command: Some("/bin/sh".into()),
        agent_profile: Some("shell".into()),
        title_pinned: false,
    }]);
    assert!(
        shell
            .terminal_for_session("ctx-print-h2c")
            .is_some_and(|t| t.is_attached()),
        "primary session_list sync must retain live contextual PTY stream"
    );
    assert!(
        shell
            .terminal_for_session("ctx-print-h2c")
            .is_some_and(|t| t.surface().slot().is_active()),
        "visible contextual PTY must remain pool-active after session_list sync"
    );

    let wakes_before = wakes.load(Ordering::SeqCst);
    peer.write_all(b"LIVE_CTX_STREAM_OUTPUT\r\n")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got_active = 0usize;
    let mut got_bg = 0usize;
    while Instant::now() < deadline {
        let res = shell.poll_terminal_result()?;
        got_active += res.active_bytes;
        got_bg += res.bg_bytes;
        if got_active > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        wakes.load(Ordering::SeqCst) > wakes_before,
        "visible contextual PTY output must fire pool wake callback"
    );
    assert!(
        got_active > 0,
        "visible contextual PTY output must be counted in active_bytes, not bg_bytes"
    );
    assert_eq!(
        got_bg, 0,
        "visible contextual PTY output must not be classified as bg_bytes"
    );

    hidden_peer.write_all(b"HIDDEN_CTX_BG_ONLY\r\n")?;
    let hidden_deadline = Instant::now() + Duration::from_secs(2);
    let mut hidden_active = 0usize;
    let mut hidden_bg = 0usize;
    while Instant::now() < hidden_deadline {
        let res = shell.poll_terminal_result()?;
        hidden_active += res.active_bytes;
        hidden_bg += res.bg_bytes;
        if hidden_bg > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        hidden_active, 0,
        "hidden contextual PTY output must not wake UI via active_bytes"
    );
    assert!(
        hidden_bg > 0,
        "hidden contextual PTY output must drain via bg_bytes"
    );
    Ok(())
}

#[test]
fn ticket_683_contextual_terminal_keyboard_paste_selection_hover_scroll_search_ime_and_sizing(
) -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;
    use owo_mux::shell::MuxCursorKind;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let clock = ManualClock::new(93_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 64
    });
    let obj = payload.as_object().ok_or("payload obj")?;
    let pv = PrintViewState::from_state_payload(obj).ok_or("valid pv")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let (_, hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 16,
    )?;
    let term_rect = find_rect(&hits, "ctx_agent_terminal")
        .ok_or("ctx_agent_terminal")?
        .clone();

    let ensure_dims = shell.take_pty_actions().into_iter().find_map(|a| match a {
        PtyShellAction::EnsureContextual {
            context_key,
            cols,
            rows,
            ..
        } if context_key == "print:h2c" => Some((cols, rows)),
        _ => None,
    });
    let (ensure_cols, ensure_rows) = ensure_dims.ok_or("expected EnsureContextual")?;
    assert_ne!(
        (ensure_cols, ensure_rows),
        (40, 16),
        "contextual ensure must compute real cols/rows from embedded rect"
    );

    shell.bind_contextual_pty_session("print:h2c", "ctx-print-h2c", Some("CLAUDE · LOW"));
    let (client, mut peer) = UnixStream::pair()?;
    peer.set_read_timeout(Some(Duration::from_millis(250)))?;
    shell.attach_pty_stream_for_session("ctx-print-h2c", client)?;

    let ctx_dims_before = shell
        .terminal_for_session("ctx-print-h2c")
        .map(|t| t.with_vt(|vt| (vt.cols(), vt.rows())))
        .ok_or("ctx session")?;
    assert_eq!(ctx_dims_before, (ensure_cols, ensure_rows));

    let _ = shell.resize_active_terminal(140, 45)?;
    let ctx_dims_after = shell
        .terminal_for_session("ctx-print-h2c")
        .map(|t| t.with_vt(|vt| (vt.cols(), vt.rows())))
        .ok_or("ctx session after resize")?;
    assert_eq!(
        ctx_dims_after, ctx_dims_before,
        "center resize_active_terminal must not clobber contextual PTY dims"
    );

    let mut lines = String::new();
    for i in 0..60 {
        lines.push_str(&format!("row-{i:02} alpha needle_token https://example.com/{i}\r\n"));
    }
    lines.push_str("\x1b[?2004h\x1b[?12h");
    peer.write_all(lines.as_bytes())?;
    let _ = shell.poll_terminal_result()?;

    assert!(!shell.right_panel().ctx_agent_focused);
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "f".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(
        !shell.is_terminal_search_open(),
        "Cmd+F on unfocused Print view must not open invisible center terminal search"
    );

    let (_, link_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 32,
    )?;
    if let Some(link_rect) = link_hits.iter().find(|h| h.id.starts_with("term_link_")) {
        let lp = (
            link_rect.x + link_rect.width * 0.5,
            link_rect.y + link_rect.height * 0.5,
        );
        let _ = shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerMove { x: lp.0, y: lp.1 }],
                extra: Default::default(),
            },
            &clock,
        )?;
        assert_eq!(
            shell.cursor_kind_at(lp, (DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)),
            MuxCursorKind::PointingHand,
            "hovering a contextual terminal link must show PointingHand"
        );
        assert!(
            shell.terminal().surface().hovered_link().is_none(),
            "hovering a contextual terminal link must not pollute center hovered_link"
        );
    }

    let hover_pt = (term_rect.x + 30.0, term_rect.y + 30.0);
    assert_eq!(
        shell.cursor_kind_at(hover_pt, (DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)),
        MuxCursorKind::IBeam,
        "hovering contextual terminal must show IBeam cursor"
    );
    let scroll_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::Scroll {
                x: hover_pt.0,
                y: hover_pt.1,
                dx: 0.0,
                dy: 3.0,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(
        scroll_res.dispatched[0].action.starts_with("scroll:ctx_agent"),
        "hover scroll over unfocused contextual terminal must scroll it, got {}",
        scroll_res.dispatched[0].action
    );
    assert!(
        shell
            .terminal_for_session("ctx-print-h2c")
            .is_some_and(|t| t.with_vt(|vt| vt.scroll_offset()) > 0),
        "contextual terminal scrollback offset must advance on hover scroll"
    );

    let paste_unfocused = shell.paste_destination();
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: hover_pt.0,
                    y: hover_pt.1,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: None,
                },
                InjectEvent::KeyTap {
                    key: "c".into(),
                    modifiers: vec!["ctrl".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "b".into(),
                    modifiers: vec!["alt".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "tab".into(),
                    modifiers: vec!["shift".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "f1".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "escape".into(),
                    modifiers: vec![],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    let paste_focused = shell.paste_destination();
    assert_ne!(
        paste_unfocused, paste_focused,
        "paste_destination must reflect contextual focus transitions"
    );
    let mut keys_got = [0u8; 64];
    let kn = peer.read(&mut keys_got)?;
    assert_eq!(
        &keys_got[..kn],
        b"\x03\x1bb\x1b[Z\x1bOP\x1b",
        "contextual terminal must encode Ctrl+C, Alt+b, Shift+Tab, F1, and Escape"
    );

    let paste_action = shell.paste_clipboard("hi\nthere")?;
    assert_eq!(paste_action, "paste:ctx_agent_terminal");
    let mut paste_got = [0u8; 64];
    let pn = peer.read(&mut paste_got)?;
    assert_eq!(&paste_got[..pn], b"\x1b[200~hi\nthere\x1b[201~");

    let cur_rect = shell
        .cursor_viewport_rect()
        .ok_or("contextual cursor_viewport_rect")?;
    assert!(
        cur_rect.x >= term_rect.x && cur_rect.x <= term_rect.x + term_rect.width,
        "cursor_viewport_rect must lie inside ctx_agent_terminal: {cur_rect:?} vs {term_rect:?}"
    );
    shell.set_ime_preedit(Some("かな".into()));
    assert_eq!(shell.ime_preedit(), Some("かな"));
    shell.set_ime_preedit(None);
    assert!(
        shell.has_blinking_terminal_cursor(),
        "focused contextual terminal with DEC ?12h must blink cursor"
    );

    let search_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "f".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::Text {
                    text: "needlex".into(),
                },
                InjectEvent::KeyTap {
                    key: "backspace".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "enter".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "g".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(shell.is_terminal_search_open());
    assert_ne!(
        shell.paste_destination(),
        paste_focused,
        "paste_destination must change while contextual search is open"
    );
    assert_eq!(shell.terminal_search_query(), "needle");
    assert!(
        shell.terminal_search_match_summary().1 > 0,
        "contextual search must match scrollback rows"
    );
    assert!(
        search_res.dispatched[2].action.contains("search"),
        "Backspace in contextual search must edit query, not PTY: {}",
        search_res.dispatched[2].action
    );
    assert!(
        search_res.dispatched[3].action.contains("search"),
        "Enter in contextual search must advance match, not write \\r to PTY: {}",
        search_res.dispatched[3].action
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "delete".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "home".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "end".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "tab".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "arrowleft".into(),
                    modifiers: vec![],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "arrowleft".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "enter".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "a".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "backspace".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(
        shell.terminal_search_query(),
        "",
        "Cmd+Backspace while contextual search is open must clear the query"
    );
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: Some("term_search_next".into()),
                },
                InjectEvent::KeyTap {
                    key: "escape".into(),
                    modifiers: vec![],
                    count: 1,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(!shell.is_terminal_search_open());
    assert!(
        shell.right_panel().ctx_agent_focused,
        "closing contextual search with Escape must keep ctx_agent_focused=true"
    );
    peer.set_nonblocking(true)?;
    let mut stray = [0u8; 16];
    assert!(
        matches!(peer.read(&mut stray), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "contextual search special keys must not leak bytes to PTY"
    );

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerDown {
                    x: term_rect.x + 12.0,
                    y: term_rect.y + 18.0,
                    button: Some("left".into()),
                    target_id: None,
                },
                InjectEvent::PointerClick {
                    x: term_rect.x + 12.0,
                    y: term_rect.y + 18.0,
                    button: Some("left".into()),
                    count: 2,
                    meta: false,
                    target_id: None,
                },
                InjectEvent::PointerMove {
                    x: term_rect.x + 60.0,
                    y: term_rect.y + 18.0,
                },
                InjectEvent::PointerUp {
                    x: term_rect.x + 60.0,
                    y: term_rect.y + 18.0,
                    button: Some("left".into()),
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(
        !shell.terminal_pointer_captured(),
        "AppKit double-click sequence must not strand terminal_pointer_captured()"
    );
    let pop_rect = find_rect(&hits, "ctx_agent_pop_out")
        .ok_or("ctx_agent_pop_out")?
        .clone();
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerDown {
                x: pop_rect.x + pop_rect.width * 0.5,
                y: pop_rect.y + pop_rect.height * 0.5,
                button: Some("left".into()),
                target_id: None,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(
        !shell.terminal_pointer_captured(),
        "PointerDown on ctx_agent_pop_out after double-click must not be captured by terminal"
    );

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerDown {
                x: term_rect.x + 12.0,
                y: term_rect.y + 18.0,
                button: Some("left".into()),
                target_id: None,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(
        shell.terminal_pointer_captured(),
        "dragging in contextual terminal must report terminal_pointer_captured()=true"
    );
    shell.on_window_blur();
    assert!(
        !shell.terminal_pointer_captured(),
        "on_window_blur mid-drag must reset contextual pointer capture"
    );

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerDown {
                    x: term_rect.x + 12.0,
                    y: term_rect.y + 18.0,
                    button: Some("left".into()),
                    target_id: None,
                },
                InjectEvent::PointerMove {
                    x: term_rect.x + 140.0,
                    y: term_rect.y + 18.0,
                },
                InjectEvent::PointerUp {
                    x: term_rect.x + 140.0,
                    y: term_rect.y + 18.0,
                    button: Some("left".into()),
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(!shell.terminal_pointer_captured());
    assert!(
        shell.copy_selection().is_some_and(|s| !s.trim().is_empty()),
        "drag selection in contextual terminal must populate copy_selection()"
    );

    let primary_id = shell.left_rail().sessions()[0].id.clone();
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some(format!("session_tile_{primary_id}")),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), primary_id);
    shell.set_viewport_size(1440, 1020);
    let _ = shell.sync_terminal_grid_for_viewport(1440, 1020);
    let _ = shell.inject_batch_in_viewport(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
        1440,
        1020,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), "print:h2c");
    let ctx_dims_reentered = shell
        .terminal_for_session("ctx-print-h2c")
        .map(|t| t.with_vt(|vt| (vt.cols(), vt.rows())))
        .ok_or("ctx session after reentry")?;
    assert_ne!(
        ctx_dims_reentered, ctx_dims_before,
        "switching back to Print after viewport resize must resync contextual PTY dims"
    );
    Ok(())
}

#[test]
fn ticket_683_buddy_approval_card_double_click_and_single_cmd_k_close() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::shell::{HelperApprovalDecision, HelperApprovalMethod, HelperPendingApproval};
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let clock = ManualClock::new(94_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let open_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "k".into(),
                    modifiers: vec!["cmd".into()],
                    count: 2,
                },
                InjectEvent::Text {
                    text: "ping".into(),
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(open_res.dispatched[1].action, "text:helper_input");
    assert!(
        shell.take_pty_actions().iter().all(|action| !matches!(
            action,
            PtyShellAction::EnsureContextual { context_key, .. } if context_key == "buddy:workspace"
        )),
        "Cmd+K x2 before build_scene must not eagerly spawn buddy:workspace contextual PTY"
    );
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    assert!(
        shell.take_pty_actions().iter().any(|action| matches!(
            action,
            PtyShellAction::EnsureContextual { context_key, .. } if context_key == "buddy:workspace"
        )),
        "rendering open Buddy modal must queue buddy:workspace contextual ensure"
    );
    shell.bind_contextual_pty_session("buddy:workspace", "ctx-buddy", Some("CLAUDE · LOW"));
    let (client, mut peer) = UnixStream::pair()?;
    shell.attach_pty_stream_for_session("ctx-buddy", client)?;
    peer.write_all(b"buddy line alpha beta gamma\r\n")?;
    let _ = shell.poll_terminal_result()?;

    shell.set_helper_pending_approval(Some(HelperPendingApproval {
        turn_id: 7,
        approval_id: "appr-683".into(),
        method: HelperApprovalMethod::Confirm,
        title: "Confirm action".into(),
        message: "Run diagnostic command?".into(),
        options: Vec::new(),
        placeholder: None,
        prefill: None,
        expires_unix_ms: None,
    }));
    let (_, approval_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms(),
    )?;
    assert!(
        find_rect(&approval_hits, "helper_terminal").is_none(),
        "Buddy contextual terminal must not paint over or click-hijack Pillar 5 approval card"
    );
    let allow_rect = find_rect(&approval_hits, "helper_approval_allow")
        .ok_or("helper_approval_allow")?
        .clone();
    let allow_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: allow_rect.x + allow_rect.width * 0.5,
                y: allow_rect.y + allow_rect.height * 0.5,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: None,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert_eq!(
        allow_res.dispatched[0].action,
        "click:helper_approval->submit",
        "coordinate click on approval button must not be hijacked"
    );
    let approvals = shell.take_helper_approval_actions();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].decision, HelperApprovalDecision::Allow);

    shell.set_helper_pending_approval(None);
    let (_, buddy_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 16,
    )?;
    let helper_rect = find_rect(&buddy_hits, "helper_terminal")
        .ok_or("helper_terminal")?
        .clone();
    let close_rect = find_rect(&buddy_hits, "helper_modal_close")
        .ok_or("helper_modal_close")?
        .clone();
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerDown {
                    x: helper_rect.x + 20.0,
                    y: helper_rect.y + 20.0,
                    button: Some("left".into()),
                    target_id: None,
                },
                InjectEvent::PointerClick {
                    x: helper_rect.x + 20.0,
                    y: helper_rect.y + 20.0,
                    button: Some("left".into()),
                    count: 2,
                    meta: false,
                    target_id: None,
                },
                InjectEvent::PointerMove {
                    x: helper_rect.x + 60.0,
                    y: helper_rect.y + 20.0,
                },
                InjectEvent::PointerUp {
                    x: helper_rect.x + 60.0,
                    y: helper_rect.y + 20.0,
                    button: Some("left".into()),
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(!shell.terminal_pointer_captured());
    let close_res = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerDown {
                    x: close_rect.x + close_rect.width * 0.5,
                    y: close_rect.y + close_rect.height * 0.5,
                    button: Some("left".into()),
                    target_id: None,
                },
                InjectEvent::PointerUp {
                    x: close_rect.x + close_rect.width * 0.5,
                    y: close_rect.y + close_rect.height * 0.5,
                    button: Some("left".into()),
                },
                InjectEvent::PointerClick {
                    x: close_rect.x + close_rect.width * 0.5,
                    y: close_rect.y + close_rect.height * 0.5,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: None,
                },
            ],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(!close_res.helper_modal_open);
    assert!(!shell.terminal_pointer_captured());

    let reopen = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(reopen.helper_modal_open);
    let single_close = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    assert!(!single_close.helper_modal_open);
    assert!(!shell.terminal_pointer_captured());
    assert!(
        shell
            .terminal_for_session("ctx-buddy")
            .is_some_and(|t| !t.surface().slot().is_active()),
        "single-Cmd+K Buddy close must deactivate Buddy contextual pool slot"
    );
    Ok(())
}

#[test]
fn ticket_701_print_contextual_cwd_none_placeholder_no_overlap_and_initial_resize() -> TestResult {
    use owo_ctl::{Clock, InjectEvent};
    use owo_mux::print_view::PrintViewState;
    use owo_mux::render_target::PIXEL_SCROLLBAR_WIDTH;
    use owo_mux::shell::PtyShellAction;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;

    let clock = ManualClock::new(100_000);
    let fake_repo = PathBuf::from("/tmp/owo-701-project-repo");
    let mut shell = BoringShell::with_v16_live_workspace(Some(fake_repo.clone()), None);
    shell.right_panel_mut().is_open = false;

    let payload = json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing",
        "stage": "Printing",
        "progress_pct": 64
    });
    let pv = PrintViewState::from_state_payload(payload.as_object().ok_or("payload obj")?)
        .ok_or("valid pv")?;
    shell.surfaces_mut().insert_print_view(pv);
    shell.left_rail_mut().upsert_surface_tile(
        owo_mux::surface_registry::print_tile_from_rail_args("print:h2c", "Bambu H2C", "printing"),
    );

    // 1. Open print:h2c while right panel is collapsed so initial EnsureContextual falls back
    //    to (40, 16) AND must pass cwd: None for print:* surfaces.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: Some("session_tile_print:h2c".into()),
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let print_ensure = shell.take_pty_actions().into_iter().find_map(|a| match a {
        PtyShellAction::EnsureContextual {
            context_key,
            cols,
            rows,
            cwd,
            ..
        } if context_key == "print:h2c" => Some((cols, rows, cwd)),
        _ => None,
    });
    let (init_cols, init_rows, print_cwd) = print_ensure.ok_or("expected print EnsureContextual")?;
    assert_eq!((init_cols, init_rows), (40, 16));
    assert_eq!(
        print_cwd, None,
        "print:* contextual ensure must pass cwd: None so ptyd assigns hardened $OWO_HOME/context"
    );

    // Open right panel before attach: nearest valid passing neighbor — empty unattached pane shows placeholder.
    shell.right_panel_mut().is_open = true;
    let (pre_scene, _) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        clock.now_ms(),
    )?;
    assert!(
        pre_scene
            .texts
            .iter()
            .any(|t| t.id == "ctx_agent_terminal_placeholder"),
        "unattached empty contextual terminal must still display placeholder"
    );

    // 2. Bind and attach while right panel is closed (starts at 40x16), then reopen and render:
    //    grid must immediately sync away from (40, 16) and queue a matching ResizeSession RPC.
    shell.right_panel_mut().is_open = false;
    shell.bind_contextual_pty_session("print:h2c", "ctx-h2c", Some("AUTO · LOW"));
    let (client, mut peer) = UnixStream::pair()?;
    let _ = shell.take_pty_actions();
    shell.attach_pty_stream_for_session("ctx-h2c", client)?;
    assert_eq!(
        shell
            .terminal_for_session("ctx-h2c")
            .map(|t| t.with_vt(|vt| (vt.cols(), vt.rows()))),
        Some((40, 16)),
        "hidden contextual attach starts at fallback (40, 16)"
    );
    shell.right_panel_mut().is_open = true;
    let _ = shell.take_pty_actions();
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        clock.now_ms() + 16,
    )?;

    let (synced_cols, synced_rows) = shell
        .terminal_for_session("ctx-h2c")
        .map(|t| t.with_vt(|vt| (vt.cols(), vt.rows())))
        .ok_or("ctx-h2c session")?;
    assert_ne!(
        (synced_cols, synced_rows),
        (40, 16),
        "contextual layout must immediately sync grid away from 40x16 default"
    );
    let attach_actions = shell.take_pty_actions();
    assert!(
        attach_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::ResizeSession { session_id, cols, rows }
                if session_id == "ctx-h2c" && *cols == synced_cols && *rows == synced_rows
        )),
        "contextual layout must queue ResizeSession for actual embedded dims: {attach_actions:?}"
    );

    // Steady-state frame must emit zero duplicate ResizeSession RPCs.
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        clock.now_ms() + 24,
    )?;
    let steady_actions = shell.take_pty_actions();
    assert!(
        steady_actions.iter().all(|a| !matches!(
            a,
            PtyShellAction::ResizeSession { session_id, .. } if session_id == "ctx-h2c"
        )),
        "steady-state build_scene must not emit duplicate ResizeSession: {steady_actions:?}"
    );

    // 3. Live resize drag (including mid-drag build_scene!) MUST defer contextual ResizeSession
    //    until settled sync_terminal_grid_for_viewport commits it (#350/#687).
    shell.set_viewport_size(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT - 120);
    let _ = shell.resize_active_local_terminal_grid(80, 24)?;
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT - 120,
        2.0,
        clock.now_ms() + 28,
    )?;
    assert!(
        shell.take_pty_actions().iter().all(|a| !matches!(
            a,
            PtyShellAction::ResizeSession { session_id, .. } if session_id == "ctx-h2c"
        )),
        "live drag local resize + build_scene must defer contextual ResizeSession RPC"
    );
    let _ = shell.sync_terminal_grid_for_viewport(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT - 120,
    );
    let (dragged_cols, dragged_rows) = shell
        .terminal_for_session("ctx-h2c")
        .map(|t| t.with_vt(|vt| (vt.cols(), vt.rows())))
        .ok_or("ctx-h2c after drag")?;
    assert_ne!(dragged_rows, synced_rows);
    let settled_actions = shell.take_pty_actions();
    assert!(
        settled_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::ResizeSession { session_id, cols, rows }
                if session_id == "ctx-h2c" && *cols == dragged_cols && *rows == dragged_rows
        )),
        "settled viewport sync after local drag must emit contextual ResizeSession: {settled_actions:?}"
    );

    // 4. Write output covering full width, confirm zero right-edge clipping behind scrollbar AND
    //    exact unclipped text content equality, then close peer (child exit / detach) and verify
    //    AUTO · LOW placeholder NEVER overlaps output!
    let full_row = "X".repeat(usize::from(dragged_cols));
    peer.write_all(format!("Claude Ready\r\n{full_row}\r\n").as_bytes())?;
    let _ = shell.poll_terminal_result()?;
    let (live_scene, live_hits) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT - 120,
        2.0,
        clock.now_ms() + 32,
    )?;
    let ctx_rect = find_rect(&live_hits, "ctx_agent_terminal")
        .ok_or("ctx_agent_terminal rect")?
        .clone();
    assert!(
        live_scene
            .texts
            .iter()
            .any(|t| t.id.starts_with("term_run_") && t.text == full_row),
        "full-width row ({dragged_cols} cols) must render without right-edge column clipping"
    );
    let max_text_right = live_scene
        .texts
        .iter()
        .filter(|t| t.id.starts_with("term_run_"))
        .map(|t| t.x + t.width)
        .fold(0.0_f64, f64::max);
    assert!(
        max_text_right > ctx_rect.x,
        "expected rendered terminal runs in contextual pane"
    );
    assert!(
        max_text_right <= ctx_rect.x + ctx_rect.width - (PIXEL_SCROLLBAR_WIDTH + 2.0),
        "contextual terminal text right={max_text_right} must stay clear of 6px scrollbar inside rect right={}",
        ctx_rect.x + ctx_rect.width
    );

    // Close peer -> PTY EOF detaches stream while rendered screen text/scrollback remains!
    drop(peer);
    if let Err(err) = shell.poll_terminal_result() {
        return Err(format!("poll_terminal_result after EOF: {err}").into());
    }
    assert!(
        shell
            .terminal_for_session("ctx-h2c")
            .is_some_and(|t| !t.is_attached()),
        "peer close must detach contextual stream"
    );
    let (detached_scene, _) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT - 120,
        2.0,
        clock.now_ms() + 48,
    )?;
    assert!(
        detached_scene
            .texts
            .iter()
            .any(|t| t.text.contains("Claude Ready")),
        "detached contextual terminal must preserve rendered output"
    );
    assert!(
        !detached_scene
            .texts
            .iter()
            .any(|t| t.id == "ctx_agent_terminal_placeholder"),
        "placeholder (AUTO · LOW) must stay hidden when embedded terminal has output/scrollback after exit/detach"
    );

    // 4b. Scrollback-only detached buffer (blank visible viewport, non-empty scrollback) must STILL
    //     hide placeholder, whereas a truly empty detached buffer keeps placeholder without leaking
    //     primary shell `$ waiting for owo-ptyd shell...` text.
    {
        let term = shell
            .terminal_for_session_mut("ctx-h2c")
            .ok_or("ctx-h2c mut")?;
        for i in 0..40 {
            term.feed_bytes(format!("hist-{i}\r\n").as_bytes());
        }
        term.feed_bytes(b"\x1b[2J\x1b[H");
    }
    let (scrollback_only_scene, _) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT - 120,
        2.0,
        clock.now_ms() + 52,
    )?;
    assert!(
        !scrollback_only_scene
            .texts
            .iter()
            .any(|t| t.id == "ctx_agent_terminal_placeholder"),
        "detached session with scrollback history must hide placeholder even if visible viewport is cleared"
    );

    let (empty_client, empty_peer) = UnixStream::pair()?;
    shell.bind_contextual_pty_session("print:h2c", "ctx-h2c-empty", Some("AUTO · LOW"));
    shell.attach_pty_stream_for_session("ctx-h2c-empty", empty_client)?;
    drop(empty_peer);
    if let Err(err) = shell.poll_terminal_result() {
        return Err(format!("poll_terminal_result on empty EOF: {err}").into());
    }
    let (empty_detached_scene, _) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT - 120,
        2.0,
        clock.now_ms() + 56,
    )?;
    assert!(
        empty_detached_scene
            .texts
            .iter()
            .any(|t| t.id == "ctx_agent_terminal_placeholder"),
        "empty detached contextual session must keep contextual placeholder"
    );
    assert!(
        !empty_detached_scene
            .texts
            .iter()
            .any(|t| t.id == "term_welcome_line"),
        "empty detached contextual session must not leak primary shell welcome line"
    );

    // 5. Buddy contextual ensure passes cwd: None while on non-PTY Print session, and passes
    //    real project cwd when a primary PTY session is active.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let _ = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT - 120,
        2.0,
        clock.now_ms() + 64,
    )?;
    let buddy_on_print_cwd = shell.take_pty_actions().into_iter().find_map(|a| match a {
        PtyShellAction::EnsureContextual {
            context_key, cwd, ..
        } if context_key == "buddy:workspace" => Some(cwd),
        _ => None,
    });
    assert_eq!(
        buddy_on_print_cwd,
        Some(None),
        "buddy:workspace opened on non-PTY Print session must pass cwd: None"
    );

    // Open Buddy on a primary PTY session with a real project cwd -> preserves project cwd.
    let mut primary_shell = BoringShell::with_v16_live_workspace(Some(fake_repo.clone()), None);
    let _ = primary_shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Default::default(),
        },
        &clock,
    )?;
    let _ = primary_shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        1.0,
        clock.now_ms() + 80,
    )?;
    let buddy_on_pty_cwd = primary_shell.take_pty_actions().into_iter().find_map(|a| match a {
        PtyShellAction::EnsureContextual {
            context_key, cwd, ..
        } if context_key == "buddy:workspace" => Some(cwd),
        _ => None,
    });
    assert_eq!(
        buddy_on_pty_cwd,
        Some(Some(fake_repo.display().to_string())),
        "buddy:workspace opened on primary PTY session must preserve real project cwd"
    );

    Ok(())
}
