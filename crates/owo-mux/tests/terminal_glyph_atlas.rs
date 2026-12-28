//! Per-glyph cell-aligned terminal text rendering tests for `MetalSceneRenderer` and
//! CPU `SceneRasterTarget` (issue #312).

#![cfg(target_os = "macos")]

use owo_mux::ChromeStyle;
use owo_mux::metal_renderer::MetalSceneRenderer;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    CellGridSpan, CellGridStyle, ColorRgba, GlyphFallback, MuxRenderTarget, Rect, RenderScene,
    RenderedFrame, SceneText, TextAlign, UnderlineStyle, Z_PANEL, classify_glyph_fallback,
    iter_cell_grid_clusters, terminal_cell_width,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CELL_ADVANCE: f32 = 8.06;
const FONT_SIZE: f64 = 13.0;
const ROW_H: f64 = 20.0;

fn count_non_bg_pixels(
    frame: &RenderedFrame,
    bg: ColorRgba,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> usize {
    let mut count = 0usize;
    let max_x = x1.min(frame.width);
    let max_y = y1.min(frame.height);
    for y in y0..max_y {
        for x in x0..max_x {
            if let Some(px) = frame.pixel_at(x, y) {
                if px.r.abs_diff(bg.r) > 4 || px.g.abs_diff(bg.g) > 4 || px.b.abs_diff(bg.b) > 4 {
                    count += 1;
                }
            }
        }
    }
    count
}

fn peak_channel_delta(
    frame: &RenderedFrame,
    bg: ColorRgba,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> u8 {
    let mut peak = 0u8;
    let max_x = x1.min(frame.width);
    let max_y = y1.min(frame.height);
    for y in y0..max_y {
        for x in x0..max_x {
            if let Some(px) = frame.pixel_at(x, y) {
                let d =
                    px.r.abs_diff(bg.r)
                        .max(px.g.abs_diff(bg.g))
                        .max(px.b.abs_diff(bg.b));
                if d > peak {
                    peak = d;
                }
            }
        }
    }
    peak
}

fn extract_region(frame: &RenderedFrame, x0: u32, y0: u32, x1: u32, y1: u32) -> Vec<u8> {
    let max_x = x1.min(frame.width);
    let max_y = y1.min(frame.height);
    let mut out = Vec::with_capacity(((max_x - x0) * (max_y - y0) * 4) as usize);
    for y in y0..max_y {
        for x in x0..max_x {
            if let Some(px) = frame.pixel_at(x, y) {
                out.extend_from_slice(&[px.r, px.g, px.b, px.a]);
            }
        }
    }
    out
}

fn mean_abs_channel_diff(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    if a.is_empty() {
        return 0.0;
    }
    let total: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    (total as f64) / (a.len() as f64)
}

#[test]
fn cell_grid_cluster_widths_align_fallback_wide_and_combining_chars() {
    assert_eq!(terminal_cell_width('A'), 1);
    assert_eq!(terminal_cell_width('⠋'), 1);
    assert_eq!(terminal_cell_width('❯'), 1);
    assert_eq!(terminal_cell_width('⏺'), 1);
    assert_eq!(terminal_cell_width('●'), 1);
    assert_eq!(terminal_cell_width('─'), 1);
    assert_eq!(terminal_cell_width('中'), 2);
    assert_eq!(terminal_cell_width('\u{0301}'), 0);

    let fallback: Vec<_> = iter_cell_grid_clusters("⠋ ❯ ⏺ ● ABC").collect();
    assert_eq!(fallback.len(), 11);
    assert_eq!(fallback[8].grapheme, "A");
    assert_eq!(fallback[8].col, 8);
    assert_eq!(fallback[10].grapheme, "C");
    assert_eq!(fallback[10].col, 10);

    let wide: Vec<_> = iter_cell_grid_clusters("中文e\u{0301}X").collect();
    assert_eq!(wide.len(), 4);
    assert_eq!((wide[0].col, wide[0].width, wide[0].grapheme), (0, 2, "中"));
    assert_eq!((wide[1].col, wide[1].width, wide[1].grapheme), (2, 2, "文"));
    assert_eq!(
        (wide[2].col, wide[2].width, wide[2].grapheme),
        (4, 1, "e\u{0301}")
    );
    assert_eq!((wide[3].col, wide[3].width, wide[3].grapheme), (5, 1, "X"));

    // Control characters must be ignored without attaching to the preceding cluster.
    let ctrl: Vec<_> = iter_cell_grid_clusters("a\nb\0c").collect();
    assert_eq!(ctrl.len(), 3);
    assert_eq!((ctrl[0].col, ctrl[0].grapheme), (0, "a"));
    assert_eq!((ctrl[1].col, ctrl[1].grapheme), (1, "b"));
    assert_eq!((ctrl[2].col, ctrl[2].grapheme), (2, "c"));
}

#[test]
fn two_hundred_column_line_at_2x_renders_past_2048px_without_truncation() -> TestResult {
    let bg = ColorRgba::rgb(12, 14, 20);
    let fg = ColorRgba::rgb(240, 244, 250);
    let scale = 2.0;
    // 200 cols * 8.06pt = 1612pt logical -> 3224px physical (well beyond 2048px atlas width).
    let logical_w = 1_700;
    let logical_h = 48;
    let line: String = (0..200)
        .map(|i| if i % 10 == 9 { 'M' } else { 'H' })
        .collect();

    let mut scene = RenderScene::new(
        logical_w,
        logical_h,
        scale,
        bg,
        "clean-studio",
        ChromeStyle::Minimal,
    );
    scene.push_text(
        SceneText::cell_grid(
            "wide_200col",
            Rect::new(10.0, 10.0, 1_660.0, ROW_H),
            line,
            FONT_SIZE,
            false,
            fg,
            CellGridStyle::new(CELL_ADVANCE),
        )
        .with_z_layer(Z_PANEL),
    );

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    assert_eq!((gpu_frame.width, gpu_frame.height), (3_400, 96));
    assert_eq!((cpu_frame.width, cpu_frame.height), (3_400, 96));

    // Verify rendered glyph pixels at early (col 0), past 2048px (col 150), and end (col 199).
    let cell_px = f64::from(CELL_ADVANCE) * scale;
    for col in [0usize, 128, 150, 180, 199] {
        let cx0 = (10.0 * scale + (col as f64) * cell_px).floor() as u32;
        let cx1 = (10.0 * scale + ((col + 1) as f64) * cell_px).ceil() as u32;
        if col >= 128 {
            assert!(
                cx0 > 2_048,
                "column {col} must sit strictly past the old 2048px ceiling (got x={cx0})"
            );
        }
        let gpu_px = count_non_bg_pixels(&gpu_frame, bg, cx0, 20, cx1, 60);
        let cpu_px = count_non_bg_pixels(&cpu_frame, bg, cx0, 20, cx1, 60);
        assert!(
            gpu_px > 20,
            "Metal truncated column {col} at x={cx0}..{cx1} (only {gpu_px} ink pixels)"
        );
        assert!(
            cpu_px > 20,
            "CPU truncated column {col} at x={cx0}..{cx1} (only {cpu_px} ink pixels)"
        );
    }

    // Only 2 distinct glyphs ('H' and 'M') should occupy the Metal glyph atlas.
    let stats = gpu.stats();
    assert_eq!(stats.text_atlas_resets, 0);
    assert_eq!(
        stats.text_atlas_entries, 2,
        "200-char line with 2 unique glyphs must cache 2 per-glyph tiles, got {}",
        stats.text_atlas_entries
    );

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad < 2.0,
        "200-col Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

#[test]
fn fallback_unicode_glyphs_never_drift_trailing_ascii_off_cell_grid() -> TestResult {
    let bg = ColorRgba::rgb(16, 18, 24);
    let fg = ColorRgba::rgb(235, 240, 245);
    let scale = 2.0;
    let origin_x = 12.0;

    // Row 0: 10 spaces followed by "ABCDE" starting at col 10.
    // Row 1: mixed fallback Unicode symbols (Braille spinner, arrow, status dots, box char)
    // occupying cols 0..10 followed by "ABCDE" starting at col 10.
    // Row 2: 2 wide CJK glyphs + 6 spaces occupying cols 0..10 followed by "ABCDE" at col 10.
    let mut scene = RenderScene::new(360, 110, scale, bg, "clean-studio", ChromeStyle::Minimal);
    let style = CellGridStyle::new(CELL_ADVANCE);
    let rows = [
        ("ref_row", 10.0, "          ABCDE"),
        ("fallback_row", 40.0, "⠋ ❯ ⏺ ● ─ ABCDE"),
        ("wide_row", 70.0, "中文      ABCDE"),
    ];
    for (id, y, text) in rows {
        scene.push_text(SceneText::cell_grid(
            id,
            Rect::new(origin_x, y, 320.0, ROW_H),
            text,
            FONT_SIZE,
            false,
            fg,
            style,
        ));
    }

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let cell_px = f64::from(CELL_ADVANCE) * scale;
    let ascii_x0 = (origin_x * scale + 10.0 * cell_px).floor() as u32;
    let ascii_x1 = (origin_x * scale + 15.0 * cell_px).ceil() as u32;

    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        // Fallback symbols in cols 0..9 on row 1 must actually render visible pixels.
        let fallback_ink =
            count_non_bg_pixels(frame, bg, (origin_x * scale) as u32, 80, ascii_x0, 120);
        assert!(
            fallback_ink > 40,
            "{label}: fallback Unicode symbols must render visibly (got {fallback_ink} px)"
        );

        let ref_ascii = extract_region(frame, ascii_x0, 20, ascii_x1, 60);
        let fallback_ascii = extract_region(frame, ascii_x0, 80, ascii_x1, 120);
        let wide_ascii = extract_region(frame, ascii_x0, 140, ascii_x1, 180);

        assert!(
            count_non_bg_pixels(frame, bg, ascii_x0, 20, ascii_x1, 60) > 40,
            "{label}: reference ASCII region must contain glyph ink"
        );
        assert_eq!(
            ref_ascii, fallback_ascii,
            "{label}: fallback Unicode glyphs shifted trailing ASCII off exact col*cell_advance grid"
        );
        assert_eq!(
            ref_ascii, wide_ascii,
            "{label}: wide CJK glyphs shifted trailing ASCII off exact col*cell_advance grid"
        );
    }

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad < 2.0,
        "fallback alignment scene Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

#[test]
fn streaming_500_mutated_lines_reuses_per_glyph_atlas_with_zero_resets() -> TestResult {
    let bg = ColorRgba::rgb(14, 16, 22);
    let fg = ColorRgba::rgb(228, 234, 242);
    let spinners = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let style = CellGridStyle::new(CELL_ADVANCE);

    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;

    for frame_idx in 0..500usize {
        let spinner = spinners[frame_idx % spinners.len()];
        let token_len = (frame_idx % 80) + 1;
        let payload: String = (0..token_len)
            .map(|k| char::from(b'a' + ((frame_idx + k) % 26) as u8))
            .collect();
        let line = format!("{spinner} ❯ token #{frame_idx:03}: {payload} [ok]");

        let mut scene = RenderScene::new(900, 36, 2.0, bg, "clean-studio", ChromeStyle::Minimal);
        scene.push_text(SceneText::cell_grid(
            "stream_row",
            Rect::new(8.0, 8.0, 880.0, ROW_H),
            line,
            FONT_SIZE,
            false,
            fg,
            style,
        ));

        let _timings = gpu.render_to_offscreen_texture_no_readback(&scene)?;
        if frame_idx < 100 || frame_idx == 499 {
            let _frame = cpu.render_frame(&scene)?;
        }
    }

    let gpu_stats = gpu.stats();
    assert_eq!(
        gpu_stats.text_atlas_resets, 0,
        "streaming 500 mutated lines must never trigger atlas resets / GPU drain stalls"
    );
    assert!(
        gpu_stats.text_atlas_entries > 30 && gpu_stats.text_atlas_entries < 120,
        "per-glyph atlas should hold only unique glyphs (~55), not 500 full lines; got {}",
        gpu_stats.text_atlas_entries
    );

    let cpu_stats = cpu.cache_stats();
    assert!(
        cpu_stats.text_entries > 30 && cpu_stats.text_entries < 120,
        "CPU per-glyph cache should hold only unique glyphs (~55); got {}",
        cpu_stats.text_entries
    );
    Ok(())
}

#[test]
fn dim_underline_strikethrough_and_italic_render_visibly_with_metal_cpu_parity() -> TestResult {
    let bg = ColorRgba::rgb(12, 14, 20);
    let fg = ColorRgba::rgb(240, 240, 240);
    let scale = 2.0;

    let mut scene = RenderScene::new(320, 200, scale, bg, "clean-studio", ChromeStyle::Minimal);
    let base = CellGridStyle::new(CELL_ADVANCE);

    // Row 0 (y=10..30): normal upright "HELLO"
    scene.push_text(SceneText::cell_grid(
        "normal",
        Rect::new(16.0, 10.0, 280.0, ROW_H),
        "HELLO",
        FONT_SIZE,
        false,
        fg,
        base,
    ));
    // Row 1 (y=40..60): SGR 2 dim "HELLO"
    scene.push_text(SceneText::cell_grid(
        "dim",
        Rect::new(16.0, 40.0, 280.0, ROW_H),
        "HELLO",
        FONT_SIZE,
        false,
        fg,
        base.with_dim(true),
    ));
    // Row 2 (y=70..90): SGR 4 underline on spaces ("     ") so stroke is isolated cleanly
    scene.push_text(SceneText::cell_grid(
        "underline_spaces",
        Rect::new(16.0, 70.0, 280.0, ROW_H),
        "     ",
        FONT_SIZE,
        false,
        fg,
        base.with_underline(true),
    ));
    // Row 3 (y=100..120): SGR 9 strikethrough on spaces ("     ") so stroke is isolated cleanly
    scene.push_text(SceneText::cell_grid(
        "strike_spaces",
        Rect::new(16.0, 100.0, 280.0, ROW_H),
        "     ",
        FONT_SIZE,
        false,
        fg,
        base.with_strikethrough(true),
    ));
    // Row 4 (y=130..150): SGR 3 italic "HELLO"
    scene.push_text(SceneText::cell_grid(
        "italic",
        Rect::new(16.0, 130.0, 280.0, ROW_H),
        "HELLO",
        FONT_SIZE,
        false,
        fg,
        base.with_italic(true),
    ));
    // Row 5 (y=160..180): bold + italic + underline + strikethrough "HELLO"
    scene.push_text(SceneText::cell_grid(
        "bold_italic_deco",
        Rect::new(16.0, 160.0, 280.0, ROW_H),
        "HELLO",
        FONT_SIZE,
        true,
        fg,
        base.with_italic(true)
            .with_underline(true)
            .with_strikethrough(true),
    ));

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let x0 = 32;
    let x1 = 120;

    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        let normal_peak = peak_channel_delta(frame, bg, x0, 20, x1, 60);
        let dim_peak = peak_channel_delta(frame, bg, x0, 80, x1, 120);
        assert!(
            normal_peak > 180,
            "{label}: normal text peak delta too low ({normal_peak})"
        );
        assert!(
            dim_peak > 60 && dim_peak + 40 < normal_peak,
            "{label}: dim text must render visibly fainter than normal (dim={dim_peak}, normal={normal_peak})"
        );

        let underline_px = count_non_bg_pixels(frame, bg, x0, 140, x1, 180);
        assert!(
            underline_px >= 100,
            "{label}: underline stroke must render visibly across 5 cols @ 2x (got {underline_px} px)"
        );

        let strike_px = count_non_bg_pixels(frame, bg, x0, 200, x1, 240);
        assert!(
            strike_px >= 100,
            "{label}: strikethrough stroke must render visibly across 5 cols @ 2x (got {strike_px} px)"
        );

        // Verify underline sits strictly below strikethrough relative to their respective row tops.
        let mut underline_y_sum = 0u64;
        let mut underline_n = 0u64;
        for dy in 0..40u32 {
            for x in x0..x1 {
                if let Some(px) = frame.pixel_at(x, 140 + dy) {
                    if px.r.abs_diff(bg.r) > 40 {
                        underline_y_sum += u64::from(dy);
                        underline_n += 1;
                    }
                }
            }
        }
        let mut strike_y_sum = 0u64;
        let mut strike_n = 0u64;
        for dy in 0..40u32 {
            for x in x0..x1 {
                if let Some(px) = frame.pixel_at(x, 200 + dy) {
                    if px.r.abs_diff(bg.r) > 40 {
                        strike_y_sum += u64::from(dy);
                        strike_n += 1;
                    }
                }
            }
        }
        assert!(underline_n > 0 && strike_n > 0);
        let underline_avg_dy = (underline_y_sum as f64) / (underline_n as f64);
        let strike_avg_dy = (strike_y_sum as f64) / (strike_n as f64);
        assert!(
            underline_avg_dy > strike_avg_dy + 6.0,
            "{label}: underline (dy={underline_avg_dy:.1}) must sit well below strikethrough (dy={strike_avg_dy:.1})"
        );

        // Italic row must render visibly and differ from upright normal row.
        let normal_reg = extract_region(frame, x0, 20, x1, 60);
        let italic_reg = extract_region(frame, x0, 260, x1, 300);
        assert!(
            count_non_bg_pixels(frame, bg, x0, 260, x1, 300) > 60,
            "{label}: italic text must render visible pixels"
        );
        assert_ne!(
            normal_reg, italic_reg,
            "{label}: italic text must visually differ from upright text"
        );

        // Bold+italic+decorations row must render visibly and differ from plain italic.
        let bold_italic_reg = extract_region(frame, x0, 320, x1, 360);
        assert_ne!(
            italic_reg, bold_italic_reg,
            "{label}: bold+italic+decorations must differ from plain italic"
        );
    }

    // Tight pixel parity across all 6 styled rows between Metal GPU and CPU rasterizer.
    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad < 2.0,
        "styled cell-grid Metal vs CPU parity drifted: MAD={mad:.3}"
    );

    // Ensure SceneText::with_cell_advance preserves TextAlign::CellGrid contract cleanly.
    let built = SceneText::new(
        "builder_check",
        Rect::new(0.0, 0.0, 80.0, ROW_H),
        "ok",
        FONT_SIZE,
        false,
        fg,
        TextAlign::Left,
    )
    .with_cell_advance(CELL_ADVANCE);
    assert_eq!(
        built.cell_grid_style(),
        Some(CellGridStyle::new(CELL_ADVANCE))
    );

    Ok(())
}

#[test]
fn cell_grid_handles_invalid_advance_combining_clusters_and_clipping() -> TestResult {
    let bg = ColorRgba::rgb(10, 12, 18);
    let fg = ColorRgba::rgb(230, 236, 244);
    let scale = 2.0;
    let mut scene = RenderScene::new(220, 90, scale, bg, "clean-studio", ChromeStyle::Minimal);

    // Invalid cell_advance values must be ignored cleanly without error or stray pixels.
    for (idx, bad_adv) in [0.0_f32, -8.0, f32::NAN, f32::INFINITY]
        .into_iter()
        .enumerate()
    {
        scene.push_text(SceneText::cell_grid(
            format!("bad_{idx}"),
            Rect::new(10.0, 6.0, 100.0, ROW_H),
            "SHOULD_NOT_DRAW",
            FONT_SIZE,
            false,
            fg,
            CellGridStyle::new(bad_adv)
                .with_underline(true)
                .with_strikethrough(true),
        ));
    }

    // Combining mark row vs space-padded reference row: 'X' at col 1 must match bit-for-bit.
    let style = CellGridStyle::new(CELL_ADVANCE);
    scene.push_text(SceneText::cell_grid(
        "comb_ref",
        Rect::new(10.0, 30.0, 100.0, ROW_H),
        " X",
        FONT_SIZE,
        false,
        fg,
        style,
    ));
    scene.push_text(SceneText::cell_grid(
        "comb_row",
        Rect::new(10.0, 56.0, 100.0, ROW_H),
        "e\u{0301}X",
        FONT_SIZE,
        false,
        fg,
        style,
    ));

    // Narrow 24pt clip box at x=120..144: long underlined text must never spill right of x=144 (288px).
    scene.push_text(SceneText::cell_grid(
        "clipped_grid",
        Rect::new(120.0, 30.0, 24.0, ROW_H),
        "WWWWWWWWWWWW",
        FONT_SIZE,
        false,
        fg,
        style.with_underline(true).with_strikethrough(true),
    ));

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let cell_px = f64::from(CELL_ADVANCE) * scale;
    let col1_x0 = (10.0 * scale + cell_px).floor() as u32;
    let col1_x1 = (10.0 * scale + 2.0 * cell_px).ceil() as u32;

    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        assert_eq!(
            count_non_bg_pixels(frame, bg, 20, 12, 220, 52),
            0,
            "{label}: invalid cell_advance must render zero pixels"
        );
        let ref_x = extract_region(frame, col1_x0, 60, col1_x1, 100);
        let comb_x = extract_region(frame, col1_x0, 112, col1_x1, 152);
        assert!(count_non_bg_pixels(frame, bg, col1_x0, 60, col1_x1, 100) > 20);
        assert_eq!(
            ref_x, comb_x,
            "{label}: combining cluster shifted col-1 glyph off exact cell grid"
        );
        assert_eq!(
            count_non_bg_pixels(frame, bg, 290, 50, 430, 110),
            0,
            "{label}: clipped cell-grid run spilled past clip right edge"
        );
    }

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad < 2.0,
        "edge-case Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

fn count_chromatic_pixels(
    frame: &RenderedFrame,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    min_chroma: u8,
) -> usize {
    let mut count = 0usize;
    let max_x = x1.min(frame.width);
    let max_y = y1.min(frame.height);
    for y in y0..max_y {
        for x in x0..max_x {
            if let Some(px) = frame.pixel_at(x, y) {
                let hi = px.r.max(px.g).max(px.b);
                let lo = px.r.min(px.g).min(px.b);
                if hi.saturating_sub(lo) >= min_chroma {
                    count += 1;
                }
            }
        }
    }
    count
}

#[test]
fn color_emoji_renders_chromatic_rgb_not_monochrome_with_metal_cpu_parity() -> TestResult {
    let bg = ColorRgba::rgb(16, 18, 24);
    let fg = ColorRgba::rgb(255, 255, 255);
    let scale = 2.0;
    let mut scene = RenderScene::new(360, 120, scale, bg, "clean-studio", ChromeStyle::Minimal);
    let base = CellGridStyle::new(CELL_ADVANCE);

    // Row 0 (y=12..32): normal color emoji with pure-white fg (must remain colorful, not white).
    scene.push_text(SceneText::cell_grid(
        "emoji_normal",
        Rect::new(16.0, 12.0, 320.0, ROW_H),
        "🔥 🚀 🦀 🎉",
        FONT_SIZE,
        false,
        fg,
        base,
    ));
    // Row 1 (y=48..68): dim color emoji (must be fainter than row 0, still chromatic).
    scene.push_text(SceneText::cell_grid(
        "emoji_dim",
        Rect::new(16.0, 48.0, 320.0, ROW_H),
        "🔥 🚀 🦀 🎉",
        FONT_SIZE,
        false,
        fg,
        base.with_dim(true),
    ));
    // Row 2 (y=84..104): non-CellGrid translucent UI text mixing ASCII + color emoji + PUA.
    scene.push_text(SceneText::new(
        "emoji_ui",
        Rect::new(16.0, 84.0, 320.0, ROW_H),
        "Status 🔥 OK 🚀 \u{E999}",
        FONT_SIZE,
        false,
        ColorRgba::rgba(255, 255, 255, 160),
        TextAlign::Left,
    ));

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        let normal_chroma = count_chromatic_pixels(frame, 20, 18, 420, 72, 40);
        assert!(
            normal_chroma > 150,
            "{label}: color emoji must render chromatic RGB pixels, not monochrome silhouettes (got {normal_chroma})"
        );
        let ui_chroma = count_chromatic_pixels(frame, 20, 162, 420, 216, 40);
        assert!(
            ui_chroma > 60,
            "{label}: UI text color emoji must render chromatic RGB pixels (got {ui_chroma})"
        );
        let normal_peak = peak_channel_delta(frame, bg, 20, 18, 420, 72);
        let dim_peak = peak_channel_delta(frame, bg, 20, 90, 420, 144);
        assert!(
            dim_peak > 40 && dim_peak + 30 < normal_peak,
            "{label}: dim color emoji must render visibly fainter than normal (dim={dim_peak}, normal={normal_peak})"
        );
    }

    let stats = gpu.stats();
    assert!(
        stats.color_text_atlas_entries >= 4,
        "expected >=4 cached BGRA8 color emoji tiles, got {}",
        stats.color_text_atlas_entries
    );

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 3.0,
        "color emoji Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

#[test]
fn nerdfont_pua_and_powerline_bypass_hollow_box_and_ascii_substitution() -> TestResult {
    // Box drawing, block elements, and Powerline separators route to pixel-snapped procedural sprites;
    // Nerd Font / non-separator PUA icons flow natively to CoreText.
    for ch in ['─', '█', '\u{E0B0}', '\u{E0B2}', '\u{E0B4}', '\u{E0B6}'] {
        assert_eq!(
            classify_glyph_fallback(ch),
            GlyphFallback::ProceduralSprite,
            "U+{:04X} must route to pixel-snapped procedural sprite atlas",
            ch as u32
        );
    }
    for ch in [
        '\u{E0A0}',
        '\u{E0A1}',
        '\u{E0A2}',
        '\u{E0A3}',
        '\u{F123}',
        '\u{F8FF}',
        '\u{F024B}',
    ] {
        assert_eq!(
            classify_glyph_fallback(ch),
            GlyphFallback::Native,
            "U+{:04X} must reach CoreText font fallback instead of being intercepted",
            ch as u32
        );
    }

    let bg = ColorRgba::rgb(14, 16, 22);
    let fg = ColorRgba::rgb(235, 240, 248);
    let scale = 2.0;
    let mut scene = RenderScene::new(360, 100, scale, bg, "clean-studio", ChromeStyle::Minimal);
    let base = CellGridStyle::new(CELL_ADVANCE);

    // Row 0: PUA / Powerline / macOS system PUA (\u{F8FF}) / unmapped PUA (\u{E999}).
    scene.push_text(SceneText::cell_grid(
        "pua_row",
        Rect::new(16.0, 12.0, 320.0, ROW_H),
        "\u{E0A0} \u{E0B0} \u{F8FF} \u{E999}",
        FONT_SIZE,
        false,
        fg,
        base,
    ));
    // Row 1: Legacy substituted ASCII 'Y' at col 0 to prove U+E0A0 is NOT replaced by 'Y'.
    scene.push_text(SceneText::cell_grid(
        "ascii_y_row",
        Rect::new(16.0, 48.0, 320.0, ROW_H),
        "Y",
        FONT_SIZE,
        false,
        fg,
        base,
    ));

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let cell_px = f64::from(CELL_ADVANCE) * scale;
    let col_range = |col: usize| -> (u32, u32) {
        (
            (16.0 * scale + (col as f64) * cell_px).floor() as u32,
            (16.0 * scale + ((col + 1) as f64) * cell_px).ceil() as u32,
        )
    };

    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        for (name, col) in [
            ("U+E0A0", 0usize),
            ("U+E0B0", 2),
            ("U+F8FF", 4),
            ("U+E999", 6),
        ] {
            let (cx0, cx1) = col_range(col);
            let ink = count_non_bg_pixels(frame, bg, cx0, 20, cx1, 64);
            assert!(
                ink > 10,
                "{label}: {name} at col {col} must render visible pixels (got {ink})"
            );
        }

        // U+E0A0 must NOT be identical to ASCII 'Y'.
        let (c0x0, c0x1) = col_range(0);
        let e0a0_reg = extract_region(frame, c0x0, 24, c0x1, 64);
        let y_reg = extract_region(frame, c0x0, 96, c0x1, 136);
        assert_ne!(
            e0a0_reg, y_reg,
            "{label}: U+E0A0 must not be substituted with ASCII 'Y'"
        );

        // macOS system PUA U+F8FF (Apple logo) has solid filled interior pixels, not a hollow box!
        let (f8x0, f8x1) = col_range(4);
        let mid_x = (f8x0 + f8x1) / 2;
        let center_ink = count_non_bg_pixels(frame, bg, mid_x - 2, 34, mid_x + 3, 52);
        assert!(
            center_ink > 8,
            "{label}: U+F8FF must render natively via CoreText with filled interior (got {center_ink} center px)"
        );

        // Unmapped PUA U+E999 must never leak macOS LastResort `[?]` tofu (its crisp fallback frame
        // has a clean empty interior, whereas LastResort draws a `?` across the center).
        let (e9x0, e9x1) = col_range(6);
        let e9_mid_x = (e9x0 + e9x1) / 2;
        let e9_center_ink = count_non_bg_pixels(frame, bg, e9_mid_x - 1, 38, e9_mid_x + 2, 46);
        assert_eq!(
            e9_center_ink, 0,
            "{label}: unmapped PUA U+E999 leaked LastResort [?] tofu into cell center ({e9_center_ink} px)"
        );
    }

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 2.0,
        "Nerd Font / PUA Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

#[test]
fn styled_underlines_and_custom_underline_color_render_distinctly_with_parity() -> TestResult {
    let bg = ColorRgba::rgb(12, 14, 20);
    let fg = ColorRgba::rgb(235, 240, 248);
    let red = ColorRgba::rgb(255, 72, 72);
    let amber = ColorRgba::rgb(245, 190, 60);
    let cyan = ColorRgba::rgb(64, 210, 255);
    let scale = 2.0;

    let mut scene = RenderScene::new(260, 210, scale, bg, "clean-studio", ChromeStyle::Minimal);
    let base = CellGridStyle::new(CELL_ADVANCE);
    let styles = [
        (
            "single",
            10.0,
            base.with_underline_style(UnderlineStyle::Single),
        ),
        (
            "double",
            42.0,
            base.with_underline_style(UnderlineStyle::Double),
        ),
        (
            "curly",
            74.0,
            base.with_underline_style(UnderlineStyle::Curly)
                .with_underline_color(Some(red)),
        ),
        (
            "dotted",
            106.0,
            base.with_underline_style(UnderlineStyle::Dotted)
                .with_underline_color(Some(amber)),
        ),
        (
            "dashed",
            138.0,
            base.with_underline_style(UnderlineStyle::Dashed)
                .with_underline_color(Some(cyan)),
        ),
        (
            "none",
            170.0,
            base.with_underline_style(UnderlineStyle::None),
        ),
    ];
    for (id, y, style) in styles {
        scene.push_text(SceneText::cell_grid(
            id,
            Rect::new(16.0, y, 220.0, ROW_H),
            "        ",
            FONT_SIZE,
            false,
            fg,
            style,
        ));
    }

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let x0 = 32u32;
    let x1 = 160u32;
    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        let mut regions = Vec::new();
        for (idx, (name, y, _)) in styles.iter().enumerate() {
            let y0 = (*y * scale) as u32;
            let y1 = ((*y + ROW_H) * scale) as u32;
            let ink = count_non_bg_pixels(frame, bg, x0, y0, x1, y1);
            if idx == 5 {
                assert_eq!(ink, 0, "{label}: UnderlineStyle::None must render 0 pixels");
            } else {
                assert!(
                    ink >= 30,
                    "{label}: underline style '{name}' must render visible stroke (got {ink} px)"
                );
                regions.push((name, extract_region(frame, x0, y0, x1, y1)));
            }
        }
        // Every underline style must be visually distinct from all others.
        for i in 0..regions.len() {
            for j in (i + 1)..regions.len() {
                assert_ne!(
                    regions[i].1, regions[j].1,
                    "{label}: underline styles '{}' and '{}' rendered identically",
                    regions[i].0, regions[j].0
                );
            }
        }
        // Curly red underline must contain strong red pixels (independent of white fg).
        let curly_red_px = (148..188u32)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                frame
                    .pixel_at(x, y)
                    .is_some_and(|px| px.r > 180 && px.g < 120 && px.b < 120)
            })
            .count();
        assert!(
            curly_red_px > 40,
            "{label}: red curly underline must use underline_color (got {curly_red_px} red px)"
        );
    }

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 2.0,
        "styled underline Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

