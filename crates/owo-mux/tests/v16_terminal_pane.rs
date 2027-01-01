//! Integration & pixel-rasterization tests for Variant #16 Center Terminal (`terminal_workspace.rs`),
//! verifying flush `.v16-main.v16-frame` + 8px gap + `.v16-telemetry.v16-frame`, ANSI 16/256/24-bit
//! truecolor SGR, scrollback navigation, offline link banner + Reconnect hit target, full-height
//! native terminal viewport, agent-only optional gauges vs clean shell telemetry bar, §3.4
//! Boring/Fun layout invariance, and real `0xProto` CoreText PNG rendering (`#75`).

mod common;

use std::io::Read;
use std::os::unix::net::UnixStream;

use owo_ctl::LayoutRect;
use owo_mux::headless::encode_rgba_png;
use owo_mux::left_rail::SessionLinkState;
use owo_mux::palette::DEFAULT_BIOME;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, Rect, RenderScene, RenderedFrame, TextAlign, Z_PANEL,
};
use owo_mux::terminal_surface::{
    TELEMETRY_STRIP_GAP, TELEMETRY_STRIP_HEIGHT, main_frame_rect, telemetry_frame_rect,
};
use owo_mux::terminal_workspace::{
    MAX_VIEWER_SCROLLBACK_BYTES, Rgb, TelemetryStripData, TerminalColor, TerminalSession,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

// Why: the test helper mirrors the production scene append args (session, rect, theme, scene, hit rects).
#[allow(clippy::too_many_arguments)]
fn append_terminal_scene(
    term: &TerminalSession,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    theme: &owo_mux::palette::ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    term.append_terminal_scene_with_options(
        Rect::new(x, y, width, height),
        theme,
        owo_mux::terminal_workspace::TerminalRenderOptions {
            viewport_focused: true,
            cursor_blink_visible: true,
            empty_placeholder: None,
        },
        scene,
        hit_rects,
    );
}

fn count_non_bg_pixels(
    frame: &RenderedFrame,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    bg: ColorRgba,
) -> usize {
    let mut count = 0usize;
    for y in y0..y1.min(frame.height) {
        for x in x0..x1.min(frame.width) {
            if frame.pixel_at(x, y) != Some(bg) {
                count += 1;
            }
        }
    }
    count
}

fn has_pixel_color(
    frame: &RenderedFrame,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    target: ColorRgba,
) -> bool {
    for y in y0..y1.min(frame.height) {
        for x in x0..x1.min(frame.width) {
            if frame.pixel_at(x, y) == Some(target) {
                return true;
            }
        }
    }
    false
}

#[test]
fn vt100_sgr_16_256_truecolor_and_inverse_preserved_in_cells() -> TestResult {
    let mut screen = TerminalSession::new_empty("vt", 80, 12)?;
    // 16-color (32=green, 94=bright blue), 256-color (38;5;208 orange, 48;5;24 blue bg),
    // 24-bit truecolor (38;2;12;234;189 fg, 48;2;45;18;72 bg), bold (1), inverse (7).
    screen.feed_bytes(
        b"\x1b[1;32mOK\x1b[0m \x1b[94mHI\x1b[0m \x1b[38;5;208;48;5;24m256\x1b[0m \x1b[38;2;12;234;189;48;2;45;18;72mRGB\x1b[0m \x1b[7mINV\x1b[0m",
    );

    let rows = screen.visible_viewport_rows();
    assert_eq!(rows.len(), 12);
    let r0 = &rows[0];

    // "OK" -> bold + ANSI green (index 2)
    assert_eq!(r0[0].ch, 'O');
    assert_eq!(r0[0].fg, Some(TerminalColor::Indexed(2)));
    assert!(r0[0].bold);

    // "HI" at col 3 -> bright ANSI blue (index 12)
    assert_eq!(r0[3].ch, 'H');
    assert_eq!(r0[3].fg, Some(TerminalColor::Indexed(12)));

    // "256" at col 6 -> xterm-256 fg=208, bg=24
    assert_eq!(r0[6].ch, '2');
    assert_eq!(r0[6].fg, Some(TerminalColor::Indexed(208)));
    assert_eq!(r0[6].bg, Some(TerminalColor::Indexed(24)));

    // "RGB" at col 10 -> 24-bit truecolor fg=(12,234,189), bg=(45,18,72)
    assert_eq!(r0[10].ch, 'R');
    assert_eq!(r0[10].fg, Some(TerminalColor::Rgb(Rgb::new(12, 234, 189))));
    assert_eq!(r0[10].bg, Some(TerminalColor::Rgb(Rgb::new(45, 18, 72))));

    // "INV" at col 14 -> inverse flag set
    assert_eq!(r0[14].ch, 'I');
    assert!(r0[14].inverse);

    // Truncated truecolor/256-color SGR, out-of-range RGB channels, and colon-separated
    // ISO 8613-6 truecolor (`38:2::R:G:B`) parse cleanly without panicking.
    screen.feed_bytes(
        b"\r\n\x1b[0m\x1b[38;2;10;20\x1b[48;5mZ\x1b[38;2;300;10;20mC\x1b[38:2::1:2:3mK",
    );
    let r1 = &screen.visible_viewport_rows()[1];
    assert_eq!(r1[0].ch, 'Z');
    assert_eq!(r1[1].ch, 'C');
    // libghostty-vt parses out-of-range SGR RGB channels without panicking (truncating modulo 256).
    assert_eq!(r1[1].fg, Some(TerminalColor::Rgb(Rgb::new(44, 10, 20))));
    assert_eq!(r1[2].ch, 'K');
    assert_eq!(
        r1[2].fg,
        Some(TerminalColor::Rgb(Rgb::new(1, 2, 3))),
        "ISO 8613-6 colon SGR 38:2::1:2:3m must set truecolor RGB(1,2,3)"
    );

    // Pending-wrap at end of 4-col row ("abcd" leaves cursor_col == 4) must clamp to col 3
    // inside flush frame (2px border inset + 16px left padding = 18px).
    let registry = common::registry_with_shipped_biomes();
    let theme = registry.resolve(DEFAULT_BIOME);
    let mut term = TerminalSession::new_empty("cur-char", 4, 4)?;
    term.feed_bytes(b"abcd");
    let mut wrap_scene = RenderScene::new(
        400,
        300,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut wrap_hits = Vec::new();
    append_terminal_scene(
        &term,
        0.0,
        0.0,
        400.0,
        300.0,
        &theme,
        &mut wrap_scene,
        &mut wrap_hits,
    );
    let wrap_cursor = wrap_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_cursor")
        .ok_or("missing pending-wrap cursor")?;
    assert!(
        (wrap_cursor.x - (2.0 + 16.0 + 3.0 * owo_mux::terminal_surface::TERM_CELL_WIDTH)).abs()
            < 0.01,
        "pending-wrap cursor must clamp to col 3 inside flush 16px pad, got x={}",
        wrap_cursor.x
    );

    term = TerminalSession::new_empty("cur-char", 40, 4)?;
    term.feed_bytes(b"abc\x1b[D");
    let mut scene = RenderScene::new(
        400,
        300,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    append_terminal_scene(&term, 0.0, 0.0, 400.0, 300.0, &theme, &mut scene, &mut hits);
    assert!(scene.quads.iter().any(|q| q.id == "terminal_cursor"));
    assert!(scene.texts.iter().any(|t| t.text == "ab"));
    assert!(scene.texts.iter().any(|t| t.text == "c"));

    Ok(())
}

#[test]
fn vt100_scrollback_offset_navigation_and_clamping() -> TestResult {
    let mut screen = TerminalSession::new_empty("vt", 40, 4)?;
    for idx in 1..=10u8 {
        screen.feed_bytes(format!("\x1b[38;2;200;{idx};50mline-{idx:02}\x1b[0m\r\n").as_bytes());
    }
    assert_eq!(screen.with_vt(|vt| vt.scroll_offset()), 0);
    let live_rows = screen.visible_viewport_rows();
    let row0_text: String = live_rows[0].iter().map(|c| c.ch).collect();
    assert!(row0_text.starts_with("line-08"), "got '{row0_text}'");

    // Scroll up 4 lines into styled scrollback
    screen.with_vt_mut(|vt| vt.scroll_lines(4));
    assert_eq!(screen.with_vt(|vt| vt.scroll_offset()), 4);
    let scrolled = screen.visible_viewport_rows();
    let s0: String = scrolled[0].iter().map(|c| c.ch).collect();
    assert!(s0.starts_with("line-04"), "got '{s0}'");
    assert_eq!(
        scrolled[0][0].fg,
        Some(TerminalColor::Rgb(Rgb::new(200, 4, 50)))
    );

    // Clamp at max scrollback and scroll down past 0
    screen.with_vt_mut(|vt| vt.scroll_lines(10_000));
    let max_offset = screen.with_vt(|vt| vt.scroll_offset());
    assert_eq!(max_offset, screen.with_vt(|vt| vt.scrollback_len()));
    let top_rows = screen.visible_viewport_rows();
    let top_text: String = top_rows[0].iter().map(|c| c.ch).collect();
    assert!(top_text.starts_with("line-01"), "got '{top_text}'");

    screen.with_vt_mut(|vt| vt.scroll_lines(-2));
    assert_eq!(
        screen.with_vt(|vt| vt.scroll_offset()),
        max_offset.saturating_sub(2)
    );

    screen.with_vt_mut(|vt| vt.scroll_to_bottom());
    assert_eq!(screen.with_vt(|vt| vt.scroll_offset()), 0);
    Ok(())
}

#[test]
fn flush_main_frame_eight_px_telemetry_gap_and_v16_frame_chrome() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let fun_theme = registry.resolve("ancient-temple");
    let boring_theme = registry.resolve(DEFAULT_BIOME);

    let pane = Rect::new(306.0, 56.0, 800.0, 834.0);
    let expected_main = main_frame_rect(pane);
    let expected_tele = telemetry_frame_rect(pane);

    // Flush top/left/right on .v16-main.v16-frame, exact 8px gap, flush bottom 30px .v16-telemetry.
    assert_eq!(expected_main.x, pane.x);
    assert_eq!(expected_main.y, pane.y);
    assert_eq!(expected_main.width, pane.width);
    assert_eq!(expected_tele.x, pane.x);
    assert_eq!(expected_tele.width, pane.width);
    assert_eq!(expected_tele.height, TELEMETRY_STRIP_HEIGHT);
    assert_eq!(expected_tele.height, 30.0);
    assert!(
        ((expected_tele.y - expected_main.bottom()) - TELEMETRY_STRIP_GAP).abs() < f64::EPSILON,
        "expected exact 8px gap between main frame and telemetry strip"
    );
    assert!(
        (expected_tele.bottom() - pane.bottom()).abs() < f64::EPSILON,
        "telemetry strip bottom must be flush with pane bottom"
    );

    let mut term = TerminalSession::new("owo-mux", 80, 24)?;
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(34),
        five_h_pct: Some(28),
        seven_d_pct: Some(46),
        pace_delta_pct: None,
        cpu_pct: 18,
        ram_pct: 44,
        ssd_pct: 62,
        link_offline: false,
    });

    // Fun scene check
    let mut scene_fun = RenderScene::new(
        1_200,
        920,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.chrome_style,
    );
    let mut hits_fun = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &fun_theme,
        &mut scene_fun,
        &mut hits_fun,
    );

    let fun_main = scene_fun
        .quads
        .iter()
        .find(|q| q.id == "terminal_main_frame")
        .ok_or("missing terminal_main_frame quad")?;
    assert_eq!(
        Rect::new(fun_main.x, fun_main.y, fun_main.width, fun_main.height),
        expected_main
    );
    assert_eq!(fun_main.color, fun_theme.tokens.term_bg);
    assert_eq!(fun_main.border_width, 2.0);
    assert_eq!(fun_main.outer_outline_width, 2.0);
    assert!(fun_main.bevel_top_left.is_some());
    assert_eq!((fun_main.shadow_dx, fun_main.shadow_dy), (3.0, 3.0));
    assert_eq!(fun_main.z_layer, Z_PANEL);

    let fun_tele = scene_fun
        .quads
        .iter()
        .find(|q| q.id == "telemetry_bar")
        .ok_or("missing telemetry_bar quad")?;
    assert_eq!(
        Rect::new(fun_tele.x, fun_tele.y, fun_tele.width, fun_tele.height),
        expected_tele
    );
    assert_eq!(fun_tele.border_width, 2.0);
    assert_eq!(fun_tele.outer_outline_width, 2.0);
    assert!(fun_tele.bevel_top_left.is_some());
    assert_eq!(fun_tele.z_layer, Z_PANEL);

    // Full-height native terminal viewport fills 100% of main_frame_rect with zero composer chrome.
    assert!(
        !scene_fun
            .quads
            .iter()
            .any(|q| q.id.starts_with("terminal_composer")),
        "removed terminal_composer must not render any quads"
    );
    let vp_hit = hits_fun
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing terminal_viewport hit rect")?;
    assert_eq!(
        Rect::new(vp_hit.x, vp_hit.y, vp_hit.width, vp_hit.height),
        expected_main
    );

    // Boring scene check + §3.4 Strict Layout Invariance
    let mut scene_boring = RenderScene::new(
        1_200,
        920,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut hits_boring = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &boring_theme,
        &mut scene_boring,
        &mut hits_boring,
    );

    let boring_main = scene_boring
        .quads
        .iter()
        .find(|q| q.id == "terminal_main_frame")
        .ok_or("missing boring terminal_main_frame")?;
    assert_eq!(boring_main.border_width, 1.0);
    assert!(boring_main.outer_outline_color.is_none());
    assert!(boring_main.bevel_top_left.is_none());

    assert_eq!(
        hits_boring, hits_fun,
        "§3.4 Strict Layout Invariance: Boring and Fun hit_rects must be bit-identical"
    );

    // Verify 8px gap shows backdrop color (not covered by an opaque terminal_pane quad).
    let sentinel_backdrop = ColorRgba::rgb(0x44, 0x11, 0x66);
    let mut gap_scene = RenderScene::new(
        1_200,
        920,
        1.0,
        sentinel_backdrop,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut gap_hits = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &boring_theme,
        &mut gap_scene,
        &mut gap_hits,
    );
    let mut raster = SceneRasterTarget::new()?;
    let rendered = raster.render_frame(&gap_scene)?;
    let mid_gap_y = (expected_main.bottom() + 4.0) as u32;
    let mid_gap_x = (pane.x + pane.width * 0.5) as u32;
    assert_eq!(
        rendered.pixel_at(mid_gap_x, mid_gap_y),
        Some(sentinel_backdrop),
        "8px gap between .v16-main and .v16-telemetry must stay backdrop-visible"
    );

    Ok(())
}

