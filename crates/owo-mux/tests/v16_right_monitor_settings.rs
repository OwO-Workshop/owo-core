//! TDD integration tests for Variant `#16` Right Panel, System Monitor (`Cmd+M`),
//! Control Plane Wire Inspector (`Cmd+M x2`), and Unified Settings (`Cmd+/`)
//! (`OwO-Workshop/owo-core-v2#64`).
//!
//! Renders all 4 views through [`SceneRasterTarget`] into real RGBA8 / PNG images,
//! verifying `0xProto` CoreText glyphs, sparklines, core/RAM/pace bars, 7-daemon fleet table,
//! `owod` `log.record` (`metric.*`) ingestion & secret scrubbing, and interactive hit rects.

use owo_ctl::LayoutRect;
use owo_mux::headless::encode_rgba_png;
use owo_mux::monitor_wire::MonitorWireState;
use owo_mux::palette::PaletteRegistry;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use owo_mux::right_panel::{RightPanelState, RightPanelTab, SpeakStatus};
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

#[test]
fn right_panel_tickets_speak_files_render_crisp_0xproto_and_hit_rects() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let boring = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);
    let fun = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);

    // 1. Tickets tab in Fun mode (verifies 2px border + 4px pixel shadow + 0xProto text + hit rects)
    let mut panel = RightPanelState::default_seeded();
    panel.set_tab(RightPanelTab::Tickets);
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

    assert!(find_rect(&hits, "right_tab_tickets").is_some());
    assert!(find_rect(&hits, "right_tab_speak").is_some());
    assert!(find_rect(&hits, "right_tab_files").is_some());
    assert!(find_rect(&hits, "right_ticket_10").is_some());
    assert!(find_rect(&hits, "right_ticket_11").is_some());
    assert!(find_rect(&hits, "right_ticket_12").is_some());
    assert!(
        scene.texts.iter().any(|t| t.text.contains("TICKETS")),
        "expected uppercase TICKETS tab label"
    );
    assert!(
        scene.texts.iter().any(|t| t.text.contains("#10")),
        "expected #10 ticket id in SceneText"
    );

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    // Fun 2px border at x=8..10 -> (16..20, 16..20) in 2x physical coords.
    assert_eq!(frame.pixel_at(17, 17), Some(fun.tokens.border));
    // Fun 4px shadow outside right/bottom edge (x = 8 + 316 + 2 = 326 -> phys 652).
    let shadow_px = frame
        .pixel_at(652, 652)
        .ok_or("missing Fun right-panel shadow px")?;
    assert!(
        shadow_px.r < fun.tokens.bg.r && shadow_px.g < fun.tokens.bg.g,
        "expected darkened 4px pixel shadow in Fun mode, got {shadow_px:?}"
    );
    // Crisp 0xProto glyph pixels inside the top tab bar.
    let tab_text_px = count_matching_pixels(&frame, 24, 24, 620, 92, |px| {
        px == fun.tokens.accent || px == fun.tokens.muted || px == fun.tokens.text
    });
    assert!(
        tab_text_px > 40,
        "expected crisp 0xProto tab glyphs, got {tab_text_px}"
    );

    // 2. Speak tab in Boring mode with Listening status (accent glow + Insert into Terminal)
    panel.set_tab(RightPanelTab::Speak);
    panel.speak_status = SpeakStatus::Listening;
    let mut speak_scene = RenderScene::new(
        340,
        840,
        2.0,
        boring.tokens.bg,
        "clean-studio",
        DisplayMode::Boring,
    );
    let mut speak_hits = Vec::new();
    panel.append_right_panel_scene(
        8.0,
        8.0,
        316.0,
        820.0,
        &boring,
        &mut speak_scene,
        &mut speak_hits,
    );

    assert!(find_rect(&speak_hits, "right_speak_insert_0").is_some());
    assert!(
        speak_scene.quads.iter().any(|q| q.kind == "glow"),
        "active Speak status should emit accent glow quad"
    );
    assert!(
        speak_scene
            .texts
            .iter()
            .any(|t| t.text.contains("LISTENING")),
        "expected LISTENING pill text"
    );
    assert!(
        speak_scene
            .texts
            .iter()
            .any(|t| t.text.contains("Insert into Terminal")),
        "expected Insert into Terminal button label"
    );
    let speak_frame = target.render_frame(&speak_scene)?;
    let speak_png = encode_rgba_png(
        speak_frame.width,
        speak_frame.height,
        &speak_frame.rgba_pixels,
    )?;
    assert_valid_png(&speak_png);
    assert!(speak_frame.has_non_empty_pixels());

    // 3. Files tab
    panel.set_tab(RightPanelTab::Files);
    let mut files_scene = RenderScene::new(
        340,
        840,
        2.0,
        boring.tokens.bg,
        "clean-studio",
        DisplayMode::Boring,
    );
    let mut files_hits = Vec::new();
    panel.append_right_panel_scene(
        8.0,
        8.0,
        316.0,
        820.0,
        &boring,
        &mut files_scene,
        &mut files_hits,
    );
    assert!(find_rect(&files_hits, "right_artifact_0").is_some());
    assert!(
        files_scene
            .texts
            .iter()
            .any(|t| t.text.contains("CHARTER.md")),
        "expected seeded artifact title"
    );
    let files_frame = target.render_frame(&files_scene)?;
    let files_png = encode_rgba_png(
        files_frame.width,
        files_frame.height,
        &files_frame.rgba_pixels,
    )?;
    assert_valid_png(&files_png);

    Ok(())
}

