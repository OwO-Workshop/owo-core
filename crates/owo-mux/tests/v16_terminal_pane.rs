//! Integration & pixel-rasterization tests for Variant #16 Center Terminal (`terminal_pane.rs`),
//! verifying ANSI 16/256/24-bit truecolor SGR, scrollback viewport navigation, empty-state
//! welcome text, offline link banner + Reconnect hit target, composer draft/placeholder,
//! Pillar 6 telemetry omission + thresholds, and real `0xProto` CoreText PNG rendering
//! (`OwO-Workshop/owo-core-v2#63`).

use owo_ctl::LayoutRect;
use owo_mux::DisplayMode;
use owo_mux::headless::encode_rgba_png;
use owo_mux::left_rail::SessionLinkState;
use owo_mux::palette::{DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME, PaletteRegistry};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{ColorRgba, MuxRenderTarget, RenderScene, RenderedFrame};
use owo_mux::terminal_pane::{
    MAX_VIEWER_SCROLLBACK_BYTES, PtyStreamTerminal, TelemetryStripData, TerminalColor, Vt100Screen,
};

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
    assert!(!r1[1].bold, "unsupported 38;3;1m must not execute trailing 1 as bold");
    assert_eq!(r1[2].ch, 'C');
    assert_eq!(r1[2].fg, Some(TerminalColor::Rgb(255, 10, 20)));
    assert_eq!(r1[3].ch, 'K');
    assert_eq!(r1[3].fg, Some(TerminalColor::Rgb(255, 10, 20)));

    // Cursor over a non-space character yields readable contrast fg without bg quad hiding cursor
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );
    let mut term = PtyStreamTerminal::new("cur-char", 4, 4)?;
    *term.screen_mut() = Vt100Screen::new(4, 4)?;
    // Pending-wrap at end of 4-col row ("abcd" leaves cursor_col == 4) must clamp to col 3
    term.screen_mut().feed_bytes(b"abcd");
    let mut wrap_scene = RenderScene::new(400, 300, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut wrap_hits = Vec::new();
    term.append_terminal_scene(0.0, 0.0, 400.0, 300.0, &theme, &mut wrap_scene, &mut wrap_hits);
    let wrap_cursor = wrap_scene
        .quads
        .iter()
        .find(|q| q.id == "terminal_cursor")
        .ok_or("missing pending-wrap cursor")?;
    assert!(
        (wrap_cursor.x - (10.0 + 12.0 + 3.0 * 8.06)).abs() < 0.01,
        "pending-wrap cursor must clamp to col 3, got x={}",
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
    // Live bottom (cursor on blank row 3 after trailing \r\n): rows are line-08, line-09, line-10, ""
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
fn append_terminal_scene_renders_ansi_grid_composer_telemetry_and_omits_missing() -> TestResult {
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

    let mut term = PtyStreamTerminal::new("sess-v16", 80, 20)?;
    // Feed rich ANSI output (green PASS, truecolor RGB tag, inverse highlight)
    term.screen_mut().feed_bytes(
        b"\r\n\x1b[1;32mPASS\x1b[0m cargo test --workspace\r\n\x1b[38;2;255;120;40mTRUECOLOR\x1b[0m \x1b[48;5;24;37mBG256\x1b[0m \x1b[7mINVERSE\x1b[0m\r\n$ ",
    );
    term.push_composer_text("cargo test -p owo-mux");

    // 1. Missing CTX/5H/7D silently omitted (Pillar 6)
    term.set_telemetry(TelemetryStripData {
        ctx_pct: None,
        five_h_pct: None,
        seven_d_pct: None,
        cpu_pct: 12,
        ram_pct: 76,
        ssd_pct: 94,
        link_offline: false,
    });

    let mut scene_omitted = RenderScene::new(
        800,
        620,
        1.0,
        boring_theme.tokens.bg,
        &boring_theme.skin,
        boring_theme.mode,
    );
    let mut hit_omitted: Vec<LayoutRect> = Vec::new();
    term.append_terminal_scene(
        10.0,
        10.0,
        780.0,
        600.0,
        &boring_theme,
        &mut scene_omitted,
        &mut hit_omitted,
    );

    let tele_texts: Vec<&str> = scene_omitted
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(tele_texts, vec!["CPU 12%", "RAM 76%", "SSD 94%"]);
    assert!(
        !scene_omitted
            .texts
            .iter()
            .any(|t| t.text.contains("CTX") || t.text.contains("5H") || t.text.contains("7D")),
        "missing CTX/5H/7D must be silently omitted"
    );

    // Threshold fill colors: CPU 12% -> ok, RAM 76% -> warn, SSD 94% -> err
    let find_fill_color = |id: &str| -> Option<ColorRgba> {
        scene_omitted
            .quads
            .iter()
            .find(|q| q.id == id)
            .map(|q| q.color)
    };
    assert_eq!(find_fill_color("telemetry_fill_cpu"), Some(boring_theme.tokens.ok));
    assert_eq!(
        find_fill_color("telemetry_fill_ram"),
        Some(boring_theme.tokens.warn)
    );
    assert_eq!(
        find_fill_color("telemetry_fill_ssd"),
        Some(boring_theme.tokens.err)
    );

    // Hit rects include terminal_viewport, terminal_composer, telemetry_bar
    assert!(hit_omitted.iter().any(|r| r.id == "terminal_viewport"));
    assert!(hit_omitted.iter().any(|r| r.id == "terminal_composer"));
    assert!(hit_omitted.iter().any(|r| r.id == "telemetry_bar"));
    // Boring frame uses 1px border and zero offset shadow
    let boring_frame = scene_omitted
        .quads
        .iter()
        .find(|q| q.id == "terminal_viewport")
        .ok_or("missing boring terminal_viewport quad")?;
    assert_eq!(boring_frame.border_width, 1.0);
    assert_eq!(boring_frame.shadow_alpha, 0);

    // 2. Full telemetry + offline link banner + Fun 2px/4x4 shadow chrome + real PNG rasterization
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(34),
        five_h_pct: Some(42),
        seven_d_pct: Some(28),
        cpu_pct: 12,
        ram_pct: 76,
        ssd_pct: 94,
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

    let fun_frame = scene_fun
        .quads
        .iter()
        .find(|q| q.id == "terminal_viewport")
        .ok_or("missing fun terminal_viewport quad")?;
    assert_eq!(fun_frame.border_width, 2.0);
    assert_eq!((fun_frame.shadow_dx, fun_frame.shadow_dy), (4.0, 4.0));
    assert!(fun_frame.shadow_alpha > 0);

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

    let fun_tele_texts: Vec<&str> = scene_fun
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        fun_tele_texts,
        vec!["CTX 34%", "5H 42%", "7D 28%", "CPU 12%", "RAM 76%", "SSD 94%"]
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

    // Truecolor RGB(255, 120, 40) text glyphs + accent cursor must appear in rendered pixels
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
    // Non-background glyph pixels must exist inside the terminal viewport area
    let term_glyph_px = count_non_bg_pixels(
        &rendered_fun,
        60,
        120,
        1200,
        500,
        fun_theme.tokens.term_bg,
    );
    assert!(
        term_glyph_px > 400,
        "expected crisp 0xProto terminal glyph pixels, got {term_glyph_px}"
    );

    // §3.4 Strict Layout Invariance: Boring and Fun hit_rects must be bit-identical even when offline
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
    assert!(hit_fun.iter().any(|r| r.id == "terminal_pane"));

    // Verify Boring + Fun PNG encoding in memory (zero orphaned temp files)
    let mut target_boring = SceneRasterTarget::new()?;
    let rendered_boring = target_boring.render_frame(&scene_omitted)?;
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
fn empty_terminal_shows_welcome_line_and_empty_composer_shows_placeholder() -> TestResult {
    let registry = PaletteRegistry::new();
    let theme = registry.resolve(
        DisplayMode::Boring,
        DEFAULT_BORING_PALETTE,
        DEFAULT_FUN_BIOME,
        false,
    );

    let mut term = PtyStreamTerminal::new("empty-sess", 80, 20)?;
    // Simulate post-attach blank VT100 grid before first shell prompt bytes arrive
    *term.screen_mut() = Vt100Screen::new(80, 20)?;
    term.set_link_state(SessionLinkState::Connected);

    let mut scene = RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut hit_rects = Vec::new();
    term.append_terminal_scene(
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
        scene.texts.iter().any(|t| {
            t.text == "Type command or message · Enter to send · Tab to indent"
                && t.color == theme.tokens.muted
        }),
        "empty composer must render muted placeholder"
    );
    assert!(
        !hit_rects.iter().any(|r| r.id == "terminal_reconnect"),
        "connected session without link_offline must not emit terminal_reconnect button"
    );

    // Scrolled up into history hides the live block cursor (via PtyStreamTerminal wrappers)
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

    // Over-100% telemetry clamps to 100%, composer expands Tab and multi-line drafts,
    // and scrollback respects MAX_VIEWER_SCROLLBACK_BYTES (4 MiB).
    term.push_composer_text("if true {\n\techo ok\n}");
    term.set_telemetry(TelemetryStripData {
        ctx_pct: Some(150),
        five_h_pct: None,
        seven_d_pct: None,
        cpu_pct: 250,
        ram_pct: 10,
        ssd_pct: 20,
        link_offline: false,
    });
    assert_eq!(term.telemetry().cpu_pct, 250);
    let mut clamped_scene =
        RenderScene::new(800, 620, 1.0, theme.tokens.bg, &theme.skin, theme.mode);
    let mut clamped_hits = Vec::new();
    term.append_terminal_scene(
        10.0,
        10.0,
        780.0,
        600.0,
        &theme,
        &mut clamped_scene,
        &mut clamped_hits,
    );
    assert!(
        clamped_scene
            .texts
            .iter()
            .any(|t| t.text == "CTX 100%")
            && clamped_scene.texts.iter().any(|t| t.text == "CPU 100%")
    );
    assert!(
        clamped_scene
            .texts
            .iter()
            .any(|t| t.text == "  echo ok"),
        "composer must expand Tab and preserve multi-line structure"
    );
    assert!(term.screen().scrollback_bytes() <= MAX_VIEWER_SCROLLBACK_BYTES);

    Ok(())
}