#[test]
fn vt_authoritative_cell_grid_spans_override_eaw_width_heuristics() -> TestResult {
    let bg = ColorRgba::rgb(12, 14, 20);
    let fg = ColorRgba::rgb(235, 240, 248);
    let scale = 2.0;
    let origin_x = 16.0;
    let base = CellGridStyle::new(CELL_ADVANCE);

    let mut scene = RenderScene::new(260, 80, scale, bg, "clean-studio", ChromeStyle::Minimal);
    // Row 0: reference space-padded grid placing 'B' at col 3 and 'C' at col 6.
    scene.push_text(SceneText::cell_grid(
        "ref_cols",
        Rect::new(origin_x, 10.0, 220.0, ROW_H),
        "   B  C",
        FONT_SIZE,
        false,
        fg,
        base.with_underline(true),
    ));

    // Row 1: VT-authoritative spans placing "A" at col 0 (w=1), "❤\u{FE0F}" at col 1 (w=2,
    // overriding terminal_cell_width('❤') == 1!), "B" at col 3 (w=1), "C" at col 6 (w=1),
    // plus an out-of-bounds span that must be ignored safely without panicking.
    let text = "A❤\u{FE0F}BC";
    let a_end = "A".len() as u32;
    let heart_end = "A❤\u{FE0F}".len() as u32;
    let b_end = "A❤\u{FE0F}B".len() as u32;
    let c_end = text.len() as u32;
    let spans = vec![
        CellGridSpan::new(0, 1, 0, a_end),
        CellGridSpan::new(1, 2, a_end, heart_end),
        CellGridSpan::new(3, 1, heart_end, b_end),
        CellGridSpan::new(6, 1, b_end, c_end),
        CellGridSpan::new(7, 1, 999, 1005), // invalid byte bounds: must be ignored safely
    ];
    scene.push_text(
        SceneText::cell_grid(
            "vt_spans",
            Rect::new(origin_x, 42.0, 220.0, ROW_H),
            text,
            FONT_SIZE,
            false,
            fg,
            base.with_underline(true),
        )
        .with_cell_spans(spans),
    );

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let cell_px = f64::from(CELL_ADVANCE) * scale;
    for col in [3usize, 6usize] {
        let cx0 = (origin_x * scale + (col as f64) * cell_px).floor() as u32;
        let cx1 = (origin_x * scale + ((col + 1) as f64) * cell_px).ceil() as u32;
        for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
            let ref_cell = extract_region(frame, cx0, 20, cx1, 60);
            let span_cell = extract_region(frame, cx0, 84, cx1, 124);
            assert!(
                count_non_bg_pixels(frame, bg, cx0, 20, cx1, 60) > 20,
                "{label}: reference col {col} must have visible glyph"
            );
            assert_eq!(
                ref_cell, span_cell,
                "{label}: VT-authoritative CellGridSpan col {col} must match exact cell grid position"
            );
        }
    }

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 2.5,
        "VT-authoritative spans Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

