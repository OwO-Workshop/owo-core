//! Integration & pixel-rasterization tests for Variant #16 Center Terminal (`terminal_pane.rs`),
//! verifying flush `.v16-main.v16-frame` + 8px gap + `.v16-telemetry.v16-frame`, ANSI 16/256/24-bit
//! truecolor SGR, scrollback navigation, offline link banner + Reconnect hit target, multi-line
//! composer (`Shift+Enter`, `Enter` submit, `Up/Down` history, cursor, `/slash` hints, 4-line
//! auto-grow, session-named placeholder), 6-gauge agent vs 3-gauge shell telemetry bars, §3.4
//! Boring/Fun layout invariance, and real `0xProto` CoreText PNG rendering (`#75`).

use std::io::Read;
use std::os::unix::net::UnixStream;

use owo_ctl::LayoutRect;
use owo_mux::headless::encode_rgba_png;
use owo_mux::left_rail::SessionLinkState;
use owo_mux::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, Rect, RenderScene, RenderedFrame, TextAlign, Z_PANEL,
};
use owo_mux::terminal_pane::{
    format_pty_paste, main_frame_rect, telemetry_frame_rect, PtyStreamTerminal, TelemetryStripData,
    TerminalColor, Vt100Screen, MAX_VIEWER_SCROLLBACK_BYTES, TELEMETRY_STRIP_GAP,
    TELEMETRY_STRIP_HEIGHT,
};
use owo_mux::DisplayMode;

