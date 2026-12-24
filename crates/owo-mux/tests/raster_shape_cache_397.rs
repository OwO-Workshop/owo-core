//! Regression and parity tests for `CoreTextCache::shape_cache` non-ASCII and fallback-font
//! shaping cache (#397) across CPU `SceneRasterTarget` and `MetalSceneRenderer`.

#![cfg(target_os = "macos")]

use std::time::Instant;

use owo_mux::metal_renderer::MetalSceneRenderer;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    CellGridSpan, CellGridStyle, ColorRgba, MuxRenderTarget, Rect, RenderScene, SceneText, Z_PANEL,
};
use owo_mux::ChromeStyle;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CELL_ADVANCE: f32 = 8.0;
const FONT_SIZE: f64 = 13.0;
const ROW_H: f64 = 21.0;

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

fn build_unicode_tui_scene() -> RenderScene {
    let bg = ColorRgba::rgb(14, 16, 22);
    let fg = ColorRgba::rgb(236, 240, 248);
    let style = CellGridStyle::new(CELL_ADVANCE);
    let rows = [
        "❯git status ➜~/workspace/owo-core (main ✓)",
        "●running ⏺Reading crates/owo-mux/src/raster.rs…",
        "中文日本語テスト -> => !== === |> <= OK",
        "Emoji: 🔥🚀🦀🎉✨🌈 + combining e\u{0301}a\u{0308}n\u{0303}X",
        "Nerd/PUA: \u{E0A0}main \u{F8FF}apple \u{E999}unmapped ❯->中文🔥",
    ];
    let mut scene = RenderScene::new(560, 180, 2.0, bg, "clean-studio", ChromeStyle::Minimal);
    for (idx, line) in rows.iter().enumerate() {
        scene.push_text(
            SceneText::cell_grid(
                format!("tui_row_{idx}"),
                Rect::new(12.0, 10.0 + (idx as f64) * 24.0, 536.0, ROW_H),
                *line,
                FONT_SIZE,
                false,
                fg,
                style,
            )
            .with_z_layer(Z_PANEL),
        );
    }

    // Add a VT-authoritative wide emoji span row alongside the same text at width=1.
    let heart = "A❤\u{FE0F}BC";
    let a_end = "A".len() as u32;
    let h_end = "A❤\u{FE0F}".len() as u32;
    let b_end = "A❤\u{FE0F}B".len() as u32;
    let c_end = heart.len() as u32;
    scene.push_text(
        SceneText::cell_grid(
            "vt_wide_heart",
            Rect::new(12.0, 134.0, 200.0, ROW_H),
            heart,
            FONT_SIZE,
            false,
            fg,
            style,
        )
        .with_z_layer(Z_PANEL)
        .with_cell_spans(vec![
            CellGridSpan::new(0, 1, 0, a_end),
            CellGridSpan::new(1, 2, a_end, h_end),
            CellGridSpan::new(3, 1, h_end, b_end),
            CellGridSpan::new(4, 1, b_end, c_end),
        ]),
    );
    scene.push_text(
        SceneText::cell_grid(
            "vt_narrow_heart",
            Rect::new(240.0, 134.0, 200.0, ROW_H),
            heart,
            FONT_SIZE,
            false,
            fg,
            style,
        )
        .with_z_layer(Z_PANEL)
        .with_cell_spans(vec![
            CellGridSpan::new(0, 1, 0, a_end),
            CellGridSpan::new(1, 1, a_end, h_end),
            CellGridSpan::new(2, 1, h_end, b_end),
            CellGridSpan::new(3, 1, b_end, c_end),
        ]),
    );
    scene
}