#[test]
fn telemetry_strip_agent_only_gauges_clean_shell_and_thresholds() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let fun_theme = registry.resolve("ancient-temple");
    let boring_theme = registry.resolve(DEFAULT_BIOME);

    let mut term = TerminalSession::new("scratch-7", 80, 20)?;
    let pane = Rect::new(0.0, 0.0, 800.0, 600.0);
    let expected_tele = telemetry_frame_rect(pane);

    // 1. Plain shell session (agent gauges None, populated host cpu/ram/ssd) -> clean 30px frame, 0 gauges
    term.set_telemetry(TelemetryStripData {
        ctx_pct: None,
        five_h_pct: None,
        seven_d_pct: None,
        pace_delta_pct: None,
        cpu_pct: 18,
        ram_pct: 44,
        ssd_pct: 62,
        link_offline: false,
    });
    let mut scene_shell = RenderScene::new(
        800,
        600,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut hits_shell = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &boring_theme,
        &mut scene_shell,
        &mut hits_shell,
    );

    let shell_bar = scene_shell
        .quads
        .iter()
        .find(|q| q.id == "telemetry_bar")
        .ok_or("plain shell must still emit telemetry_bar frame quad")?;
    assert_eq!(
        Rect::new(shell_bar.x, shell_bar.y, shell_bar.width, shell_bar.height),
        expected_tele
    );
    let shell_bar_hit = hits_shell
        .iter()
        .find(|r| r.id == "telemetry_bar")
        .ok_or("plain shell must still emit telemetry_bar hit rect for click-to-open Cmd+M")?;
    assert_eq!(
        Rect::new(
            shell_bar_hit.x,
            shell_bar_hit.y,
            shell_bar_hit.width,
            shell_bar_hit.height
        ),
        expected_tele
    );
    assert!(
        !scene_shell
            .texts
            .iter()
            .any(|t| t.id.starts_with("telemetry_label_") || t.id.starts_with("telemetry_value_")),
        "plain shell bottom bar must emit 0 gauge labels/values"
    );
    assert!(
        !scene_shell
            .quads
            .iter()
            .any(|q| q.id.starts_with("telemetry_track_") || q.id.starts_with("telemetry_fill_")),
        "plain shell bottom bar must emit 0 gauge tracks/fills"
    );

    let find_color =
        |scene: &RenderScene, id: &str| scene.quads.iter().find(|q| q.id == id).map(|q| q.color);

    // 2. Agent/Fun session (CTX/5H/7D populated alongside host CPU/RAM/SSD) -> ONLY 3 equal-width agent gauges
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(34),
        five_h_pct: Some(28),
        seven_d_pct: Some(46),
        pace_delta_pct: None,
        cpu_pct: 18,
        ram_pct: 44,
        ssd_pct: 62,
        link_offline: false,
    });
    let mut scene_agent = RenderScene::new(
        800,
        600,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.chrome_style,
    );
    let mut hits_agent = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &fun_theme,
        &mut scene_agent,
        &mut hits_agent,
    );

    let agent_labels: Vec<&str> = scene_agent
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    let agent_values: Vec<&str> = scene_agent
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_value_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(agent_labels, vec!["CTX", "5H", "7D"]);
    assert_eq!(agent_values, vec!["34%", "28%", "46%"]);

    // Verify split left muted label + right bold value + 3px bar height + equal column widths
    let ctx_lbl = scene_agent
        .texts
        .iter()
        .find(|t| t.id == "telemetry_label_ctx")
        .ok_or("missing ctx label")?;
    assert_eq!(ctx_lbl.align, TextAlign::Left);
    assert_eq!(ctx_lbl.color, fun_theme.tokens.muted);

    let ctx_val = scene_agent
        .texts
        .iter()
        .find(|t| t.id == "telemetry_value_ctx")
        .ok_or("missing ctx value")?;
    assert_eq!(ctx_val.align, TextAlign::Right);
    assert_eq!(ctx_val.color, fun_theme.tokens.text);
    assert!(ctx_val.bold);

    // Verify agent gauge tones: CTX = accent, 5H/7D = ok; zero host CPU/RAM/SSD fills
    assert_eq!(
        find_color(&scene_agent, "telemetry_fill_ctx"),
        Some(fun_theme.tokens.accent)
    );
    assert_eq!(
        find_color(&scene_agent, "telemetry_fill_5h"),
        Some(fun_theme.tokens.ok)
    );
    assert_eq!(
        find_color(&scene_agent, "telemetry_fill_7d"),
        Some(fun_theme.tokens.ok)
    );
    assert_eq!(find_color(&scene_agent, "telemetry_fill_cpu"), None);
    assert_eq!(find_color(&scene_agent, "telemetry_fill_ram"), None);
    assert_eq!(find_color(&scene_agent, "telemetry_fill_ssd"), None);

    let agent_tracks: Vec<&owo_mux::render_target::SceneQuad> = scene_agent
        .quads
        .iter()
        .filter(|q| q.id.starts_with("telemetry_track_"))
        .collect();
    assert_eq!(agent_tracks.len(), 3);
    for tr in &agent_tracks {
        assert_eq!(tr.height, 3.0);
        assert!((tr.width - agent_tracks[0].width).abs() < 0.01);
    }

    // 3. Pillar 6 truthful omission + exact adjacent agent thresholds:
    //    74 stays normal (accent), 75 warns (>=75), 85 still warns, 86 errors (>85).
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(74),
        five_h_pct: Some(75),
        seven_d_pct: Some(85),
        pace_delta_pct: None,
        cpu_pct: 71,
        ram_pct: 85,
        ssd_pct: 86,
        link_offline: false,
    });
    let mut scene_p6 = RenderScene::new(
        800,
        600,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut hits_p6 = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &boring_theme,
        &mut scene_p6,
        &mut hits_p6,
    );
    let p6_labels: Vec<&str> = scene_p6
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(p6_labels, vec!["CTX", "5H", "7D"]);
    assert_eq!(
        find_color(&scene_p6, "telemetry_fill_ctx"),
        Some(boring_theme.tokens.accent),
        "74% must stay at base accent tone (<75)"
    );
    assert_eq!(
        find_color(&scene_p6, "telemetry_fill_5h"),
        Some(boring_theme.tokens.warn),
        "75% must enter warn tone (>=75)"
    );
    assert_eq!(
        find_color(&scene_p6, "telemetry_fill_7d"),
        Some(boring_theme.tokens.warn),
        "85% must remain warn tone (<=85)"
    );

    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(86),
        five_h_pct: None,
        seven_d_pct: None,
        pace_delta_pct: Some(0),
        cpu_pct: 12,
        ram_pct: 76,
        ssd_pct: 94,
        link_offline: false,
    });
    let mut scene_err_zero = RenderScene::new(
        800,
        600,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut hits_err_zero = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &boring_theme,
        &mut scene_err_zero,
        &mut hits_err_zero,
    );
    assert_eq!(
        find_color(&scene_err_zero, "telemetry_fill_ctx"),
        Some(boring_theme.tokens.err),
        "86% must enter err tone (>85)"
    );
    assert!(
        scene_err_zero
            .texts
            .iter()
            .any(|t| t.id == "telemetry_value_pace" && t.text == "0%")
    );
    assert_eq!(
        find_color(&scene_err_zero, "telemetry_fill_pace"),
        Some(boring_theme.tokens.ok),
        "0% PACE delta must render with ok tone"
    );

    // 4. Pillar 6 strict omission: None 5H/7D are NEVER fabricated as 0%, >100% values clamp
    //    to 100%, and PACE delta renders exact sign + color for positive, warn (-8%), and err (-15%).
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(150),
        five_h_pct: None,
        seven_d_pct: None,
        pace_delta_pct: Some(14),
        cpu_pct: 12,
        ram_pct: 76,
        ssd_pct: 94,
        link_offline: false,
    });
    let mut scene_thresh = RenderScene::new(
        800,
        600,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut hits_thresh = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &boring_theme,
        &mut scene_thresh,
        &mut hits_thresh,
    );
    let thresh_labels: Vec<&str> = scene_thresh
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        thresh_labels,
        vec!["CTX", "PACE"],
        "None 5H/7D must be silently omitted per Pillar 6 (never fake 0%) and host gauges never appear"
    );
    assert!(
        scene_thresh
            .texts
            .iter()
            .any(|t| t.id == "telemetry_value_ctx" && t.text == "100%")
    );
    assert!(
        scene_thresh
            .texts
            .iter()
            .any(|t| t.id == "telemetry_value_pace" && t.text == "+14%")
    );
    assert_eq!(
        find_color(&scene_thresh, "telemetry_fill_ctx"),
        Some(boring_theme.tokens.err)
    );
    assert_eq!(
        find_color(&scene_thresh, "telemetry_fill_pace"),
        Some(boring_theme.tokens.ok)
    );

    // Negative PACE warn (-8%) and err (-15%) sign + fill colors.
    for (delta, expected_text, expected_color) in [
        (-8_i16, "-8%", boring_theme.tokens.warn),
        (-15_i16, "-15%", boring_theme.tokens.err),
    ] {
        term.set_telemetry(TelemetryStripData {
            ctx_pct: Some(25),
            five_h_pct: None,
            seven_d_pct: None,
            pace_delta_pct: Some(delta),
            cpu_pct: 50,
            ram_pct: 60,
            ssd_pct: 70,
            link_offline: false,
        });
        let mut s = RenderScene::new(
            800,
            600,
            1.0,
            boring_theme.tokens.bg,
            &boring_theme.skin,
            boring_theme.chrome_style,
        );
        let mut h = Vec::new();
        append_terminal_scene(&term, pane.x, pane.y, pane.width, pane.height, &boring_theme, &mut s, &mut h);
        assert!(
            s.texts
                .iter()
                .any(|t| t.id == "telemetry_value_pace" && t.text == expected_text),
            "expected PACE value {expected_text} for delta {delta}"
        );
        assert_eq!(
            find_color(&s, "telemetry_fill_pace"),
            Some(expected_color),
            "unexpected PACE color for delta {delta}"
        );
    }

    // 5. Narrow-viewport PACE drop guard for max-4 agent columns:
    //    col_width_for(4) = (w - 24 - 30) / 4 < 54.0  <=>  w < 270.0.
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(25),
        five_h_pct: Some(15),
        seven_d_pct: Some(40),
        pace_delta_pct: Some(-8),
        cpu_pct: 50,
        ram_pct: 60,
        ssd_pct: 70,
        link_offline: false,
    });
    let labels_at_width = |session: &TerminalSession, w: f64| -> Vec<String> {
        let mut s = RenderScene::new(
            w.ceil() as u32,
            200,
            1.0,
            boring_theme.tokens.bg,
            &boring_theme.skin,
            boring_theme.chrome_style,
        );
        let mut h = Vec::new();
        append_terminal_scene(session, 0.0, 0.0, w, 200.0, &boring_theme, &mut s, &mut h);
        s.texts
            .iter()
            .filter(|t| t.id.starts_with("telemetry_label_"))
            .map(|t| t.text.clone())
            .collect()
    };
    assert_eq!(
        labels_at_width(&term, 269.0),
        vec!["CTX", "5H", "7D"],
        "narrow viewport (col_width_for(4) = 53.75 < 54.0) must drop PACE first"
    );
    assert_eq!(
        labels_at_width(&term, 270.0),
        vec!["CTX", "5H", "7D", "PACE"],
        "viewport at exact threshold (col_width_for(4) = 54.0) must keep PACE"
    );

    // With 3 active items (CTX, 5H, PACE), w=205.0 gives col_width_for(3) = 53.67 < 54.0,
    // exercising the `items.len() > 3` conjunct so PACE is retained only because len <= 3.
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(25),
        five_h_pct: Some(15),
        seven_d_pct: None,
        pace_delta_pct: Some(-8),
        cpu_pct: 50,
        ram_pct: 60,
        ssd_pct: 70,
        link_offline: false,
    });
    assert_eq!(
        labels_at_width(&term, 205.0),
        vec!["CTX", "5H", "PACE"],
        "3-item bar must retain PACE below 54px/col because items.len() <= 3"
    );

    Ok(())
}