#[test]
fn combined_emoji_pua_and_styled_underlines_showcase_maintains_parity() -> TestResult {
    let bg = ColorRgba::rgb(16, 18, 26);
    let fg = ColorRgba::rgb(236, 240, 248);
    let accent = ColorRgba::rgb(125, 211, 252);
    let mut scene = RenderScene::new(560, 180, 2.0, bg, "clean-studio", ChromeStyle::Minimal);
    let base = CellGridStyle::new(CELL_ADVANCE);

    scene.push_text(SceneText::new(
        "hdr",
        Rect::new(16.0, 10.0, 528.0, 22.0),
        "BGRA8 Color Emoji | Native PUA | Styled Undercurls",
        12.0,
        true,
        accent,
        TextAlign::Left,
    ));
    scene.push_text(SceneText::cell_grid(
        "emoji_row",
        Rect::new(16.0, 44.0, 528.0, ROW_H),
        "Emoji:   🔥 🚀 🦀 🎉 ✨ 🌈",
        FONT_SIZE,
        false,
        fg,
        base,
    ));
    scene.push_text(SceneText::cell_grid(
        "pua_row",
        Rect::new(16.0, 84.0, 528.0, ROW_H),
        "Nerd/PUA: \u{E0A0} \u{E0A1} \u{E0A2} \u{E0B0} \u{F8FF} \u{F123} \u{F024B}",
        FONT_SIZE,
        false,
        fg,
        base,
    ));
    scene.push_text(SceneText::cell_grid(
        "ul_label",
        Rect::new(16.0, 124.0, 100.0, ROW_H),
        "Underlines:",
        FONT_SIZE,
        false,
        fg,
        base,
    ));

    let segments = [
        ("ul_single", 112.0, "Single", UnderlineStyle::Single, None),
        (
            "ul_double",
            176.0,
            "Double",
            UnderlineStyle::Double,
            Some(ColorRgba::rgb(147, 197, 253)),
        ),
        (
            "ul_curly",
            240.0,
            "Curly",
            UnderlineStyle::Curly,
            Some(ColorRgba::rgb(255, 80, 80)),
        ),
        (
            "ul_dotted",
            296.0,
            "Dotted",
            UnderlineStyle::Dotted,
            Some(ColorRgba::rgb(250, 204, 21)),
        ),
        (
            "ul_dashed",
            360.0,
            "Dashed",
            UnderlineStyle::Dashed,
            Some(ColorRgba::rgb(74, 222, 128)),
        ),
    ];
    for (id, x, label, ul_style, ul_color) in segments {
        scene.push_text(SceneText::cell_grid(
            id,
            Rect::new(x, 124.0, 80.0, ROW_H),
            label,
            FONT_SIZE,
            false,
            fg,
            base.with_underline_style(ul_style)
                .with_underline_color(ul_color),
        ));
    }

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _timings) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 2.5,
        "combined showcase Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    assert!(
        count_chromatic_pixels(&gpu_frame, 140, 80, 560, 140, 40) > 200,
        "showcase emoji row must render full color RGB on Metal"
    );
    Ok(())
}