#[test]
fn unicode_shape_cache_preserves_pixel_identity_across_cpu_and_metal() -> TestResult {
    let scene = build_unicode_tui_scene();

    let mut cpu = SceneRasterTarget::new()?;
    let cpu_cold = cpu.render_frame(&scene)?;
    let cpu_warm = cpu.render_frame(&scene)?;
    assert_eq!(
        cpu_cold.rgba_pixels, cpu_warm.rgba_pixels,
        "CPU warm shape_cache frame must be bit-for-bit identical to cold frame"
    );

    let mut gpu = MetalSceneRenderer::new()?;
    let (gpu_cold, _) = gpu.render_to_offscreen_texture(&scene)?;
    let (gpu_warm, _) = gpu.render_to_offscreen_texture(&scene)?;
    assert_eq!(
        gpu_cold.rgba_pixels, gpu_warm.rgba_pixels,
        "Metal warm shape_cache frame must be bit-for-bit identical to cold frame"
    );

    let mad_cold = mean_abs_channel_diff(&gpu_cold.rgba_pixels, &cpu_cold.rgba_pixels);
    let mad_warm = mean_abs_channel_diff(&gpu_warm.rgba_pixels, &cpu_warm.rgba_pixels);
    assert!(
        mad_cold <= 2.5 && mad_warm <= 2.5,
        "CPU vs Metal parity drifted on Unicode TUI scene (cold MAD={mad_cold:.3}, warm MAD={mad_warm:.3})"
    );
    Ok(())
}

#[test]
fn unicode_heavy_terminal_screen_warm_frames_stay_pixel_identical_with_zero_atlas_resets(
) -> TestResult {
    let bg = ColorRgba::rgb(14, 16, 22);
    let fg = ColorRgba::rgb(236, 240, 248);
    let style = CellGridStyle::new(CELL_ADVANCE);

    // 32 dense Unicode-heavy TUI rows (Starship/Claude/Codex style prompts, CJK, emoji, ligatures).
    let mut scene = RenderScene::new(720, 700, 2.0, bg, "clean-studio", ChromeStyle::Minimal);
    for row in 0..32usize {
        let text = format!(
            "❯row{row:02} ➜src/raster.rs ●active ⏺diff ✓ok… 中文{row:02} 🔥->=>e\u{0301}x"
        );
        scene.push_text(
            SceneText::cell_grid(
                format!("bench_row_{row}"),
                Rect::new(8.0, 8.0 + (row as f64) * ROW_H, 704.0, ROW_H),
                text,
                FONT_SIZE,
                false,
                fg,
                style,
            )
            .with_z_layer(Z_PANEL),
        );
    }

    let mut gpu = MetalSceneRenderer::new()?;
    let cold_start = Instant::now();
    let (gpu_cold, _) = gpu.render_to_offscreen_texture(&scene)?;
    let cold_us = cold_start.elapsed().as_micros();

    let warm_iters = 20u32;
    let warm_start = Instant::now();
    for _ in 0..warm_iters {
        let _ = gpu.render_to_offscreen_texture_no_readback(&scene)?;
    }
    let warm_avg_us = warm_start.elapsed().as_micros() / u128::from(warm_iters);
    let (gpu_warm, _) = gpu.render_to_offscreen_texture(&scene)?;

    let mut cpu = SceneRasterTarget::new()?;
    let cpu_cold = cpu.render_frame(&scene)?;
    let cpu_warm = cpu.render_frame(&scene)?;

    eprintln!(
        "shape_cache_397 32-row Unicode TUI: cold={cold_us}us warm_avg={warm_avg_us}us atlas_resets={}",
        gpu.stats().text_atlas_resets
    );
    assert_eq!(
        gpu.stats().text_atlas_resets,
        0,
        "repeated 32-row Unicode TUI renders must not trigger GPU glyph atlas resets"
    );
    assert_eq!(
        gpu_cold.rgba_pixels, gpu_warm.rgba_pixels,
        "Metal 32-row Unicode TUI warm render must stay bit-for-bit identical to cold render"
    );
    assert_eq!(
        cpu_cold.rgba_pixels, cpu_warm.rgba_pixels,
        "CPU 32-row Unicode TUI warm render must stay bit-for-bit identical to cold render"
    );
    let mad = mean_abs_channel_diff(&gpu_warm.rgba_pixels, &cpu_warm.rgba_pixels);
    assert!(
        mad <= 2.5,
        "32-row Unicode TUI CPU vs Metal parity drifted: MAD={mad:.3}"
    );
    Ok(())
}