#[test]
fn degenerate_and_non_finite_pane_dimensions_never_overflow_bounds() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let theme = registry.resolve("ancient-temple");
    let mut term = TerminalSession::new("tiny", 80, 24)?;
    // Populate all 4 agent gauges so degenerate widths/heights genuinely exercise column math,
    // PACE drop, and `h < 20.0 || col_w < 8.0` guards instead of returning at `items.is_empty()`.
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(50),
        five_h_pct: Some(30),
        seven_d_pct: Some(40),
        pace_delta_pct: Some(-10),
        cpu_pct: 25,
        ram_pct: 55,
        ssd_pct: 65,
        link_offline: false,
    });

    let cases = [
        Rect::new(0.0, 0.0, 0.0, 0.0),
        Rect::new(10.0, 10.0, 16.0, 24.0),
        Rect::new(10.0, 10.0, 40.0, 50.0),
        Rect::new(10.0, 10.0, 67.0, 60.0),
        Rect::new(10.0, 10.0, 68.0, 60.0),
        Rect::new(10.0, 10.0, 90.0, 60.0),
        Rect::new(10.0, 10.0, 400.0, 19.0),
        Rect::new(-5.0, -5.0, -20.0, -30.0),
        Rect::new(f64::NAN, f64::INFINITY, f64::NAN, f64::NEG_INFINITY),
    ];

    for pane in cases {
        let main = main_frame_rect(pane);
        let tele = telemetry_frame_rect(pane);
        for r in [main, tele] {
            assert!(r.x.is_finite() && r.y.is_finite());
            assert!(r.width.is_finite() && r.height.is_finite());
            assert!(r.width >= 0.0 && r.height >= 0.0);
        }

        let mut scene = RenderScene::new(
            440,
            200,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        append_terminal_scene(
            &term,
            pane.x,
            pane.y,
            pane.width,
            pane.height,
            &theme,
            &mut scene,
            &mut hits,
        );
        let gauge_count = scene
            .texts
            .iter()
            .filter(|t| t.id.starts_with("telemetry_label_"))
            .count();
        if (pane.width - 67.0).abs() < 0.01 && (pane.height - 60.0).abs() < 0.01 {
            assert_eq!(gauge_count, 0, "post-PACE-drop col_w=7.67 < 8.0 must emit 0 gauges");
        } else if (pane.width - 68.0).abs() < 0.01 && (pane.height - 60.0).abs() < 0.01 {
            assert_eq!(gauge_count, 3, "post-PACE-drop col_w=8.0 must emit 3 gauges");
        } else if (pane.width - 400.0).abs() < 0.01 && (pane.height - 19.0).abs() < 0.01 {
            assert!(
                scene.quads.iter().any(|q| q.id == "telemetry_bar"),
                "h=19.0 must keep telemetry_bar frame"
            );
            assert_eq!(gauge_count, 0, "h=19.0 < 20.0 must emit 0 gauges");
        }
        for q in &scene.quads {
            assert!(
                q.x.is_finite() && q.y.is_finite() && q.width.is_finite() && q.height.is_finite()
            );
            assert!(q.width >= 0.0 && q.height >= 0.0);
            if pane.width.is_finite()
                && pane.height.is_finite()
                && pane.width > 0.0
                && pane.height > 0.0
            {
                assert!(
                    q.x >= pane.x - 0.01 && q.x + q.width <= pane.right() + 0.01,
                    "quad {} overflowed horizontally: {:?} vs {:?}",
                    q.id,
                    (q.x, q.width),
                    (pane.x, pane.width)
                );
                assert!(
                    q.y >= pane.y - 0.01 && q.y + q.height <= pane.bottom() + 0.01,
                    "quad {} overflowed vertically: {:?} vs {:?}",
                    q.id,
                    (q.y, q.height),
                    (pane.y, pane.height)
                );
                // When an 8px gap exists between main and tele, no quad may bridge across it.
                if main.height > 0.0 && tele.y > main.bottom() {
                    let in_main = q.y + q.height <= main.bottom() + 0.01;
                    let in_tele = q.y >= tele.y - 0.01;
                    assert!(
                        in_main || in_tele,
                        "quad {} bridged across the 8px gap ({}..{} vs main_bottom={}, tele_y={})",
                        q.id,
                        q.y,
                        q.y + q.height,
                        main.bottom(),
                        tele.y
                    );
                }
            }
        }
        for r in &hits {
            assert!(
                r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()
            );
        }
    }

    Ok(())
}