#[test]
fn ctline_shaping_enables_0xproto_ligatures_and_splits_under_cursor() -> TestResult {
    use owo_mux::palette::{DEFAULT_BIOME, PaletteRegistry};
    use owo_mux::raster::measure_terminal_font_metrics;
    use owo_mux::terminal_surface::OwOMetalSurface;
    use owo_mux::terminal_vt::GhosttyVt;

    let bg = ColorRgba::rgb(14, 16, 24);
    let fg = ColorRgba::rgb(236, 240, 248);
    let scale = 2.0;
    let metrics = measure_terminal_font_metrics("0xProto", 13.0, scale);
    let cell_adv = metrics.cell_width as f32;
    let base = CellGridStyle::new(cell_adv);

    let mut scene = RenderScene::new(360, 90, scale, bg, "clean-studio", ChromeStyle::Minimal);
    let ops = "-> => != !== === |> <=";
    // Row 0: ligatures enabled (default).
    scene.push_text(SceneText::cell_grid(
        "lig_on",
        Rect::new(16.0, 12.0, 320.0, metrics.line_height),
        ops,
        metrics.font_size,
        false,
        fg,
        base,
    ));
    // Row 1: ligatures disabled (isolated single-cluster rendering).
    scene.push_text(SceneText::cell_grid(
        "lig_off",
        Rect::new(16.0, 48.0, 320.0, metrics.line_height),
        ops,
        metrics.font_size,
        false,
        fg,
        base.with_disable_ligatures(true),
    ));

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        let on_px = extract_region(frame, 32, 24, 380, 66);
        let off_px = extract_region(frame, 32, 96, 380, 138);
        assert_ne!(
            on_px, off_px,
            "{label}: 0xProto CTLine shaping must produce distinct ligature glyphs vs isolated clusters"
        );
    }
    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 2.5,
        "ligature Metal vs CPU parity drifted: MAD={mad:.3}"
    );

    // Cursor-split ligatures: place a Beam cursor inside the first `->` while leaving a second `->` intact.
    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DEFAULT_BIOME);
    let mut vt = GhosttyVt::new(32, 4)?;
    let mut events = Vec::new();
    // Beam cursor (`CSI 6 SP q`), print `a->b  c->d`, move cursor onto `>` of first `->` (col 2, 1-based col 3).
    vt.feed_bytes(
        b"\x1b[6 q\x1b[1;1Ha->b  c->d\x1b[1;3H",
        owo_mux::terminal_vt::FeedMode::Live,
        &mut events,
    );
    let mut surf = OwOMetalSurface::new(vt);
    surf.set_grid_content_rect(Rect::new(0.0, 0.0, 360.0, 120.0));
    let mut vt_scene = RenderScene::new(
        360,
        120,
        scale,
        theme.tokens.term_bg,
        &theme.skin,
        theme.chrome_style,
    );
    let mut hits = Vec::new();
    surf.append_surface_scene(true, &theme, &mut vt_scene, &mut hits);

    // The run covering the cursor's `->` must disable ligatures; the distant `c->d` run must keep ligatures enabled.
    let has_split_cursor_run = vt_scene.texts.iter().any(|t| {
        t.cell_grid_style().is_some_and(|s| s.disable_ligatures)
            && (t.display_text().contains('-') || t.display_text().contains('>'))
    });
    assert!(
        has_split_cursor_run,
        "cursor inside `->` must split/disable ligatures on the operator span under the cursor"
    );
    let has_intact_ligature_run = vt_scene.texts.iter().any(|t| {
        t.cell_grid_style().is_some_and(|s| !s.disable_ligatures) && t.display_text().contains("->")
    });
    assert!(
        has_intact_ligature_run,
        "distant `c->d` on the same row must remain eligible for ligature shaping"
    );
    Ok(())
}