type TestResult = Result<(), Box<dyn std::error::Error>>;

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
    let mut screen = Vt100Screen::new(80, 12)?;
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
    assert_eq!(r0[10].fg, Some(TerminalColor::Rgb(12, 234, 189)));
    assert_eq!(r0[10].bg, Some(TerminalColor::Rgb(45, 18, 72)));

    // "INV" at col 14 -> inverse flag set
    assert_eq!(r0[14].ch, 'I');
    assert!(r0[14].inverse);

    // Truncated truecolor/256-color SGR, unsupported 38;3, colon subparams, and >255 channels
    // never mis-execute as SGR 0/1 or panic.
    screen.feed_bytes(
        b"\r\n\x1b[38;2;10;20\x1b[48;5mZ\x1b[38;3;1mN\x1b[38;2;300;10;20mC\x1b[38:2::1:2:3mK",
    );
    let r1 = &screen.visible_viewport_rows()[1];
    assert_eq!(r1[0].ch, 'Z');
    assert_eq!(r1[1].ch, 'N');
    assert!(
        !r1[1].bold,
        "unsupported 38;3;1m must not execute trailing 1 as bold"
    );
    assert_eq!(r1[2].ch, 'C');
    assert_eq!(r1[2].fg, Some(TerminalColor::Rgb(255, 10, 20)));
    assert_eq!(r1[3].ch, 'K');
    assert_eq!(r1[3].fg, Some(TerminalColor::Rgb(255, 10, 20)));

    // Pending-wrap at end of 4-col row ("abcd" leaves cursor_col == 4) must clamp to col 3
    // inside flush frame (2px border inset + 16px left padding = 18px).
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let mut term = PtyStreamTerminal::new("cur-char", 4, 4)?;
    *term.screen_mut() = Vt100Screen::new(4, 4)?;
    term.screen_mut().feed_bytes(b"abcd");
    let mut wrap_scene = RenderScene::new(400, 300, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut wrap_hits = Vec::new();
    term.append_terminal_scene(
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
        (wrap_cursor.x - (2.0 + 16.0 + 3.0 * 8.06)).abs() < 0.01,
        "pending-wrap cursor must clamp to col 3 inside flush 16px pad, got x={}",
        wrap_cursor.x
    );

    *term.screen_mut() = Vt100Screen::new(40, 4)?;
    term.screen_mut().feed_bytes(b"abc\x1b[D");
    let mut scene = RenderScene::new(400, 300, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hits = Vec::new();
    term.append_terminal_scene(0.0, 0.0, 400.0, 300.0, &theme, &mut scene, &mut hits);
    assert!(scene.quads.iter().any(|q| q.id == "terminal_cursor"));
    assert!(scene.texts.iter().any(|t| t.text == "ab"));
    assert!(scene.texts.iter().any(|t| t.text == "c"));

    Ok(())
}

#[test]
fn vt100_scrollback_offset_navigation_and_clamping() -> TestResult {
    let mut screen = Vt100Screen::new(40, 4)?;
    for idx in 1..=10u8 {
        screen.feed_bytes(format!("\x1b[38;2;200;{idx};50mline-{idx:02}\x1b[0m\r\n").as_bytes());
    }
    assert_eq!(screen.scroll_offset(), 0);
    let live_rows = screen.visible_viewport_rows();
    let row0_text: String = live_rows[0].iter().map(|c| c.ch).collect();
    assert!(row0_text.starts_with("line-08"), "got '{row0_text}'");

    // Scroll up 4 lines into styled scrollback
    screen.scroll_lines(4);
    assert_eq!(screen.scroll_offset(), 4);
    let scrolled = screen.visible_viewport_rows();
    let s0: String = scrolled[0].iter().map(|c| c.ch).collect();
    assert!(s0.starts_with("line-04"), "got '{s0}'");
    assert_eq!(scrolled[0][0].fg, Some(TerminalColor::Rgb(200, 4, 50)));

    // Clamp at max scrollback and scroll down past 0
    screen.scroll_lines(10_000);
    let max_offset = screen.scroll_offset();
    assert_eq!(max_offset, screen.scrollback().len());
    let top_rows = screen.visible_viewport_rows();
    let top_text: String = top_rows[0].iter().map(|c| c.ch).collect();
    assert!(top_text.starts_with("line-01"), "got '{top_text}'");

    screen.scroll_lines(-2);
    assert_eq!(screen.scroll_offset(), max_offset.saturating_sub(2));

    screen.scroll_to_bottom();
    assert_eq!(screen.scroll_offset(), 0);
    Ok(())
}

#[test]
fn flush_main_frame_eight_px_telemetry_gap_and_v16_frame_chrome() -> TestResult {
    let registry = PaletteRegistry::new();
    let fun_theme = registry.resolve(
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        true,
    );
    let boring_theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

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

    let mut term = PtyStreamTerminal::new("owo-mux", 80, 24)?;
    term.set_show_agent_gauges(true);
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
        fun_theme.mode,
    );
    let mut hits_fun = Vec::new();
    term.append_terminal_scene(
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

    // Flush 2px border divider + panel_2 composer container + recessed 2px bg textarea.
    let divider = scene_fun
        .quads
        .iter()
        .find(|q| q.id == "terminal_composer_divider")
        .ok_or("missing terminal_composer_divider")?;
    assert_eq!(divider.height, 2.0);
    assert_eq!(divider.color, fun_theme.tokens.border);

    let comp_box = scene_fun
        .quads
        .iter()
        .find(|q| q.id == "terminal_composer")
        .ok_or("missing terminal_composer quad")?;
    assert_eq!(comp_box.color, fun_theme.tokens.panel_2);

    let textarea = scene_fun
        .quads
        .iter()
        .find(|q| q.id == "terminal_composer_input")
        .ok_or("missing terminal_composer_input quad")?;
    assert_eq!(textarea.color, fun_theme.tokens.bg);
    assert_eq!(textarea.border_width, 2.0);
    assert_eq!(textarea.border_color, Some(fun_theme.tokens.border));

    // Boring scene check + §3.4 Strict Layout Invariance
    let mut scene_boring = RenderScene::new(
        1_200,
        920,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.mode,
    );
    let mut hits_boring = Vec::new();
    term.append_terminal_scene(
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
        boring_theme.mode,
    );
    let mut gap_hits = Vec::new();
    term.append_terminal_scene(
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
fn telemetry_strip_six_agent_gauges_vs_three_shell_gauges_and_thresholds() -> TestResult {
    let registry = PaletteRegistry::new();
    let fun_theme = registry.resolve(
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        true,
    );
    let boring_theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

    let mut term = PtyStreamTerminal::new("scratch-7", 80, 20)?;

    // 1. Plain shell session (agent gauges None, show_agent_gauges false) -> 3 equal-width gauges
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
        boring_theme.mode,
    );
    let mut hits_shell = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
        &boring_theme,
        &mut scene_shell,
        &mut hits_shell,
    );

    let shell_labels: Vec<&str> = scene_shell
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    let shell_values: Vec<&str> = scene_shell
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_value_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(shell_labels, vec!["CPU", "RAM", "SSD"]);
    assert_eq!(shell_values, vec!["18%", "44%", "62%"]);

    // Verify split left muted label + right bold value + 3px bar height + equal column widths
    let cpu_lbl = scene_shell
        .texts
        .iter()
        .find(|t| t.id == "telemetry_label_cpu")
        .ok_or("missing cpu label")?;
    assert_eq!(cpu_lbl.align, TextAlign::Left);
    assert_eq!(cpu_lbl.color, boring_theme.tokens.muted);

    let cpu_val = scene_shell
        .texts
        .iter()
        .find(|t| t.id == "telemetry_value_cpu")
        .ok_or("missing cpu value")?;
    assert_eq!(cpu_val.align, TextAlign::Right);
    assert_eq!(cpu_val.color, boring_theme.tokens.text);
    assert!(cpu_val.bold);

    let shell_tracks: Vec<&owo_mux::render_target::SceneQuad> = scene_shell
        .quads
        .iter()
        .filter(|q| q.id.starts_with("telemetry_track_"))
        .collect();
    assert_eq!(shell_tracks.len(), 3);
    for tr in &shell_tracks {
        assert_eq!(tr.height, 3.0);
        assert!((tr.width - shell_tracks[0].width).abs() < 0.01);
    }

    // Normal baseline tones in Boring Slate Dark: CPU=ok, RAM=accent, SSD=accent
    let find_color =
        |scene: &RenderScene, id: &str| scene.quads.iter().find(|q| q.id == id).map(|q| q.color);
    assert_eq!(
        find_color(&scene_shell, "telemetry_fill_cpu"),
        Some(boring_theme.tokens.ok)
    );
    assert_eq!(
        find_color(&scene_shell, "telemetry_fill_ram"),
        Some(boring_theme.tokens.accent)
    );
    assert_eq!(
        find_color(&scene_shell, "telemetry_fill_ssd"),
        Some(boring_theme.tokens.accent)
    );

    // 2. Agent/Fun session (ctx_pct.is_some() or show_agent_gauges) -> all 6 equal-width gauges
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
        fun_theme.mode,
    );
    let mut hits_agent = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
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
    assert_eq!(agent_labels, vec!["CTX", "5H", "7D", "CPU", "RAM", "SSD"]);
    assert_eq!(agent_values, vec!["34%", "28%", "46%", "18%", "44%", "62%"]);

    // Verify exact 01-fun-ancient-temple.png tones: CTX/RAM/SSD = accent (#ff9f1c), 5H/7D/CPU = ok (#84cc16)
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
    assert_eq!(
        find_color(&scene_agent, "telemetry_fill_cpu"),
        Some(fun_theme.tokens.ok)
    );
    assert_eq!(
        find_color(&scene_agent, "telemetry_fill_ram"),
        Some(fun_theme.tokens.accent)
    );
    assert_eq!(
        find_color(&scene_agent, "telemetry_fill_ssd"),
        Some(fun_theme.tokens.accent)
    );

    let agent_tracks: Vec<&owo_mux::render_target::SceneQuad> = scene_agent
        .quads
        .iter()
        .filter(|q| q.id.starts_with("telemetry_track_"))
        .collect();
    assert_eq!(agent_tracks.len(), 6);
    for tr in &agent_tracks {
        assert_eq!(tr.height, 3.0);
        assert!((tr.width - agent_tracks[0].width).abs() < 0.01);
    }

    // 3. Pillar 6 truthful omission: None for 5H/7D/PACE silently omits them;
    //    agent gauges warn at >=75% (70 stays accent); host gauges warn at >70 and err at >85.
    term.set_show_agent_gauges(false);
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(70),
        five_h_pct: None,
        seven_d_pct: None,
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
        boring_theme.mode,
    );
    let mut hits_p6 = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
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
    assert_eq!(p6_labels, vec!["CTX", "CPU", "RAM", "SSD"]);
    assert_eq!(
        find_color(&scene_p6, "telemetry_fill_ctx"),
        Some(boring_theme.tokens.accent)
    );
    assert_eq!(
        find_color(&scene_p6, "telemetry_fill_cpu"),
        Some(boring_theme.tokens.warn)
    );
    assert_eq!(
        find_color(&scene_p6, "telemetry_fill_ram"),
        Some(boring_theme.tokens.warn)
    );
    assert_eq!(
        find_color(&scene_p6, "telemetry_fill_ssd"),
        Some(boring_theme.tokens.err)
    );

    // 4. Pillar 6 strict omission even when show_agent_gauges=true: None 5H/7D are NEVER
    //    fabricated as 0%, >100% values clamp to 100%, and PACE delta renders with sign + color.
    term.set_show_agent_gauges(true);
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
        boring_theme.mode,
    );
    let mut hits_thresh = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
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
        vec!["CTX", "PACE", "CPU", "RAM", "SSD"],
        "None 5H/7D must be silently omitted per Pillar 6 (never fake 0%)"
    );
    assert!(scene_thresh
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_ctx" && t.text == "100%"));
    assert!(scene_thresh
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_pace" && t.text == "+14%"));
    assert_eq!(
        find_color(&scene_thresh, "telemetry_fill_pace"),
        Some(boring_theme.tokens.ok)
    );
    assert_eq!(
        find_color(&scene_thresh, "telemetry_fill_cpu"),
        Some(boring_theme.tokens.ok)
    );
    assert_eq!(
        find_color(&scene_thresh, "telemetry_fill_ram"),
        Some(boring_theme.tokens.warn)
    );
    assert_eq!(
        find_color(&scene_thresh, "telemetry_fill_ssd"),
        Some(boring_theme.tokens.err)
    );

    Ok(())
}

#[test]
fn degenerate_and_non_finite_pane_dimensions_never_overflow_bounds() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        true,
    );
    let mut term = PtyStreamTerminal::new("tiny", 80, 24)?;
    term.set_show_agent_gauges(true);
    term.set_composer_focused(true);
    term.push_composer_text("line1\nline2\nline3");

    let cases = [
        Rect::new(0.0, 0.0, 0.0, 0.0),
        Rect::new(10.0, 10.0, 16.0, 24.0),
        Rect::new(10.0, 10.0, 40.0, 50.0),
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

        let mut scene = RenderScene::new(200, 200, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
        let mut hits = Vec::new();
        term.append_terminal_scene(
            pane.x,
            pane.y,
            pane.width,
            pane.height,
            &theme,
            &mut scene,
            &mut hits,
        );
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
fn multiline_composer_editing_history_focus_slash_hints_and_height_growth() -> TestResult {
    let registry = PaletteRegistry::new();
    let boring_theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let fun_theme = registry.resolve(
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        true,
    );

    let mut term = PtyStreamTerminal::new("sess-1", 80, 24)?;
    term.set_session_name("owo-mux");
    assert_eq!(term.session_name(), "owo-mux");

    // Empty unfocused composer shows session-specific placeholder with NO `> ` prompt prefix.
    let mut scene_empty = RenderScene::new(
        800,
        600,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.mode,
    );
    let mut hits_empty = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
        &fun_theme,
        &mut scene_empty,
        &mut hits_empty,
    );
    assert!(
        scene_empty.texts.iter().any(|t| {
            t.id == "terminal_composer_text"
                && t.text == "Type command or multi-line prompt for owo-mux..."
                && t.color == fun_theme.tokens.muted
        }),
        "empty composer must render session-specific placeholder"
    );
    assert!(
        !scene_empty
            .texts
            .iter()
            .any(|t| t.id == "terminal_composer_prompt"),
        "composer must not render legacy '> ' prefix"
    );
    let base_comp_h = hits_empty
        .iter()
        .find(|r| r.id == "terminal_composer")
        .ok_or("missing base terminal_composer hit rect")?
        .height;

    // Submit on blank/whitespace is a no-op.
    term.composer_insert_char(' ');
    term.composer_insert_char('\t');
    assert_eq!(term.composer_submit(), None);
    assert!(term.composer_history().is_empty());
    term.take_composer_draft();

    // Multi-line editing with UTF-8 chars, cursor motion, Shift+Enter newline, backspace.
    for ch in "echo ✓".chars() {
        term.composer_insert_char(ch);
    }
    term.composer_backspace();
    assert_eq!(term.composer_draft(), "echo ");
    term.composer_insert_char('⌘');
    term.composer_move_left();
    term.composer_insert_char('a');
    assert_eq!(term.composer_draft(), "echo a⌘");
    term.composer_move_right();
    term.composer_newline();
    term.composer_insert_tab();
    term.push_composer_text("line2");
    assert_eq!(term.composer_draft(), "echo a⌘\n  line2");

    // Submit pushes into composer_history and clears draft + resets cursor.
    let submitted_1 = term.composer_submit();
    assert_eq!(submitted_1.as_deref(), Some("echo a⌘\n  line2"));
    assert_eq!(term.composer_draft(), "");
    assert_eq!(term.composer_cursor(), 0);
    assert_eq!(term.composer_history().len(), 1);

    term.push_composer_text("cargo test -p owo-mux");
    let submitted_2 = term.composer_submit();
    assert_eq!(submitted_2.as_deref(), Some("cargo test -p owo-mux"));
    assert_eq!(term.composer_history().len(), 2);

    // Up/Down history recall stashes and restores an active live draft.
    term.push_composer_text("live draft");
    assert!(term.composer_history_prev());
    assert_eq!(term.composer_draft(), "cargo test -p owo-mux");
    assert!(term.composer_history_prev());
    assert_eq!(term.composer_draft(), "echo a⌘\n  line2");
    assert!(!term.composer_history_prev()); // clamped at oldest
    assert!(term.composer_history_next());
    assert_eq!(term.composer_draft(), "cargo test -p owo-mux");
    assert!(term.composer_history_next());
    assert_eq!(term.composer_draft(), "live draft");
    assert!(!term.composer_history_next()); // back on live draft

    // /slash hints check
    term.take_composer_draft();
    term.push_composer_text("/st");
    assert_eq!(term.composer_slash_hints(), vec!["/status"]);
    term.take_composer_draft();
    term.push_composer_text("/");
    assert!(term.composer_slash_hints().len() >= 4);

    // Dynamic composer height growth: 3 lines > 2 lines, 4 lines > 3 lines, 5 lines == 4 lines cap.
    term.take_composer_draft();
    term.set_composer_focused(true);
    assert!(term.composer_focused());
    term.push_composer_text("l1\nl2\nl3");
    let mut scene_3 = RenderScene::new(
        800,
        600,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.mode,
    );
    let mut hits_3 = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
        &fun_theme,
        &mut scene_3,
        &mut hits_3,
    );
    let comp_h_3 = hits_3
        .iter()
        .find(|r| r.id == "terminal_composer")
        .ok_or("missing 3-line composer")?
        .height;
    assert!(comp_h_3 > base_comp_h, "3-line draft must grow composer");

    // Focused composer highlights inner textarea border with accent & draws caret.
    let ta_3 = scene_3
        .quads
        .iter()
        .find(|q| q.id == "terminal_composer_input")
        .ok_or("missing focused textarea")?;
    assert_eq!(ta_3.border_color, Some(fun_theme.tokens.accent));
    assert!(scene_3
        .quads
        .iter()
        .any(|q| q.id == "terminal_composer_caret" && q.color == fun_theme.tokens.accent));

    term.composer_newline();
    term.push_composer_text("l4");
    let mut scene_4 = RenderScene::new(
        800,
        600,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.mode,
    );
    let mut hits_4 = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
        &fun_theme,
        &mut scene_4,
        &mut hits_4,
    );
    let comp_h_4 = hits_4
        .iter()
        .find(|r| r.id == "terminal_composer")
        .ok_or("missing 4-line composer")?
        .height;
    assert!(comp_h_4 > comp_h_3, "4-line draft must grow composer");

    term.composer_newline();
    term.push_composer_text("l5");
    let mut scene_5_fun = RenderScene::new(
        800,
        600,
        1.0,
        fun_theme.tokens.bg,
        &fun_theme.skin,
        fun_theme.mode,
    );
    let mut hits_5_fun = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
        &fun_theme,
        &mut scene_5_fun,
        &mut hits_5_fun,
    );
    let comp_h_5 = hits_5_fun
        .iter()
        .find(|r| r.id == "terminal_composer")
        .ok_or("missing 5-line composer")?
        .height;
    assert_eq!(comp_h_5, comp_h_4, "composer height must cap at 4 lines");

    // §3.4 Strict Layout Invariance holds for multi-line expanded composer too!
    let mut scene_5_boring = RenderScene::new(
        800,
        600,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.mode,
    );
    let mut hits_5_boring = Vec::new();
    term.append_terminal_scene(
        0.0,
        0.0,
        800.0,
        600.0,
        &boring_theme,
        &mut scene_5_boring,
        &mut hits_5_boring,
    );
    assert_eq!(hits_5_boring, hits_5_fun);

    Ok(())
}