#[test]
fn full_height_terminal_viewport_reclaims_main_frame_and_preserves_layout_invariance() -> TestResult
{
    let registry = common::registry_with_shipped_biomes();
    let boring_theme = registry.resolve(DEFAULT_BIOME);
    let fun_theme = registry.resolve("ancient-temple");

    let mut term = TerminalSession::new("sess-1", 80, 24)?;
    term.set_session_name("owo-mux");
    assert_eq!(term.session_name(), "owo-mux");

    let pane = Rect::new(0.0, 0.0, 800.0, 600.0);
    let expected_main = main_frame_rect(pane);
    let mut scene_fun = RenderScene::new(
        800,
        600,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.chrome_style,
    );
    let mut hits_fun = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &fun_theme,
        &mut scene_fun,
        &mut hits_fun,
    );
    assert!(
        !hits_fun
            .iter()
            .any(|r| r.id.starts_with("terminal_composer") || r.id.starts_with("composer_slash")),
        "removed bottom composer must emit zero hit_rects"
    );
    assert!(
        !scene_fun
            .quads
            .iter()
            .any(|q| q.id.starts_with("terminal_composer") || q.id.starts_with("composer_slash")),
        "removed bottom composer must emit zero quads"
    );
    let vp_hit = hits_fun
        .iter()
        .find(|r| r.id == "terminal_viewport")
        .ok_or("missing terminal_viewport hit rect")?;
    assert_eq!(
        Rect::new(vp_hit.x, vp_hit.y, vp_hit.width, vp_hit.height),
        expected_main,
        "terminal_viewport must reclaim 100% of main_frame_rect"
    );

    // §3.4 Strict Layout Invariance holds across Boring and Fun.
    let mut scene_boring = RenderScene::new(
        800,
        600,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut hits_boring = Vec::new();
    append_terminal_scene(
        &term,
        pane.x,
        pane.y,
        pane.width,
        pane.height,
        &boring_theme,
        &mut scene_boring,
        &mut hits_boring,
    );
    assert_eq!(hits_boring, hits_fun);

    Ok(())
}