#[test]
fn italic_run_overhang_not_clipped_and_pixel_aligned_metrics() -> TestResult {
    use owo_mux::raster::measure_terminal_font_metrics;

    // Physical-pixel alignment at 2x Retina and 1x eliminates the 1px column jump every ~8 cols.
    for size in [10.0, 13.0, 14.0, 16.0, 20.0] {
        for scale in [1.0, 2.0] {
            let m = measure_terminal_font_metrics("0xProto", size, scale);
            let phys_w = m.cell_width * scale;
            let phys_h = m.line_height * scale;
            assert!(
                (phys_w - phys_w.round()).abs() < 1e-6,
                "size={size} scale={scale}: cell_width={} must align to integer physical pixels (got {phys_w})",
                m.cell_width
            );
            assert!(
                (phys_h - phys_h.round()).abs() < 1e-6,
                "size={size} scale={scale}: line_height={} must align to integer physical pixels (got {phys_h})",
                m.line_height
            );
        }
    }
    let def = measure_terminal_font_metrics("0xProto", 13.0, 2.0);
    assert!((def.cell_width - 8.0).abs() < 1e-6);
    assert!((def.line_height - 21.0).abs() < 1e-6);

    // Italic overhang at the exact right edge of a run must NOT be clipped.
    let bg = ColorRgba::rgb(14, 16, 22);
    let fg = ColorRgba::rgb(240, 244, 250);
    let scale = 2.0;
    let style = CellGridStyle::new(def.cell_width as f32).with_italic(true);
    let mut scene = RenderScene::new(160, 80, scale, bg, "clean-studio", ChromeStyle::Minimal);
    // Tight 4-cell box (`width = 4 * cell_width`) for italic "ffff": top-right leans past `rx + rw`.
    scene.push_text(SceneText::cell_grid(
        "italic_tight",
        Rect::new(16.0, 10.0, 4.0 * def.cell_width, def.line_height),
        "ffff",
        13.0,
        false,
        fg,
        style,
    ));
    // Generous 8-cell box for identical "ffff" as unclipped reference.
    scene.push_text(SceneText::cell_grid(
        "italic_wide",
        Rect::new(16.0, 44.0, 8.0 * def.cell_width, def.line_height),
        "ffff",
        13.0,
        false,
        fg,
        style,
    ));

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_frame, _) = gpu.render_to_offscreen_texture(&scene)?;
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;

    let check_x0 = (16.0 * scale) as u32;
    let check_x1 = ((16.0 + 5.0 * def.cell_width) * scale) as u32;
    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        let tight = extract_region(frame, check_x0, 20, check_x1, 62);
        let wide = extract_region(frame, check_x0, 88, check_x1, 130);
        assert_eq!(
            tight, wide,
            "{label}: italic run-edge overhang must match unclipped reference"
        );
    }
    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(mad <= 2.5, "italic overhang parity drifted: MAD={mad:.3}");
    Ok(())
}