#[test]
fn append_terminal_scene_renders_ansi_grid_offline_banner_and_real_png() -> TestResult {
    let registry = PaletteRegistry::new();
    let fun_theme = registry.resolve(
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        true,
    );
    let boring_theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

    let mut term = PtyStreamTerminal::new("owo-mux", 80, 20)?;
    term.screen_mut().feed_bytes(
        b"\r\n\x1b[1;32mPASS\x1b[0m cargo test --workspace\r\n\x1b[38;2;255;120;40mTRUECOLOR\x1b[0m \x1b[48;5;24;37mBG256\x1b[0m \x1b[7mINVERSE\x1b[0m\r\n$ ",
    );
    term.push_composer_text("cargo test -p owo-mux");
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
        fun_theme.mode,
    );
    let mut hit_fun: Vec<LayoutRect> = Vec::new();
    term.append_terminal_scene(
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
    assert!(hit_fun.iter().any(|r| r.id == "terminal_composer"));
    assert!(hit_fun.iter().any(|r| r.id == "telemetry_bar"));
    assert!(hit_fun.iter().any(|r| r.id == "terminal_reconnect"));
    assert!(
        scene_fun
            .texts
            .iter()
            .any(|t| t.text.contains("LINK DISCONNECTED")),
        "offline banner must show disconnected warning"
    );
    assert!(
        scene_fun
            .texts
            .iter()
            .any(|t| t.text == "cargo test -p owo-mux"),
        "composer draft must render in SceneText"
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
        boring_theme.mode,
    );
    let mut hit_boring_offline = Vec::new();
    term.append_terminal_scene(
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
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

    let mut term = PtyStreamTerminal::new("empty-sess", 80, 20)?;
    *term.screen_mut() = Vt100Screen::new(80, 20)?;
    term.set_link_state(SessionLinkState::Connected);

    let mut scene = RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hit_rects = Vec::new();
    term.append_terminal_scene(10.0, 10.0, 780.0, 600.0, &theme, &mut scene, &mut hit_rects);

    assert!(
        scene
            .texts
            .iter()
            .any(|t| t.text == "$ waiting for owo-ptyd shell..." && t.color == theme.tokens.muted),
        "empty terminal buffer must render muted welcome line"
    );
    assert!(
        scene.texts.iter().any(|t| {
            t.text == "Type command or multi-line prompt for empty-sess..."
                && t.color == theme.tokens.muted
        }),
        "empty composer must render muted session placeholder"
    );
    assert!(
        !hit_rects.iter().any(|r| r.id == "terminal_reconnect"),
        "connected session without link_offline must not emit terminal_reconnect button"
    );

    // Scrolled up into history hides the live block cursor
    let mut screen_small = Vt100Screen::new(40, 3)?;
    screen_small.feed_bytes(b"a\r\nb\r\nc\r\nd\r\n");
    *term.screen_mut() = screen_small;
    term.scroll_lines(1);
    assert_eq!(term.scroll_offset(), 1);
    assert_eq!(term.visible_viewport_rows().len(), 3);

    let mut scrolled_scene =
        RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut scrolled_hits = Vec::new();
    term.append_terminal_scene(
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
    term.scroll_to_bottom();
    assert_eq!(term.scroll_offset(), 0);
    term.screen_mut().feed_bytes(b"\x1b[2J\x1b[H");
    let mut cleared_scene =
        RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut cleared_hits = Vec::new();
    term.append_terminal_scene(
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

    // Multi-line tab expansion in composer + scrollback byte bound
    term.push_composer_text("if true {\n\techo ok\n}");
    let mut tab_scene = RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut tab_hits = Vec::new();
    term.append_terminal_scene(
        10.0,
        10.0,
        780.0,
        600.0,
        &theme,
        &mut tab_scene,
        &mut tab_hits,
    );
    assert!(
        tab_scene.texts.iter().any(|t| t.text == "  echo ok"),
        "composer must expand Tab and preserve multi-line structure"
    );
    assert!(term.screen().scrollback_bytes() <= MAX_VIEWER_SCROLLBACK_BYTES);

    Ok(())
}

#[test]
fn vt100_alternate_screen_save_restore_scrollback_isolation_and_resize() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

    let mut term = PtyStreamTerminal::new_empty("alt-screen", 40, 3)?;
    term.screen_mut()
        .feed_bytes(b"sb-0\r\nsb-1\r\nmain-0\r\n\x1b[32mmain-1\x1b[0m\r\nmain-2");
    assert!(!term.screen().in_alternate_screen());
    let sb_before = term.screen().scrollback().len();
    assert_eq!(sb_before, 2);
    let main_lines_before = term.screen().visible_lines();
    let main_cursor_before = term.screen().cursor();
    assert_eq!(main_cursor_before, (2, 6));

    // Enter alternate screen (?1049h): grid clears, cursor homes, welcome line suppressed.
    term.screen_mut().feed_bytes(b"\x1b[?1049h");
    assert!(term.screen().in_alternate_screen());
    assert_eq!(term.screen().cursor(), (0, 0));
    assert_eq!(term.screen().line_text(0).as_deref(), Some(""));

    let mut empty_alt_scene =
        RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut empty_alt_hits = Vec::new();
    term.append_terminal_scene(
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

    // Nested ?1049h must be ignored (must not overwrite primary snapshot or wipe alt grid).
    term.screen_mut().feed_bytes(b"VIM_HEADER");
    term.screen_mut().feed_bytes(b"\x1b[?1049h");
    assert_eq!(term.screen().line_text(0).as_deref(), Some("VIM_HEADER"));

    // Heavy TUI line feeds inside alt screen must NEVER pollute primary scrollback.
    term.screen_mut()
        .feed_bytes(b"\r\ntui-1\r\ntui-2\r\ntui-3\r\ntui-4\r\ntui-5\r\n");
    assert_eq!(term.screen().scrollback().len(), sb_before);
    term.scroll_lines(5);
    assert_eq!(
        term.scroll_offset(),
        0,
        "scrollback navigation must be disabled while alternate screen is active"
    );

    // Resize while in alternate screen, then exit (?1049l): primary content + clamped cursor restore.
    let _ = term.resize(24, 4)?;
    term.screen_mut().feed_bytes(b"\x1b[?1049l");
    assert!(!term.screen().in_alternate_screen());
    assert_eq!(term.screen().scrollback().len(), sb_before);
    assert_eq!(term.screen().cursor(), main_cursor_before);
    assert_eq!(
        term.screen().line_text(0),
        main_lines_before.first().cloned()
    );
    assert_eq!(
        term.screen().line_text(1),
        main_lines_before.get(1).cloned()
    );
    assert_eq!(
        term.screen().line_text(2),
        main_lines_before.get(2).cloned()
    );
    assert_eq!(term.screen().line_text(3).as_deref(), Some(""));

    // Also verify ?1047h/l and ?47h/l enter/leave alt screen cleanly without polluting scrollback.
    for (enter, leave) in [
        (b"\x1b[?1047h".as_slice(), b"\x1b[?1047l".as_slice()),
        (b"\x1b[?47h".as_slice(), b"\x1b[?47l".as_slice()),
    ] {
        term.screen_mut().feed_bytes(enter);
        assert!(term.screen().in_alternate_screen());
        term.screen_mut()
            .feed_bytes(b"alt-a\r\nalt-b\r\nalt-c\r\nalt-d\r\nalt-e\r\n");
        assert_eq!(term.screen().scrollback().len(), sb_before);
        term.screen_mut().feed_bytes(leave);
        assert!(!term.screen().in_alternate_screen());
        assert_eq!(
            term.screen().line_text(0),
            main_lines_before.first().cloned()
        );
    }

    Ok(())
}

#[test]
fn vt100_cursor_visibility_dec_25_suppresses_and_restores_cursor_quad() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

    let mut term = PtyStreamTerminal::new("cursor-vis", 80, 20)?;
    assert!(term.screen().cursor_visible());

    let has_cursor = |t: &PtyStreamTerminal| {
        let mut scene = RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
        let mut hits = Vec::new();
        t.append_terminal_scene(10.0, 10.0, 780.0, 600.0, &theme, &mut scene, &mut hits);
        scene.quads.iter().any(|q| q.id == "terminal_cursor")
    };

    assert!(has_cursor(&term), "default cursor must render");

    term.screen_mut().feed_bytes(b"\x1b[?25l");
    assert!(!term.screen().cursor_visible());
    assert!(
        !has_cursor(&term),
        "CSI ?25l must suppress terminal_cursor quad"
    );

    // Compound DEC sequence re-enables cursor and bracketed paste together.
    term.screen_mut().feed_bytes(b"\x1b[?25;2004h");
    assert!(term.screen().cursor_visible());
    assert!(term.bracketed_paste());
    assert!(
        has_cursor(&term),
        "CSI ?25h must restore terminal_cursor quad"
    );

    Ok(())
}

#[test]
fn vt100_bracketed_paste_mode_and_injection_stripping() -> TestResult {
    assert_eq!(format_pty_paste("hello", false), b"hello");
    assert_eq!(
        format_pty_paste("a\x1b[201~bad\x1b[200~b\x1b[2\x1b[201~01~c", true),
        b"\x1b[200~abadbc\x1b[201~"
    );

    let (client, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    let mut term = PtyStreamTerminal::new_empty("paste-test", 80, 20)?;
    term.attach_stream(client)?;
    assert!(!term.bracketed_paste());

    // Raw paste when ?2004 is off.
    let _ = term.send_paste("echo ok\n")?;
    let mut buf = [0u8; 256];
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"echo ok\n");

    // Enable ?2004h and paste payload with embedded breakout sequence.
    term.screen_mut().feed_bytes(b"\x1b[?2004h");
    assert!(term.bracketed_paste());
    let _ = term.send_paste("line1\x1b[201~evil\nline2")?;
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"\x1b[200~line1evil\nline2\x1b[201~");

    // Disable ?2004l and confirm paste reverts to raw bytes.
    term.screen_mut().feed_bytes(b"\x1b[?2004l");
    assert!(!term.bracketed_paste());
    let _ = term.send_paste("plain")?;
    let n = peer.read(&mut buf)?;
    assert_eq!(&buf[..n], b"plain");

    Ok(())
}