#[test]
fn append_terminal_scene_renders_ansi_grid_offline_banner_and_real_png() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let fun_theme = registry.resolve("ancient-temple");
    let boring_theme = registry.resolve(DEFAULT_BIOME);

    let mut term = TerminalSession::new("owo-mux", 80, 20)?;
    term.feed_bytes(
        b"\r\n\x1b[1;32mPASS\x1b[0m cargo test --workspace\r\n\x1b[38;2;255;120;40mTRUECOLOR\x1b[0m \x1b[48;5;24;37mBG256\x1b[0m \x1b[7mINVERSE\x1b[0m\r\n$ ",
    );
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(34),
        five_h_pct: Some(28),
        seven_d_pct: Some(46),
        pace_delta_pct: None,
        cpu_pct: 18,
        ram_pct: 44,
        ssd_pct: 62,
        link_offline: true,
    });

    let mut scene_fun = RenderScene::new(
        800,
        620,
        2.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.chrome_style,
    );
    let mut hit_fun: Vec<LayoutRect> = Vec::new();
    append_terminal_scene(
        &term,
        10.0,
        10.0,
        780.0,
        600.0,
        &fun_theme,
        &mut scene_fun,
        &mut hit_fun,
    );

    assert!(hit_fun.iter().any(|r| r.id == "terminal_pane"));
    assert!(hit_fun.iter().any(|r| r.id == "terminal_viewport"));
    assert!(!hit_fun.iter().any(|r| r.id == "terminal_composer"));
    assert!(hit_fun.iter().any(|r| r.id == "telemetry_bar"));
    assert!(hit_fun.iter().any(|r| r.id == "terminal_reconnect"));
    assert!(
        scene_fun
            .texts
            .iter()
            .any(|t| t.text.contains("LINK DISCONNECTED")),
        "offline banner must show disconnected warning"
    );

    // Compact batching check: 5 terminal lines with <= 4 runs each -> well under 30 SceneTexts for grid
    let grid_text_count = scene_fun
        .texts
        .iter()
        .filter(|t| t.id.starts_with("term_run_"))
        .count();
    assert!(
        grid_text_count > 0 && grid_text_count < 30,
        "expected batched terminal runs (1..30), got {grid_text_count}"
    );

    let mut target = SceneRasterTarget::new()?;
    let rendered_fun = target.render_frame(&scene_fun)?;
    assert_eq!((rendered_fun.width, rendered_fun.height), (1600, 1240));
    assert!(rendered_fun.has_non_empty_pixels());

    assert!(
        has_pixel_color(
            &rendered_fun,
            0,
            0,
            rendered_fun.width,
            rendered_fun.height,
            ColorRgba::rgb(255, 120, 40)
        ),
        "truecolor RGB(255, 120, 40) glyphs must appear in rendered pixels"
    );
    assert!(
        has_pixel_color(
            &rendered_fun,
            0,
            0,
            rendered_fun.width,
            rendered_fun.height,
            fun_theme.tokens.accent
        ),
        "cursor / prompt accent color must appear in rendered pixels"
    );
    let term_glyph_px =
        count_non_bg_pixels(&rendered_fun, 60, 120, 1200, 500, fun_theme.tokens.term_bg);
    assert!(
        term_glyph_px > 400,
        "expected crisp 0xProto terminal glyph pixels, got {term_glyph_px}"
    );

    // §3.4 Strict Layout Invariance even when offline
    let mut scene_boring_offline = RenderScene::new(
        800,
        620,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.chrome_style,
    );
    let mut hit_boring_offline = Vec::new();
    append_terminal_scene(
        &term,
        10.0,
        10.0,
        780.0,
        600.0,
        &boring_theme,
        &mut scene_boring_offline,
        &mut hit_boring_offline,
    );
    assert_eq!(hit_boring_offline, hit_fun);

    let mut target_boring = SceneRasterTarget::new()?;
    let rendered_boring = target_boring.render_frame(&scene_boring_offline)?;
    let fun_bytes = encode_rgba_png(
        rendered_fun.width,
        rendered_fun.height,
        &rendered_fun.rgba_pixels,
    )?;
    let boring_bytes = encode_rgba_png(
        rendered_boring.width,
        rendered_boring.height,
        &rendered_boring.rgba_pixels,
    )?;
    assert_eq!(&fun_bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&boring_bytes[..8], b"\x89PNG\r\n\x1a\n");

    Ok(())
}