#[test]
fn configurable_font_family_and_graceful_fallback_to_0xproto() -> TestResult {
    let bg = ColorRgba::rgb(14, 16, 22);
    let fg = ColorRgba::rgb(236, 240, 248);
    let scale = 2.0;

    let build = |family: Option<&str>| {
        let mut s = RenderScene::new(220, 48, scale, bg, "clean-studio", ChromeStyle::Minimal);
        if let Some(fam) = family {
            s = s.with_terminal_font_family(fam);
        }
        s.push_text(SceneText::cell_grid(
            "sample",
            Rect::new(12.0, 12.0, 196.0, 21.0),
            "Rg01gQ@->",
            13.0,
            false,
            fg,
            CellGridStyle::new(8.0),
        ));
        s
    };

    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;

    let (gpu_proto, _) = gpu.render_to_offscreen_texture(&build(Some("0xProto")))?;
    let (gpu_menlo, _) = gpu.render_to_offscreen_texture(&build(Some("Menlo")))?;
    let (gpu_missing, _) =
        gpu.render_to_offscreen_texture(&build(Some("OwONonExistentFontFamily_352")))?;
    let cpu_menlo = cpu.render_frame(&build(Some("Menlo")))?;
    let cpu_missing = cpu.render_frame(&build(Some("OwONonExistentFontFamily_352")))?;
    let cpu_proto = cpu.render_frame(&build(Some("0xProto")))?;

    assert_ne!(
        gpu_proto.rgba_pixels, gpu_menlo.rgba_pixels,
        "Menlo system font must render distinctly from bundled 0xProto"
    );
    assert_eq!(
        gpu_proto.rgba_pixels, gpu_missing.rgba_pixels,
        "missing font family must fall back cleanly to bundled 0xProto on Metal"
    );
    assert_eq!(
        cpu_proto.rgba_pixels, cpu_missing.rgba_pixels,
        "missing font family must fall back cleanly to bundled 0xProto on CPU"
    );
    let mad = mean_abs_channel_diff(&gpu_menlo.rgba_pixels, &cpu_menlo.rgba_pixels);
    assert!(
        mad <= 2.5,
        "configurable Menlo font Metal vs CPU parity drifted: MAD={mad:.3}"
    );
    Ok(())
}