#[test]
fn monitor_modal_renders_cores_ram_ssd_pace_and_7_daemons_tabless() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);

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
            "owo-hw-broker",
            "owo-buddyd",
            "owo-speak",
            "owo-macros",
        ],
        "MonitorSnapshot::default_boring must include all 7 OwO v2 daemons"
    );

    mw.on_cmd_m(false);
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

    let modal_rect = find_rect(&hits, "monitor_modal").ok_or("missing monitor_modal rect")?;
    assert!(
        (modal_rect.width - 680.0).abs() < 1.0,
        "expected 680px modal"
    );
    assert!(find_rect(&hits, "monitor_close").is_some());
    assert!(scene.texts.iter().any(|t| t.text == "SYSTEM MONITOR"));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text.contains("COMPUTE & MEMORY")));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text.contains("AGENT CONTEXT & PACE")));
    assert!(scene
        .texts
        .iter()
        .any(|t| t.text.contains("OWO V2 DAEMON FLEET")));
    for name in &daemon_names {
        assert!(
            scene.texts.iter().any(|t| t.text == *name),
            "missing daemon row text for {name}"
        );
    }
    for idx in 0..8 {
        let lbl = format!("C{idx}");
        assert!(
            scene.texts.iter().any(|t| t.text == lbl),
            "missing core label {lbl}"
        );
    }

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    // Scrim outside centered 680px modal darkens background (at pixel (10, 10)).
    let scrim_px = frame.pixel_at(10, 10).ok_or("missing scrim px")?;
    assert!(
        scrim_px.r < theme.tokens.bg.r || scrim_px.g < theme.tokens.bg.g,
        "expected dark scrim outside modal"
    );
    // Core bars & RAM bars & pace bars produce ok/accent/warn pixels inside the modal.
    let bar_pixels = count_matching_pixels(&frame, 760, 280, 2120, 1520, |px| {
        px == theme.tokens.ok || px == theme.tokens.accent || px == theme.tokens.warn
    });
    assert!(
        bar_pixels > 500,
        "expected rendered core/RAM/pace bar pixels, got {bar_pixels}"
    );

    Ok(())
}

#[test]
fn wire_inspector_ingests_metric_log_records_scrubs_secrets_and_renders_modal() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DisplayMode::Fun, "slate-dark", "cyber-arcade", true);

    let mut mw = MonitorWireState::new();
    mw.on_cmd_m(true);
    assert!(
        !mw.has_tab_bar(),
        "Wire Inspector must remain strictly tab-less"
    );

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
        assert!(last.bytes > 0);
        assert_eq!(
            last.payload.pointer("/payload/api_token"),
            Some(&json!("[REDACTED]")),
            "ingest_log_record must scrub secrets via scrub_wire_payload"
        );
        last.seq
    };

    // Pausing wire stream prevents further ingestion cleanly.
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

    assert!(find_rect(&hits, "monitor_close").is_some());
    assert!(find_rect(&hits, "wire_toggle_pause").is_some());
    assert!(find_rect(&hits, "wire_add_frame").is_some());
    assert!(find_rect(&hits, "wire_replay_prev").is_some());
    assert!(find_rect(&hits, "wire_replay_next").is_some());
    assert!(find_rect(&hits, "wire_replay_live").is_some());
    assert!(find_rect(&hits, &format!("wire_row_{last_seq}")).is_some());

    assert!(scene.texts.iter().any(|t| t.text == "CONTROL PLANE WIRE"));
    // metric.* timing highlighted in accent_2.
    assert!(
        scene
            .texts
            .iter()
            .any(|t| t.text == "metric.rpc.dispatch" && t.color == theme.tokens.accent_2),
        "metric.* method should highlight in accent_2"
    );
    // Secret must never appear in any rendered SceneText.
    assert!(
        !scene
            .texts
            .iter()
            .any(|t| t.text.contains("ghp_super_secret_value_1234")),
        "raw secret leaked into rendered SceneText"
    );
    assert!(
        scene.texts.iter().any(|t| t.text.contains("[REDACTED]")),
        "expected [REDACTED] in JSON payload preview"
    );
    assert!(
        scene.texts.iter().any(|t| t.text.contains("SCM_RIGHTS")),
        "expected SCM_RIGHTS stream status cards"
    );

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    let spark_and_accent_px = count_matching_pixels(&frame, 760, 260, 2120, 1540, |px| {
        px == theme.tokens.accent || px == theme.tokens.accent_2 || px == theme.tokens.ok
    });
    assert!(
        spark_and_accent_px > 400,
        "expected sparkline and metric highlights, got {spark_and_accent_px}"
    );

    Ok(())
}