#[test]
fn empty_terminal_welcome_scrollback_cursor_hide_and_tab_expansion() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let theme = registry.resolve(DEFAULT_BIOME);

    let mut term = TerminalSession::new_empty("empty-sess", 80, 20)?;
    term.set_link_state(SessionLinkState::Connected);

    let mut scene = RenderScene::new(
        800,
        620,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut hit_rects = Vec::new();
    append_terminal_scene(
        &term,
        10.0,
        10.0,
        780.0,
        600.0,
        &theme,
        &mut scene,
        &mut hit_rects,
    );

    assert!(
        scene
            .texts
            .iter()
            .any(|t| t.text == "$ waiting for owo-ptyd shell..." && t.color == theme.tokens.muted),
        "empty terminal buffer must render muted welcome line"
    );
    assert!(
        !hit_rects.iter().any(|r| r.id == "terminal_reconnect"),
        "connected session without link_offline must not emit terminal_reconnect button"
    );

    // Scrolled up into history hides the live block cursor
    let mut screen_small = TerminalSession::new_empty("vt", 40, 3)?;
    screen_small.feed_bytes(b"a\r\nb\r\nc\r\nd\r\n");
    term = screen_small;
    term.with_vt_mut(|vt| vt.scroll_lines(1));
    assert_eq!(term.with_vt(|vt| vt.scroll_offset()), 1);
    assert_eq!(term.visible_viewport_rows().len(), 3);

    let mut scrolled_scene = RenderScene::new(
        800,
        620,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut scrolled_hits = Vec::new();
    append_terminal_scene(
        &term,
        10.0,
        10.0,
        780.0,
        600.0,
        &theme,
        &mut scrolled_scene,
        &mut scrolled_hits,
    );
    assert!(
        !scrolled_scene
            .quads
            .iter()
            .any(|q| q.id == "terminal_cursor"),
        "block cursor must hide when scrolled up into scrollback"
    );

    // CSI 2J clear after prior scrollback must NOT falsely display the welcome line
    term.with_vt_mut(|vt| vt.scroll_to_bottom());
    assert_eq!(term.with_vt(|vt| vt.scroll_offset()), 0);
    term.feed_bytes(b"\x1b[2J\x1b[H");
    let mut cleared_scene = RenderScene::new(
        800,
        620,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut cleared_hits = Vec::new();
    append_terminal_scene(
        &term,
        10.0,
        10.0,
        780.0,
        600.0,
        &theme,
        &mut cleared_scene,
        &mut cleared_hits,
    );
    assert!(
        !cleared_scene
            .texts
            .iter()
            .any(|t| t.id == "term_welcome_line"),
        "clear (CSI 2J) on session with scrollback must not re-show welcome line"
    );

    assert!(term.with_vt(|vt| vt.scrollback_bytes()) <= MAX_VIEWER_SCROLLBACK_BYTES);

    Ok(())
}

#[test]
fn vt100_alternate_screen_save_restore_scrollback_isolation_and_resize() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let theme = registry.resolve(DEFAULT_BIOME);

    let mut term = TerminalSession::new_empty("alt-screen", 40, 3)?;
    term.feed_bytes(b"sb-0\r\nsb-1\r\nmain-0\r\n\x1b[32mmain-1\x1b[0m\r\nmain-2");
    assert!(
        !term
            .with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
    );
    let sb_before = term.with_vt(|vt| vt.scrollback_len());
    assert_eq!(sb_before, 2);
    let main_lines_before = term.with_vt(|vt| vt.visible_lines());
    let main_cursor_before = term.with_vt(|vt| {
        let cur = vt.cursor();
        (cur.row, cur.col)
    });
    assert_eq!(main_cursor_before, (2, 6));

    // Enter alternate screen (?1049h): grid clears, welcome line suppressed.
    term.feed_bytes(b"\x1b[?1049h\x1b[H");
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
    );
    assert_eq!(
        term.with_vt(|vt| {
            let cur = vt.cursor();
            (cur.row, cur.col)
        }),
        (0, 0)
    );
    assert_eq!(term.with_vt(|vt| vt.line_text(0)).as_deref(), Some(""));

    let mut empty_alt_scene = RenderScene::new(
        800,
        620,
        1.0,
        theme.tokens.bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut empty_alt_hits = Vec::new();
    append_terminal_scene(
        &term,
        10.0,
        10.0,
        780.0,
        600.0,
        &theme,
        &mut empty_alt_scene,
        &mut empty_alt_hits,
    );
    assert!(
        !empty_alt_scene
            .texts
            .iter()
            .any(|t| t.id == "term_welcome_line"),
        "empty alternate screen must never paint the shell waiting welcome line"
    );

    // Nested ?1049h follows xterm/Ghostty semantics (clears alt screen without corrupting primary snapshot or scrollback).
    term.feed_bytes(b"VIM_HEADER");
    term.feed_bytes(b"\x1b[?1049h");
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
    );
    assert_eq!(term.with_vt(|vt| vt.scrollback_len()), sb_before);

    // Heavy TUI line feeds inside alt screen must NEVER pollute primary scrollback.
    term.feed_bytes(b"\r\ntui-1\r\ntui-2\r\ntui-3\r\ntui-4\r\ntui-5\r\n");
    assert_eq!(term.with_vt(|vt| vt.scrollback_len()), sb_before);
    term.with_vt_mut(|vt| vt.scroll_lines(5));
    assert_eq!(
        term.with_vt(|vt| vt.scroll_offset()),
        0,
        "scrollback navigation must be disabled while alternate screen is active"
    );

    // Resize while in alternate screen (3 -> 4 rows), then exit (?1049l): GhosttyVt
    // reflows the inactive primary buffer by pulling 1 scrollback line (`sb-1`) into view.
    let _ = term.resize(24, 4)?;
    term.feed_bytes(b"\x1b[?1049l");
    assert!(
        !term
            .with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
    );
    assert_eq!(term.with_vt(|vt| vt.scrollback_len()), sb_before - 1);
    assert_eq!(
        term.with_vt(|vt| {
            let cur = vt.cursor();
            (cur.row, cur.col)
        }),
        (3, main_cursor_before.1)
    );
    assert_eq!(term.with_vt(|vt| vt.line_text(0)).as_deref(), Some("sb-1"));
    assert_eq!(
        term.with_vt(|vt| vt.line_text(1)),
        main_lines_before.first().cloned()
    );
    assert_eq!(
        term.with_vt(|vt| vt.line_text(2)),
        main_lines_before.get(1).cloned()
    );
    assert_eq!(
        term.with_vt(|vt| vt.line_text(3)),
        main_lines_before.get(2).cloned()
    );

    // Also verify ?1047h/l and ?47h/l enter/leave alt screen cleanly without polluting scrollback.
    let sb_after_reflow = term.with_vt(|vt| vt.scrollback_len());
    for (enter, leave) in [
        (b"\x1b[?1047h".as_slice(), b"\x1b[?1047l".as_slice()),
        (b"\x1b[?47h".as_slice(), b"\x1b[?47l".as_slice()),
    ] {
        term.feed_bytes(enter);
        assert!(
            term.with_vt(|vt| vt.modes())
                .contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
        );
        term.feed_bytes(b"alt-a\r\nalt-b\r\nalt-c\r\nalt-d\r\nalt-e\r\n");
        assert_eq!(term.with_vt(|vt| vt.scrollback_len()), sb_after_reflow);
        term.feed_bytes(leave);
        assert!(
            !term
                .with_vt(|vt| vt.modes())
                .contains(owo_mux::terminal_vt::TermModes::ALT_SCREEN)
        );
        assert_eq!(term.with_vt(|vt| vt.line_text(0)).as_deref(), Some("sb-1"));
    }

    Ok(())
}