#[test]
fn procedural_sprites_box_powerline_braille_sextants_gap_free_1x_2x_lower_quads_and_parity()
-> TestResult {
    use owo_mux::headless::encode_rgba_png;
    use owo_mux::palette::PaletteRegistry;
    use owo_mux::render_target::rasterize_procedural_sprite;
    use owo_mux::terminal_workspace::TerminalSession;

    // 1. Unit-level fidelity checks across every procedural category at 1x (8x21) and 2x (16x42).
    for (w, h) in [(8u32, 21u32), (16u32, 42u32)] {
        // Rounded corners `╭╮╰╯` must contain smooth anti-aliased edge pixels (0 < a < 255).
        for ch in ['╭', '╮', '╰', '╯'] {
            let m = rasterize_procedural_sprite(ch, w, h).ok_or("missing rounded corner")?;
            assert!(
                m.alpha.iter().any(|&a| a > 0 && a < 255),
                "rounded corner U+{:04X} @ {w}x{h} must have smooth AA pixels",
                ch as u32
            );
        }
        // Dashed/dotted lines (`┄┈╌┆┊╎`) must contain real gaps (0 pixels between lit pixels).
        for ch in ['┄', '┈', '╌', '┆', '┊', '╎'] {
            let m = rasterize_procedural_sprite(ch, w, h).ok_or("missing dashed line")?;
            assert!(
                m.alpha.contains(&0) && m.alpha.contains(&255),
                "dashed line U+{:04X} @ {w}x{h} must render distinct dashes and gaps",
                ch as u32
            );
        }
        // Anti-aliased diagonals (`╱╲╳`) must span full cell height with AA pixels.
        for ch in ['╱', '╲', '╳'] {
            let m = rasterize_procedural_sprite(ch, w, h).ok_or("missing diagonal")?;
            assert_eq!(
                m.height, h,
                "diagonal U+{:04X} must reach top/bottom cell edges",
                ch as u32
            );
            assert!(
                m.alpha.iter().any(|&a| a > 0 && a < 255),
                "diagonal U+{:04X} @ {w}x{h} must be anti-aliased",
                ch as u32
            );
        }
        // Stippled shades (`░▒▓`): monotonically increasing pixel counts and binary stipple (0 or 255).
        let shade_counts: Vec<usize> = ['░', '▒', '▓', '█']
            .into_iter()
            .map(|ch| {
                let m = rasterize_procedural_sprite(ch, w, h)
                    .map(|m| {
                        assert!(
                            m.alpha.iter().all(|&a| a == 0 || a == 255),
                            "stippled shade U+{:04X} must be crisp pixel-snapped stipple",
                            ch as u32
                        );
                        m.alpha.iter().filter(|&&a| a == 255).count()
                    })
                    .unwrap_or(0);
                m
            })
            .collect();
        assert!(
            shade_counts[0] > 0
                && shade_counts[0] < shade_counts[1]
                && shade_counts[1] < shade_counts[2]
                && shade_counts[2] < shade_counts[3],
            "stippled shade densities @ {w}x{h} must increase strictly: {shade_counts:?}"
        );
        // Powerline `` must cover full cell height `h` for seamless status-bar joins.
        for ch in ['\u{E0B0}', '\u{E0B2}', '\u{E0B4}', '\u{E0B6}'] {
            let m = rasterize_procedural_sprite(ch, w, h).ok_or("missing powerline")?;
            assert_eq!(
                m.height, h,
                "Powerline U+{:04X} @ {w}x{h} must fill exact cell height without seams",
                ch as u32
            );
        }
        // All 256 Braille patterns (`U+2800..=U+28FF`): `⠀` empty, others non-empty.
        for cp in 0x2800u32..=0x28FFu32 {
            let ch = char::from_u32(cp).ok_or("invalid braille cp")?;
            let m = rasterize_procedural_sprite(ch, w, h).ok_or("missing braille")?;
            if cp == 0x2800 {
                assert_eq!((m.width, m.height), (0, 0));
            } else {
                assert!(m.width > 0 && m.height > 0);
            }
        }
        // All 60 Legacy Computing sextants (`U+1FB00..=U+1FB3B`) non-empty and bounded inside cell.
        for cp in 0x1FB00u32..=0x1FB3Bu32 {
            let ch = char::from_u32(cp).ok_or("invalid sextant cp")?;
            let m = rasterize_procedural_sprite(ch, w, h).ok_or("missing sextant")?;
            assert!(
                m.width > 0
                    && m.height > 0
                    && (m.crop_x as u32) + m.width <= w
                    && (m.crop_y as u32) + m.height <= h,
                "sextant U+{cp:04X} @ {w}x{h} out of cell bounds"
            );
        }
    }

    // 2. End-to-end terminal showcase: box-drawing, rounded corners, dashes, diagonals, shades,
    //    Powerline, Braille, and Legacy Computing sextants at BOTH 1x and 2x scales.
    let theme = PaletteRegistry::new().resolve("slate-dark");
    let mut term = TerminalSession::new("sprites-354", 60, 12)?;
    let showcase = concat!(
        "\x1b[2J\x1b[H\x1b[?25l",
        "\x1b[38;2;120;210;255m╭──────────────┬──────────────┬──────────────╮\x1b[0m\r\n",
        "\x1b[38;2;120;210;255m│\x1b[0m Box & Round  \x1b[38;2;120;210;255m│\x1b[0m Dashed/Diag  \x1b[38;2;120;210;255m│\x1b[0m Shades/Block \x1b[38;2;120;210;255m│\x1b[0m\r\n",
        "\x1b[38;2;120;210;255m├──────────────┼──────────────┼──────────────┤\x1b[0m\r\n",
        "\x1b[38;2;120;210;255m│\x1b[0m ╔══╦══╗ ┏━━┓ \x1b[38;2;120;210;255m│\x1b[0m ┄┄┈┈╌╌ ╱╲╳╲╱ \x1b[38;2;120;210;255m│\x1b[0m ░░▒▒▓▓██▁▃▅▇ \x1b[38;2;120;210;255m│\x1b[0m\r\n",
        "\x1b[38;2;120;210;255m│\x1b[0m ║  ║  ║ ┃  ┃ \x1b[38;2;120;210;255m│\x1b[0m ┆┊╎ ┅┉╍ ╱╳╲  \x1b[38;2;120;210;255m│\x1b[0m ▀▄▌▐▖▗▘▙▚▛▜▝ \x1b[38;2;120;210;255m│\x1b[0m\r\n",
        "\x1b[38;2;120;210;255m│\x1b[0m ╚══╩══╝ ┗━━┛ \x1b[38;2;120;210;255m│\x1b[0m Braille:     \x1b[38;2;120;210;255m│\x1b[0m Sextants:    \x1b[38;2;120;210;255m│\x1b[0m\r\n",
        "\x1b[38;2;120;210;255m│\x1b[0m Powerline:   \x1b[38;2;120;210;255m│\x1b[0m ⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏⣿  \x1b[38;2;120;210;255m│\x1b[0m \u{1FB00}\u{1FB05}\u{1FB0F}\u{1FB1A}\u{1FB28}\u{1FB3B}\u{1FB3C}\u{1FB68}\u{1FB95}\u{1FBF0}\u{1FBF9}  \x1b[38;2;120;210;255m│\x1b[0m\r\n",
        "\x1b[38;2;120;210;255m╰──────────────┴──────────────┴──────────────╯\x1b[0m\r\n",
        "\r\n",
        "\x1b[38;2;56;189;248m\u{E0B6}\x1b[48;2;56;189;248m\x1b[38;2;13;17;23m owo-mux \x1b[48;2;52;211;153m\x1b[38;2;56;189;248m\u{E0B0}\x1b[38;2;13;17;23m main \x1b[48;2;192;132;252m\x1b[38;2;52;211;153m\u{E0B0}\x1b[38;2;13;17;23m 120Hz \x1b[0m\x1b[38;2;192;132;252m\u{E0B4}\x1b[0m  ",
        "\x1b[38;2;251;191;36m\u{E0B2}\x1b[48;2;251;191;36m\x1b[38;2;13;17;23m OK \x1b[0m\x1b[38;2;251;191;36m\u{E0B0}\x1b[0m"
    );
    term.feed_bytes(showcase.as_bytes());

    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;
    let pane_rect = Rect::new(0.0, 0.0, 520.0, 290.0);

    for scale in [1.0_f64, 2.0_f64] {
        let mut scene = RenderScene::new(
            520,
            290,
            scale,
            theme.tokens.bg,
            "clean-studio",
            ChromeStyle::Minimal,
        );
        let mut hits = Vec::new();
        term.append_terminal_scene_with_options(
            pane_rect,
            &theme,
            owo_mux::terminal_workspace::TerminalRenderOptions {
                viewport_focused: false,
                cursor_blink_visible: true,
                empty_placeholder: None,
            },
            &mut scene,
            &mut hits,
        );

        // Quad-count reduction: 0 legacy `term_glyph_*` SDF SceneQuads (the 200+ box/block cells
        // in this showcase previously emitted 300+ 176B SDF SceneQuads!).
        let glyph_quads = scene
            .quads
            .iter()
            .filter(|q| q.id.starts_with("term_glyph_"))
            .count();
        assert_eq!(
            glyph_quads, 0,
            "procedural sprite path must emit 0 SceneQuads for box/block/Powerline/Braille/sextants"
        );

        let (gpu_frame, _) = gpu.render_to_offscreen_texture(&scene)?;
        let cpu_frame = cpu.render_frame(&scene)?;

        // Verify gap-free vertical continuity on left border column (`╭ │ ├ │ │ │ │ ╰`, rows 0..8)
        // and horizontal continuity across top border row (`╭──────────────┬...`, cols 1..44).
        let s = scale as u32;
        let gx = 18 * s;
        let gy = 16 * s;
        let cw = 8 * s;
        let ch = 21 * s;
        for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
            // Left vertical border: every scanline from row 0 center through row 7 center has lit ink!
            let col0_x0 = gx;
            let col0_x1 = gx + cw;
            for y in (gy + ch / 2)..(gy + 7 * ch + ch / 2) {
                let row_lit = (col0_x0..col0_x1).any(|x| {
                    frame
                        .pixel_at(x, y)
                        .is_some_and(|px| px.b > 160 && px.g > 130)
                });
                assert!(
                    row_lit,
                    "{label} @ {scale}x: hairline vertical gap in box-drawing border at physical y={y}"
                );
            }
            // Top horizontal border: every physical x from col 1 through col 44 has lit ink!
            let row0_y0 = gy;
            let row0_y1 = gy + ch;
            for x in (gx + cw)..(gx + 44 * cw) {
                let col_lit = (row0_y0..row0_y1).any(|y| {
                    frame
                        .pixel_at(x, y)
                        .is_some_and(|px| px.b > 160 && px.g > 130)
                });
                assert!(
                    col_lit,
                    "{label} @ {scale}x: hairline horizontal gap in box-drawing border at physical x={x}"
                );
            }
        }

        let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
        assert!(
            mad <= 3.0,
            "procedural sprites showcase @ {scale}x Metal vs CPU parity drifted: MAD={mad:.3}"
        );

        if scale == 2.0 {
            if let Ok(path) = std::env::var("OWO_PROOF_SPRITES_PNG") {
                let png =
                    encode_rgba_png(gpu_frame.width, gpu_frame.height, &gpu_frame.rgba_pixels)?;
                std::fs::write(path, png)?;
            }
        }
    }

    Ok(())
}