#[test]
fn settings_modal_renders_rail_search_history_and_redacted_widgets() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DisplayMode::Boring, "paper-light", "ancient-temple", false);

    let mut settings = SettingsViewState::with_core_defaults();
    settings.set_buddy_installed(true);
    settings.ingest_component_manifest(&json!({
        "service_id": "owo-speak",
        "settings_meta": {
            "category": "Speak",
            "order": 50,
            "properties": {
                "speak.api_token": {
                    "type": "string",
                    "title": "Deepgram Token",
                    "description": "Keychain secret ref for cloud fallback",
                    "x-owo-secret-ref": true,
                    "default": "raw-secret-must-drop"
                }
            }
        }
    }))?;
    settings.set_value("display.audio", json!(true), 1_000)?;
    settings.set_search_query("display");

    // Closed state emits nothing.
    let mut closed_scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        theme.tokens.bg,
        &theme.skin,
        theme.mode,
    );
    let mut closed_hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &theme,
        &mut closed_scene,
        &mut closed_hits,
    );
    assert!(closed_scene.quads.is_empty());
    assert!(closed_scene.texts.is_empty());
    assert!(closed_hits.is_empty());

    // Open state emits full 780px modal.
    settings.set_search_query("");
    settings.toggle_open();
    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        theme.tokens.bg,
        &theme.skin,
        theme.mode,
    );
    let mut hits = Vec::new();
    settings.append_settings_modal_scene(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &theme,
        &mut scene,
        &mut hits,
    );

    let modal_rect = find_rect(&hits, "settings_view").ok_or("missing settings_view rect")?;
    assert!(
        (modal_rect.width - 780.0).abs() < 1.0,
        "expected 780px modal"
    );
    assert!(find_rect(&hits, "settings_close").is_some());
    assert!(find_rect(&hits, "settings_undo").is_some());
    assert!(find_rect(&hits, "settings_rollback").is_some());
    assert!(find_rect(&hits, "settings_search").is_some());
    assert!(find_rect(&hits, "settings_cat_all").is_some());
    assert!(find_rect(&hits, "settings_cat_display").is_some());
    assert!(find_rect(&hits, "settings_row_display.mode").is_some());
    assert!(find_rect(&hits, "settings_row_display.audio").is_some());

    assert!(scene.texts.iter().any(|t| t.text == "UNIFIED OWO SETTINGS"));
    assert!(scene.texts.iter().any(|t| t.text.contains("config_rev #1")));
    assert!(scene.texts.iter().any(|t| t.text == "All Settings"));
    assert!(
        !scene
            .texts
            .iter()
            .any(|t| t.text.contains("raw-secret-must-drop")),
        "raw secret leaked into settings SceneText"
    );

    let frame = target.render_frame(&scene)?;
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    assert_valid_png(&png);
    let text_px = count_matching_pixels(&frame, 660, 320, 2220, 1480, |px| {
        px == theme.tokens.text || px == theme.tokens.accent
    });
    assert!(
        text_px > 120,
        "expected crisp 0xProto settings text pixels, got {text_px}"
    );

    Ok(())
}

#[test]
fn non_finite_and_tiny_viewports_fail_closed_without_overflow() {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);

    let panel = RightPanelState::default_seeded();
    let mut mw = MonitorWireState::new();
    mw.on_cmd_m(false);
    let mut settings = SettingsViewState::with_core_defaults();
    settings.toggle_open();

    for &(w, h) in &[(f64::NAN, 800.0), (1200.0, f64::INFINITY), (40.0, 40.0)] {
        let mut scene = RenderScene::new(200, 200, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
        let mut hits = Vec::new();
        panel.append_right_panel_scene(0.0, 0.0, w, h, &theme, &mut scene, &mut hits);
        mw.append_modal_scene(w, h, &theme, &mut scene, &mut hits);
        settings.append_settings_modal_scene(w, h, &theme, &mut scene, &mut hits);
        assert!(scene.quads.is_empty(), "expected no quads for ({w}, {h})");
        assert!(scene.texts.is_empty(), "expected no texts for ({w}, {h})");
        assert!(hits.is_empty(), "expected no hit rects for ({w}, {h})");
    }

    // Narrow 260x260 viewport stays clamped inside viewport bounds.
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