#[test]
fn vt100_cursor_visibility_dec_25_suppresses_and_restores_cursor_quad() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let theme = registry.resolve(DEFAULT_BIOME);

    let mut term = TerminalSession::new("cursor-vis", 80, 20)?;
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::SHOW_CURSOR)
    );

    let has_cursor = |t: &TerminalSession| {
        let mut scene = RenderScene::new(
            800,
            620,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        append_terminal_scene(t, 10.0, 10.0, 780.0, 600.0, &theme, &mut scene, &mut hits);
        scene.quads.iter().any(|q| q.id == "terminal_cursor")
    };

    assert!(has_cursor(&term), "default cursor must render");

    term.feed_bytes(b"\x1b[?25l");
    assert!(
        !term
            .with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::SHOW_CURSOR)
    );
    assert!(
        !has_cursor(&term),
        "CSI ?25l must suppress terminal_cursor quad"
    );

    // Compound DEC sequence re-enables cursor and bracketed paste together.
    term.feed_bytes(b"\x1b[?25;2004h");
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::SHOW_CURSOR)
    );
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::BRACKETED_PASTE)
    );
    assert!(
        has_cursor(&term),
        "CSI ?25h must restore terminal_cursor quad"
    );

    Ok(())
}

#[test]
fn vt100_bracketed_paste_mode_and_injection_stripping() -> TestResult {
    assert_eq!(b"hello".to_vec(), b"hello");
    assert_eq!(
        b"\x1b[200~abadbc\x1b[201~".to_vec(),
        b"\x1b[200~abadbc\x1b[201~"
    );

    let (client, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = TerminalSession::new_empty("paste-test", 80, 20)?;
    term.attach_stream_with_decoder(
        client,
        owo_mux::terminal_workspace::ReplayFrameDecoder::Live,
    )?;
    assert!(
        !term
            .with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::BRACKETED_PASTE)
    );

    // Raw paste when ?2004 is off.
    let _ = term.send_paste("echo ok\n")?;
    let mut buf = [0u8; 256];
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"echo ok\n");

    // Enable ?2004h and paste payload with embedded breakout sequence.
    term.feed_bytes(b"\x1b[?2004h");
    assert!(
        term.with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::BRACKETED_PASTE)
    );
    let _ = term.send_paste("line1\x1b[201~evil\nline2")?;
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"\x1b[200~line1evil\nline2\x1b[201~");

    // Disable ?2004l and confirm paste reverts to raw bytes.
    term.feed_bytes(b"\x1b[?2004l");
    assert!(
        !term
            .with_vt(|vt| vt.modes())
            .contains(owo_mux::terminal_vt::TermModes::BRACKETED_PASTE)
    );
    let _ = term.send_paste("plain")?;
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"plain");

    Ok(())
}

