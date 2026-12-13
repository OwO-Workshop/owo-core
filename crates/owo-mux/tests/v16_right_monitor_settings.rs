//! TDD integration tests for Variant `#16` Wave 2D:
//! - Right Panel (Tickets + Biome-Overgrown Ticket Detail Modal, Speak Floating Pill + 4 Transcripts
//!   with `speak_insert_<idx>`, Files + Inline Preview, Contextual Agent mode)
//! - Biome-Overgrown System Monitor (`Cmd+M`)
//! - Biome-Overgrown Control Plane Wire Inspector (`Cmd+M x2`)
//! - Biome-Overgrown Unified Settings (`Cmd+/`, `reduce_motion`, `Undo`, snapshot rollback, segmented controls)
//!
//! (`OwO-Workshop/owo-core-v2#64`, `#76`).

use owo_ctl::LayoutRect;
use owo_mux::headless::encode_rgba_png;
use owo_mux::monitor_wire::MonitorWireState;
use owo_mux::palette::PaletteRegistry;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
    Z_MODAL, Z_MODAL_ORNAMENT, Z_MODAL_SCRIM, Z_PANEL,
};
use owo_mux::right_panel::{
    AgentLogKind, AgentLogLine, ContextualAgentState, RightPanelState, RightPanelTab, SpeakStatus,
};
use owo_mux::settings_view::SettingsViewState;
use owo_mux::DisplayMode;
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
    let reg = PaletteRegistry::new();
    let fun = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);
    let boring = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);

    let mut panel = RightPanelState::default_seeded();
    panel.set_tab(RightPanelTab::Tickets);

    // 1. Fun Tickets tab: .v16-frame, PxIcon tabs, ACTIVE TICKETS / 3 ITEMS, #140/#141/#139, biome status pips.
    let mut scene = RenderScene::new(
        340,
        840,
        2.0,
        fun.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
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
    assert!(find_rect(&hits, "right_ticket_140").is_some());
    assert!(find_rect(&hits, "right_ticket_141").is_some());
    assert!(find_rect(&hits, "right_ticket_139").is_some());
    assert!(scene
        .sprites
        .iter()
        .any(|s| s.id == "right_ticket_140_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "right_ticket_140_pip"));
    assert!(scene.texts.iter().any(|t| t.text == "done"));
    assert!(scene.texts.iter().any(|t| t.text == "in_progress"));
    assert!(scene.texts.iter().any(|t| t.text == "todo"));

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
        DisplayMode::Fun,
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
        DisplayMode::Boring,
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
    let reg = PaletteRegistry::new();
    let fun = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);
    let boring = reg.resolve(DisplayMode::Boring, "slate-dark", "slate-dark", false);

    let mut panel = RightPanelState::default_seeded();
    panel.set_tab(RightPanelTab::Speak);

    // Fun mode idle: PIXEL-BIOME + BuddyCatalog sprite + 8 waveform bars + SPEAK READY + Temple · 0600 · local + 4 transcripts.
    let mut fun_scene = RenderScene::new(
        340,
        840,
        2.0,
        fun.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut fun_hits = Vec::new();
    panel.append_right_panel_scene(8.0, 8.0, 316.0, 820.0, &fun, &mut fun_scene, &mut fun_hits);

    assert!(fun_scene
        .texts
        .iter()
        .any(|t| t.text == "OWO SPEAK FLOATING PILL"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "PIXEL-BIOME"));
    assert!(fun_scene
        .sprites
        .iter()
        .any(|s| s.id == "right_speak_pill_buddy"));
    for bi in 0..8 {
        assert!(
            fun_scene
                .quads
                .iter()
                .any(|q| q.id == format!("right_speak_wave_bar_{bi}")),
            "missing Speak waveform bar {bi}"
        );
    }
    assert!(fun_scene.texts.iter().any(|t| t.text == "SPEAK READY"));
    assert!(fun_scene
        .texts
        .iter()
        .any(|t| t.text == "Temple · 0600 · local"));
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

    // Boring mode Listening + encrypted vault: CLEAN-STUDIO + clean dot + SPEAK LIVE + .owoe · keychain.
    panel.speak_status = SpeakStatus::Listening;
    panel.speak_encrypted = true;
    let mut boring_scene = RenderScene::new(
        340,
        840,
        2.0,
        boring.tokens.bg,
        "clean-studio",
        DisplayMode::Boring,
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
    assert!(boring_scene.texts.iter().any(|t| t.text == "CLEAN-STUDIO"));
    assert!(boring_scene
        .quads
        .iter()
        .any(|q| q.id == "right_speak_status_dot"));
    assert!(boring_scene.quads.iter().any(|q| q.kind == "glow"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "SPEAK LIVE"));
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.text.contains(".owoe · keychain")));
    assert!(find_rect(&boring_hits, "speak_insert_0").is_some());
    let boring_frame = target.render_frame(&boring_scene)?;
    assert!(boring_frame.has_non_empty_pixels());

    Ok(())
}

#[test]
fn right_panel_files_tab_preview_and_contextual_agent_mode() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let fun = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);

    let mut panel = RightPanelState::default_seeded();
    panel.set_tab(RightPanelTab::Files);
    panel.select_artifact(1);

    let mut scene = RenderScene::new(
        340,
        840,
        2.0,
        fun.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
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

    // Contextual Agent mode replaces the 3-tab bar cleanly.
    panel.ctx_agent = Some(ContextualAgentState {
        session_name: "owo-hardware".into(),
        monogram: "HW".into(),
        buddy_id: "owo_bot".into(),
        readout: "HID 3-key · TX 14 / RX 14".into(),
        draft: String::new(),
        logs: vec![
            AgentLogLine {
                kind: AgentLogKind::Sys,
                text: "[ctx] linked to owo-hw-broker.sock".into(),
            },
            AgentLogLine {
                kind: AgentLogKind::Ok,
                text: "[OK] 250ms settle active".into(),
            },
        ],
    });
    let mut ctx_scene = RenderScene::new(
        340,
        840,
        1.0,
        fun.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut ctx_hits = Vec::new();
    panel.append_right_panel_scene(8.0, 8.0, 316.0, 820.0, &fun, &mut ctx_scene, &mut ctx_hits);
    assert!(find_rect(&ctx_hits, "right_tab_tickets").is_none());
    assert!(find_rect(&ctx_hits, "ctx_agent_input").is_some());
    assert!(ctx_scene
        .texts
        .iter()
        .any(|t| t.text == "owo-hardware agent"));
    assert!(ctx_scene
        .sprites
        .iter()
        .any(|s| s.id == "right_ctx_agent_buddy"));

    Ok(())
}

#[test]
fn overgrown_monitor_modal_renders_cores_ram_ssd_pace_7_daemons_and_ornaments() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let fun = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);
    let boring = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);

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
        "MonitorSnapshot must match exact 7-daemon order"
    );

    mw.on_cmd_m(false);
    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        fun.tokens.bg,
        &fun.skin,
        fun.mode,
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
    assert!(scene.texts.iter().any(|t| t.text == "OWO V2 DAEMON FLEET"));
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
        boring.mode,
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
    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);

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
        theme.mode,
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
    assert!(find_rect(&hits, "wire_add_frame").is_some());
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
    let reg = PaletteRegistry::new();
    let fun = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);
    let paper = reg.resolve(DisplayMode::Boring, "paper-light", "ancient-temple", false);

    let mut settings = SettingsViewState::with_core_defaults();
    settings.set_buddy_installed(true);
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
    assert_eq!(settings.visible_entries().len(), 20);
    assert!(!settings.reduce_motion());

    // Segmented button clicks: mode, palette, biome cycle, reduce_motion -> 4 revisions.
    assert!(settings.apply_click("settings_val_display.mode_fun", 100));
    assert!(settings.apply_click("settings_val_display.palette_nord-clean", 200));
    assert!(settings.apply_click("settings_val_display.biome_cycle", 300));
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
        fun.mode,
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

    // Open Fun Settings modal with biome ornaments & all controls.
    settings.toggle_open();
    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        fun.tokens.bg,
        &fun.skin,
        fun.mode,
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
        "Fun Settings modal must emit Z_MODAL_ORNAMENT biome ornaments"
    );
    assert!(scene.sprites.iter().any(|s| s.id == "settings_title_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "settings_search_icon"));
    assert!(scene.sprites.iter().any(|s| s.id == "settings_close_icon"));
    assert!(find_rect(&hits, "settings_close").is_some());
    assert!(find_rect(&hits, "settings_undo").is_some());
    assert!(find_rect(&hits, "settings_rev_3").is_some());
    assert!(find_rect(&hits, "settings_rev_2").is_some());
    assert!(find_rect(&hits, "settings_rev_1").is_some());
    assert!(find_rect(&hits, "settings_val_display.mode_fun").is_some());
    assert!(find_rect(&hits, "settings_val_display.mode_boring").is_some());
    let pal_paper = find_rect(&hits, "settings_val_display.palette_paper-light")
        .ok_or("missing Paper Light palette button")?;
    let pal_slate = find_rect(&hits, "settings_val_display.palette_slate-dark")
        .ok_or("missing Slate Dark palette button")?;
    let pal_graphite = find_rect(&hits, "settings_val_display.palette_graphite")
        .ok_or("missing Graphite palette button")?;
    let pal_nord = find_rect(&hits, "settings_val_display.palette_nord-clean")
        .ok_or("missing Nord Clean palette button")?;
    assert!(
        pal_paper.width >= 80.0
            && pal_slate.width >= 72.0
            && pal_graphite.width >= 60.0
            && pal_nord.width >= 72.0,
        "all 4 Boring palette buttons must fit their labels unclipped with padding (got slate={}, graphite={}, paper={}, nord={})",
        pal_slate.width,
        pal_graphite.width,
        pal_paper.width,
        pal_nord.width
    );
    assert!(find_rect(&hits, "settings_val_display.biome_cycle").is_some());
    assert!(find_rect(&hits, "settings_toggle_display.buddy_installed").is_some());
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
    let pal = settings
        .entries()
        .iter()
        .find(|e| e.key == "display.palette")
        .ok_or("missing display.palette")?;
    assert_eq!(pal.current_value, json!("slate-dark"));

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
        paper.mode,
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
    let theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);

    let mut panel = RightPanelState::default_seeded();
    panel.open_ticket(0);
    let mut mw = MonitorWireState::new();
    mw.on_cmd_m(false);
    let mut settings = SettingsViewState::with_core_defaults();
    settings.toggle_open();

    for &(w, h) in &[(f64::NAN, 800.0), (1200.0, f64::INFINITY), (40.0, 40.0)] {
        let mut scene = RenderScene::new(200, 200, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
        let mut hits = Vec::new();
        panel.append_right_panel_scene(0.0, 0.0, w, h, &theme, &mut scene, &mut hits);
        panel.append_ticket_detail_modal(w, h, &theme, &mut scene, &mut hits);
        mw.append_modal_scene(w, h, &theme, &mut scene, &mut hits);
        settings.append_settings_modal_scene(w, h, &theme, &mut scene, &mut hits);
        assert!(scene.quads.is_empty(), "expected no quads for ({w}, {h})");
        assert!(scene.texts.is_empty(), "expected no texts for ({w}, {h})");
        assert!(hits.is_empty(), "expected no hit rects for ({w}, {h})");
    }

    let mut narrow_scene =
        RenderScene::new(260, 260, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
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
fn ticket_86_in_progress_ticket_pip_blinks_and_freezes_on_reduce_motion() {
    let reg = PaletteRegistry::new();
    let fun_theme = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);
    let boring_theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);

    let mut panel = RightPanelState::default_seeded();
    assert!(panel.has_blinking_pip());

    let pip_anim = owo_mux::anim::OrganicAnim::new(1_000, 10);
    let pip_seed = owo_mux::anim::derive_anim_seed(0, "ticket_pip_141");
    let on_ms = (0u64..1_200)
        .step_by(20)
        .find(|&ms| owo_mux::anim::SeededAnimation::step(&pip_anim, ms, pip_seed, 2, false) == 0)
        .unwrap_or(0);
    let off_ms = (0u64..1_200)
        .step_by(20)
        .find(|&ms| owo_mux::anim::SeededAnimation::step(&pip_anim, ms, pip_seed, 2, false) == 1)
        .unwrap_or(500);

    // 1. Fun mode: bright + SceneGlow at seeded on_ms, dimmed + no glow at seeded off_ms.
    let mut fun_on = RenderScene::new(
        340,
        760,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.mode,
    );
    fun_on.frame_time_ms = on_ms;
    panel.append_right_panel_scene(
        10.0,
        10.0,
        316.0,
        720.0,
        &fun_theme,
        &mut fun_on,
        &mut Vec::new(),
    );
    assert!(
        fun_on
            .glows
            .iter()
            .any(|g| g.id == "right_ticket_141_pip_glow"),
        "in_progress ticket #141 must emit SceneGlow at {on_ms}ms"
    );
    let spr_on = fun_on
        .sprites
        .iter()
        .find(|s| s.id == "right_ticket_141_pip")
        .map(|s| {
            s.rgba_pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[3])
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    assert_eq!(spr_on, 255);

    let mut fun_off = RenderScene::new(
        340,
        760,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.mode,
    );
    fun_off.frame_time_ms = off_ms;
    panel.append_right_panel_scene(
        10.0,
        10.0,
        316.0,
        720.0,
        &fun_theme,
        &mut fun_off,
        &mut Vec::new(),
    );
    assert!(
        !fun_off
            .glows
            .iter()
            .any(|g| g.id == "right_ticket_141_pip_glow"),
        "in_progress ticket #141 must suppress SceneGlow during {off_ms}ms dim phase"
    );
    let spr_off = fun_off
        .sprites
        .iter()
        .find(|s| s.id == "right_ticket_141_pip")
        .map(|s| {
            s.rgba_pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[3])
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    assert!(
        spr_off > 0 && spr_off < 120,
        "in_progress ticket #141 pip sprite must dim during {off_ms}ms phase (got {spr_off})"
    );

    // 2. Boring mode: SceneQuad pip alpha is 255 at on_ms and dimmed (~76) at off_ms.
    let mut boring_on = RenderScene::new(
        340,
        760,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.mode,
    );
    boring_on.frame_time_ms = on_ms;
    panel.append_right_panel_scene(
        10.0,
        10.0,
        316.0,
        720.0,
        &boring_theme,
        &mut boring_on,
        &mut Vec::new(),
    );
    let quad_on_a = boring_on
        .quads
        .iter()
        .find(|q| q.id == "right_ticket_141_pip")
        .map(|q| q.color.a)
        .unwrap_or(0);
    assert_eq!(quad_on_a, 255);

    let mut boring_off = RenderScene::new(
        340,
        760,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.mode,
    );
    boring_off.frame_time_ms = off_ms;
    panel.append_right_panel_scene(
        10.0,
        10.0,
        316.0,
        720.0,
        &boring_theme,
        &mut boring_off,
        &mut Vec::new(),
    );
    let quad_off_a = boring_off
        .quads
        .iter()
        .find(|q| q.id == "right_ticket_141_pip")
        .map(|q| q.color.a)
        .unwrap_or(0);
    assert!(
        quad_off_a > 0 && quad_off_a < 120,
        "Boring mode in_progress pip must dim at {off_ms}ms (got {quad_off_a})"
    );

    // 3. reduce_motion freezes bright + glow even at off_ms.
    panel.reduce_motion = true;
    let mut fun_rm = RenderScene::new(
        340,
        760,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.mode,
    );
    fun_rm.frame_time_ms = off_ms;
    panel.append_right_panel_scene(
        10.0,
        10.0,
        316.0,
        720.0,
        &fun_theme,
        &mut fun_rm,
        &mut Vec::new(),
    );
    assert!(
        fun_rm
            .glows
            .iter()
            .any(|g| g.id == "right_ticket_141_pip_glow"),
        "reduce_motion must freeze in_progress pip bright + glow"
    );

    // Switching away from Tickets or closing panel turns off has_blinking_pip().
    panel.set_tab(RightPanelTab::Files);
    assert!(!panel.has_blinking_pip());
    panel.set_tab(RightPanelTab::Tickets);
    panel.toggle_open();
    assert!(!panel.has_blinking_pip());
}

#[test]
fn ticket_134_right_panel_per_tab_scrolling_and_bounded_artifact_preview() -> TestResult {
    use owo_mux::render_target::Rect;
    use owo_mux::right_panel::{ArtifactEntry, DictationEntry, TicketEntry};

    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);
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
        })
        .collect();

    // 1. Tickets tab scrolls independently with 6px scrollbar and reveals ticket #224.
    panel.set_tab(RightPanelTab::Tickets);
    let tickets_max = panel.max_scroll_px(panel_bounds);
    assert!(tickets_max > 200.0);
    let t_scrolled = panel.scroll_by_px(10_000.0, panel_bounds);
    assert!((t_scrolled - tickets_max).abs() < 1e-6);

    let mut t_scene = RenderScene::new(340, 660, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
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
        t_scene.quads.iter().any(|q| q.id == "right_ticket_224"),
        "last ticket #224 must be visible at bottom scroll"
    );
    assert!(!t_scene.quads.iter().any(|q| q.id == "right_ticket_200"));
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
    let mut s_scene = RenderScene::new(340, 660, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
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
            .any(|q| q.id == "right_speak_pill_stage"),
        "Speak Floating Pill must remain pinned at top while transcripts scroll"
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
    let mut a0_scene = RenderScene::new(340, 660, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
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
    let mut a1_scene = RenderScene::new(340, 660, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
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