#[test]
fn telemetry_strip_never_renders_host_cpu_ram_ssd_gauges() -> TestResult {
    let registry = common::registry_with_shipped_biomes();
    let minimal_theme = registry.resolve(DEFAULT_BIOME);
    let pixel_theme = registry.resolve("ancient-temple");
    let pane = Rect::new(10.0, 10.0, 780.0, 600.0);
    let expected_tele = telemetry_frame_rect(pane);

    for theme in [&minimal_theme, &pixel_theme] {
        // Plain shell with populated non-zero host metrics: 0 gauges, frame + hit rect intact.
        let mut shell_term = TerminalSession::new_empty("host-omitted-shell", 80, 24)?;
        shell_term.set_telemetry(TelemetryStripData {
            ctx_pct: None,
            five_h_pct: None,
            seven_d_pct: None,
            pace_delta_pct: None,
            cpu_pct: 33,
            ram_pct: 48,
            ssd_pct: 55,
            link_offline: false,
        });
        let mut shell_scene = RenderScene::new(
            800,
            620,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut shell_hits = Vec::new();
        append_terminal_scene(
            &shell_term,
            pane.x,
            pane.y,
            pane.width,
            pane.height,
            theme,
            &mut shell_scene,
            &mut shell_hits,
        );

        let bar_quad = shell_scene
            .quads
            .iter()
            .find(|q| q.id == "telemetry_bar")
            .ok_or("missing telemetry_bar quad on plain shell")?;
        assert_eq!(
            Rect::new(bar_quad.x, bar_quad.y, bar_quad.width, bar_quad.height),
            expected_tele
        );
        assert!(
            shell_hits.iter().any(|r| {
                r.id == "telemetry_bar"
                    && Rect::new(r.x, r.y, r.width, r.height) == expected_tele
            }),
            "telemetry_bar hit rect must stay intact at telemetry_frame_rect(pane)"
        );
        for slug in ["cpu", "ram", "ssd"] {
            assert!(
                !shell_scene.texts.iter().any(|t| {
                    t.id == format!("telemetry_label_{slug}")
                        || t.id == format!("telemetry_value_{slug}")
                }),
                "bottom context bar must never emit host {slug} text"
            );
            assert!(
                !shell_scene.quads.iter().any(|q| {
                    q.id == format!("telemetry_track_{slug}")
                        || q.id == format!("telemetry_fill_{slug}")
                }),
                "bottom context bar must never emit host {slug} track/fill"
            );
        }

        // Agent session with populated host + agent metrics: only agent gauges, zero host gauges.
        let mut agent_term = TerminalSession::new_empty("host-omitted-agent", 80, 24)?;
        agent_term.set_telemetry(TelemetryStripData {
            ctx_pct: Some(41),
            five_h_pct: Some(19),
            seven_d_pct: Some(52),
            pace_delta_pct: Some(9),
            cpu_pct: 88,
            ram_pct: 77,
            ssd_pct: 66,
            link_offline: false,
        });
        let mut agent_scene = RenderScene::new(
            800,
            620,
            1.0,
            theme.tokens.bg,
            &theme.skin,
            theme.chrome_style,
        );
        let mut agent_hits = Vec::new();
        append_terminal_scene(
            &agent_term,
            pane.x,
            pane.y,
            pane.width,
            pane.height,
            theme,
            &mut agent_scene,
            &mut agent_hits,
        );

        let labels: Vec<&str> = agent_scene
            .texts
            .iter()
            .filter(|t| t.id.starts_with("telemetry_label_"))
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(labels, vec!["CTX", "5H", "7D", "PACE"]);
        assert_eq!(
            shell_hits, agent_hits,
            "switching between plain shell and agent session must keep identical hit geometry"
        );
    }
    Ok(())
}
