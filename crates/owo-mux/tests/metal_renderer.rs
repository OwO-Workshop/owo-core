//! Offscreen Apple Silicon Metal GPU verification and benchmark suite for
//! [`MetalSceneRenderer`] (`OwO-Workshop/owo-core-v2#103`).

#![cfg(target_os = "macos")]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use owo_ctl::CaptureRequest;
use owo_mux::ChromeStyle;
use owo_mux::clock::ManualClock;
use owo_mux::fps_overlay::{FpsHistory, append_fps_overlay, card_rect};
use owo_mux::headless::{HeadlessCaptureState, HeadlessMuxHost};
use owo_mux::metal_renderer::MetalSceneRenderer;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, MuxRenderTarget, Rect, RenderScene,
    SceneGlow, SceneQuad, SceneSprite, SceneText, TextAlign, Z_BACKDROP, Z_CHROME_ORNAMENT,
    Z_PANEL,
};
use owo_mux::shell::BoringShell;
use serde_json::{Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn build_fun_ancient_temple_2880x1800_scene(
    now_ms: u64,
) -> Result<RenderScene, Box<dyn std::error::Error>> {
    let mut shell = BoringShell::new();
    let _ = shell.select_biome("ancient-temple");
    let cap_state = HeadlessCaptureState {
        biome: Some("ancient-temple".into()),
        ..Default::default()
    };
    shell.apply_capture_state(&cap_state, now_ms);
    let mut term_bytes = Vec::new();
    for i in 0..24u32 {
        let line = format!(
            "\x1b[1;32mowo@mac\x1b[0m \x1b[38;2;245;158;11m~/owo-core-v2\x1b[0m $ cargo test -p owo-mux -- frame_row_{i:02} [ok 0.4ms]\r\n"
        );
        term_bytes.extend_from_slice(line.as_bytes());
    }
    shell.terminal_mut().feed_bytes(&term_bytes);
    let (scene, _rects) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, now_ms)?;
    Ok(scene)
}

fn build_boring_2880x1800_scene(now_ms: u64) -> Result<RenderScene, Box<dyn std::error::Error>> {
    let mut shell = BoringShell::new();
    let _ = shell.select_biome("slate-dark");
    let (scene, _rects) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, now_ms)?;
    Ok(scene)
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

fn color_close(a: ColorRgba, b: ColorRgba, tol: u8) -> bool {
    a.r.abs_diff(b.r) <= tol
        && a.g.abs_diff(b.g) <= tol
        && a.b.abs_diff(b.b) <= tol
        && a.a.abs_diff(b.a) <= tol
}

#[test]
fn metal_renderer_renders_all_four_primitives_with_crisp_fidelity() -> TestResult {
    let mut gpu = MetalSceneRenderer::new()?;
    let bg = ColorRgba::rgb(14, 16, 22);
    let mut scene = RenderScene::new(360, 220, 1.0, bg, "ancient-temple", ChromeStyle::Pixel);

    // 1. Analytical radial glow at Z_BACKDROP
    scene.push_glow(SceneGlow::new(
        "torch",
        60.0,
        60.0,
        45.0,
        [
            ColorRgba::rgba(255, 190, 60, 220),
            ColorRgba::rgba(240, 110, 20, 110),
            ColorRgba::rgba(180, 40, 10, 0),
        ],
        Z_BACKDROP,
    ));

    // 2. Variant #16 Fun panel quad (border + outer outline + bevels + soft & hard shadow)
    scene.push_quad(SceneQuad::v16_frame(
        "v16-panel",
        Rect::new(120.0, 24.0, 100.0, 64.0),
        ColorRgba::rgb(32, 26, 22),
        ColorRgba::rgb(196, 148, 84),
        true,
    ));

    // Rounded pill quad on higher z-layer (exercises baseInstance > 0 across z-layers)
    scene.push_quad(
        SceneQuad::new(
            "pill",
            "badge",
            244.0,
            24.0,
            80.0,
            32.0,
            ColorRgba::rgb(46, 125, 92),
        )
        .with_radius(10.0)
        .with_border(ColorRgba::rgb(120, 230, 175), 2.0)
        .with_z_layer(Z_CHROME_ORNAMENT),
    );

    // 3. Nearest-neighbor 2x2 asymmetric pixel-art sprite (normal + flipped)
    let red = ColorRgba::rgb(255, 0, 0);
    let green = ColorRgba::rgb(0, 255, 0);
    let blue = ColorRgba::rgb(0, 0, 255);
    let transparent = ColorRgba::rgba(255, 255, 255, 0);
    let sprite_px = Arc::new(vec![
        red.r,
        red.g,
        red.b,
        red.a,
        green.r,
        green.g,
        green.b,
        green.a,
        blue.r,
        blue.g,
        blue.b,
        blue.a,
        transparent.r,
        transparent.g,
        transparent.b,
        transparent.a,
    ]);
    scene.push_sprite(
        SceneSprite::new(
            "spr-normal",
            Rect::new(20.0, 130.0, 16.0, 16.0),
            2,
            2,
            Arc::clone(&sprite_px),
        )
        .with_z_layer(Z_PANEL),
    );
    scene.push_sprite(
        SceneSprite::new(
            "spr-flip",
            Rect::new(50.0, 130.0, 16.0, 16.0),
            2,
            2,
            sprite_px,
        )
        .with_flip_x(true)
        .with_z_layer(Z_PANEL),
    );

    // 4. CoreText 0xProto text: left, right, clipped, and color-independent reuse check
    let fg_a = ColorRgba::rgb(246, 238, 220);
    let fg_b = ColorRgba::rgb(74, 222, 128);
    scene.push_text(SceneText::new(
        "txt-a",
        Rect::new(120.0, 120.0, 110.0, 22.0),
        "OwO METAL",
        13.0,
        true,
        fg_a,
        TextAlign::Left,
    ));
    scene.push_text(SceneText::new(
        "txt-b",
        Rect::new(120.0, 146.0, 110.0, 22.0),
        "OwO METAL",
        13.0,
        true,
        fg_b,
        TextAlign::Right,
    ));
    scene.push_text(SceneText::new(
        "txt-clip",
        Rect::new(250.0, 120.0, 24.0, 22.0),
        "WWWWWWWWWW",
        14.0,
        false,
        ColorRgba::rgb(255, 159, 28),
        TextAlign::Left,
    ));

    let (frame, timings) = gpu.render_to_offscreen_texture(&scene)?;
    assert!(frame.has_non_empty_pixels());
    assert_eq!((frame.width, frame.height), (360, 220));
    assert!(timings.draw_calls >= 5);
    assert!(
        gpu.last_gpu_ms()
            .is_some_and(|ms| ms > 0.0 && ms.is_finite()),
        "hardware Metal GPU timing must be recorded"
    );

    // Glow center must be warm bright orange/gold, edge fades smoothly back toward bg.
    let glow_center = frame.pixel_at(60, 60).ok_or("glow center missing")?;
    assert!(
        glow_center.r > 200 && glow_center.g > 140 && glow_center.r > glow_center.b + 100,
        "expected warm radial glow center, got {glow_center:?}"
    );
    let glow_outside = frame.pixel_at(5, 5).ok_or("bg corner missing")?;
    assert!(
        color_close(glow_outside, bg, 1),
        "expected pure background outside glow, got {glow_outside:?}"
    );

    // Variant #16 panel: outer outline (#120d0a) at (119, 40), border (#c49454) at (120, 40),
    // interior fill at (160, 55), hard offset shadow at (221, 55).
    let outline_px = frame.pixel_at(119, 40).ok_or("outline pixel missing")?;
    assert!(
        color_close(outline_px, ColorRgba::rgb(0x12, 0x0d, 0x0a), 4),
        "expected dark #120d0a outer outline, got {outline_px:?}"
    );
    let border_px = frame.pixel_at(120, 40).ok_or("border pixel missing")?;
    assert!(
        color_close(border_px, ColorRgba::rgb(196, 148, 84), 2),
        "expected warm border color, got {border_px:?}"
    );
    let fill_px = frame.pixel_at(160, 55).ok_or("fill pixel missing")?;
    assert!(
        color_close(fill_px, ColorRgba::rgb(32, 26, 22), 2),
        "expected interior fill color, got {fill_px:?}"
    );

    // Rounded pill: corner (244, 24) stays background, interior (280, 40) is green fill.
    let pill_corner = frame.pixel_at(244, 24).ok_or("pill corner missing")?;
    assert!(
        color_close(pill_corner, bg, 2),
        "rounded pill corner must stay transparent/background, got {pill_corner:?}"
    );
    let pill_center = frame.pixel_at(280, 40).ok_or("pill center missing")?;
    assert!(
        color_close(pill_center, ColorRgba::rgb(46, 125, 92), 2),
        "rounded pill center must be green fill, got {pill_center:?}"
    );

    // Nearest-neighbor sprite quadrants: normal [R, G; B, bg], flipped [G, R; bg, B].
    assert_eq!(frame.pixel_at(22, 132), Some(red));
    assert_eq!(frame.pixel_at(32, 132), Some(green));
    assert_eq!(frame.pixel_at(22, 142), Some(blue));
    assert_eq!(frame.pixel_at(32, 142), Some(bg));

    assert_eq!(frame.pixel_at(52, 132), Some(green));
    assert_eq!(frame.pixel_at(62, 132), Some(red));
    assert_eq!(frame.pixel_at(52, 142), Some(bg));
    assert_eq!(frame.pixel_at(62, 142), Some(blue));

    // CoreText: clipped text must NOT spill past x = 274 (250 + 24).
    for y in 115..148 {
        for x in 275..355 {
            let px = frame.pixel_at(x, y).ok_or("clip region pixel missing")?;
            assert!(
                color_close(px, bg, 1),
                "clipped text spilled at ({x}, {y}): {px:?}"
            );
        }
    }

    // Color-independent per-grapheme R8Unorm text atlas reuse (`A4.3`):
    // - "OwO METAL" (13pt bold, rendered twice in different colors) -> 7 visible graphemes ('O','w','M','E','T','A','L'; space uses zero GPU atlas storage)
    // - "WWWWWWWWWW" (14pt regular, clipped to 24px) -> 1 visible grapheme ('W')
    let stats = gpu.stats();
    assert_eq!(
        stats.text_atlas_entries, 8,
        "per-grapheme R8Unorm atlas must reuse visible graphemes across colors and repeated characters"
    );
    assert_eq!(
        stats.text_atlas_resets, 0,
        "steady per-grapheme UI text must trigger zero atlas resets"
    );
    assert_eq!(
        stats.sprite_atlas_entries, 1,
        "normal and flipped sprites sharing Arc<Vec<u8>> must reuse one sprite atlas tile"
    );

    // Verify high parity against CPU SceneRasterTarget on the exact same scene.
    let mut cpu = SceneRasterTarget::new()?;
    let cpu_frame = cpu.render_frame(&scene)?;
    let mad = mean_abs_channel_diff(&frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad < 2.5,
        "expected tight visual parity between Metal GPU and CPU rasterizer, got MAD={mad:.3}"
    );

    Ok(())
}

#[test]
fn metal_renderer_matches_full_2880x1800_fun_ancient_temple_boring_and_fps_overlay() -> TestResult {
    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;

    // 1. Full 2880x1800 Fun Ancient Temple scene + floating FPS overlay
    let mut fun_scene = build_fun_ancient_temple_2880x1800_scene(1_000)?;
    let mut history = FpsHistory::new();
    for i in 0..60 {
        history.record(0.6 + ((i % 10) as f32) * 0.1, 8.333_333);
    }
    append_fps_overlay(
        &mut fun_scene,
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &history,
    );

    let (gpu_fun, _timings) = gpu.render_to_offscreen_texture(&fun_scene)?;
    let cpu_fun = cpu.render_frame(&fun_scene)?;
    assert_eq!((gpu_fun.width, gpu_fun.height), (2880, 1800));
    assert!(gpu_fun.has_non_empty_pixels());

    let fun_mad = mean_abs_channel_diff(&gpu_fun.rgba_pixels, &cpu_fun.rgba_pixels);
    eprintln!(
        "[metal_renderer] 2880x1800 Fun Ancient Temple + FPS HUD parity MAD = {fun_mad:.3} / 255 ({} draw calls)",
        gpu.stats().last_draw_calls
    );
    assert!(
        fun_mad < 3.0,
        "Fun Ancient Temple 2880x1800 GPU vs CPU MAD too high: {fun_mad:.3}"
    );

    // Verify floating bottom-right FPS overlay card rendered non-empty pixels on GPU.
    let card = card_rect(
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
    );
    let mut overlay_green_px = 0usize;
    let x0 = (card.x * 2.0) as u32;
    let y0 = (card.y * 2.0) as u32;
    let x1 = (card.right() * 2.0) as u32;
    let y1 = (card.bottom() * 2.0) as u32;
    for y in y0..y1 {
        for x in x0..x1 {
            if let Some(px) = gpu_fun.pixel_at(x, y) {
                if px.g > 180 && px.g > px.r.saturating_add(60) {
                    overlay_green_px += 1;
                }
            }
        }
    }
    assert!(
        overlay_green_px > 200,
        "expected green 120 FPS readout & bars inside GPU FPS overlay card, got {overlay_green_px}"
    );

    // 2. Full 2880x1800 Boring scene parity
    let boring_scene = build_boring_2880x1800_scene(1_000)?;
    let (gpu_boring, _) = gpu.render_to_offscreen_texture(&boring_scene)?;
    let cpu_boring = cpu.render_frame(&boring_scene)?;
    let boring_mad = mean_abs_channel_diff(&gpu_boring.rgba_pixels, &cpu_boring.rgba_pixels);
    eprintln!("[metal_renderer] 2880x1800 Boring parity MAD = {boring_mad:.3} / 255");
    assert!(
        boring_mad < 2.5,
        "Boring 2880x1800 GPU vs CPU MAD too high: {boring_mad:.3}"
    );

    Ok(())
}

#[test]
fn metal_renderer_benchmarks_60_warm_2880x1800_frames_under_2ms() -> TestResult {
    let mut gpu = MetalSceneRenderer::new()?;
    let mut scene = build_fun_ancient_temple_2880x1800_scene(2_000)?;
    let mut history = FpsHistory::new();
    for _ in 0..60 {
        history.record(0.5, 8.333_333);
    }
    append_fps_overlay(
        &mut scene,
        f64::from(DEFAULT_CAPTURE_WIDTH),
        f64::from(DEFAULT_CAPTURE_HEIGHT),
        &history,
    );

    // Warm up pipeline, offscreen texture, and text/sprite GPU atlases.
    for _ in 0..5 {
        let _ = gpu.render_to_offscreen_texture_no_readback(&scene)?;
    }

    let mut encode_ms_samples = Vec::with_capacity(60);
    let mut gpu_hw_ms_samples = Vec::with_capacity(60);
    let mut draw_calls = 0usize;

    for _ in 0..60 {
        let t = gpu.render_to_offscreen_texture_no_readback(&scene)?;
        encode_ms_samples.push((t.encode_submit_us as f64) / 1000.0);
        if let Some(hw_ms) = t.gpu_hardware_ms {
            gpu_hw_ms_samples.push(f64::from(hw_ms));
        }
        draw_calls = t.draw_calls;
    }

    encode_ms_samples.sort_by(f64::total_cmp);
    gpu_hw_ms_samples.sort_by(f64::total_cmp);

    let enc_min = encode_ms_samples[0];
    let enc_med = encode_ms_samples[encode_ms_samples.len() / 2];
    let enc_p95 = encode_ms_samples[(encode_ms_samples.len() * 95) / 100];

    let (hw_min, hw_med, hw_p95) = if gpu_hw_ms_samples.is_empty() {
        (0.0, 0.0, 0.0)
    } else {
        (
            gpu_hw_ms_samples[0],
            gpu_hw_ms_samples[gpu_hw_ms_samples.len() / 2],
            gpu_hw_ms_samples[(gpu_hw_ms_samples.len() * 95) / 100],
        )
    };

    eprintln!(
        "[metal_renderer BENCH 2880x1800 x60 on {}] draw_calls={draw_calls} | CPU encode+submit min={enc_min:.3}ms median={enc_med:.3}ms p95={enc_p95:.3}ms | GPU hw min={hw_min:.3}ms median={hw_med:.3}ms p95={hw_p95:.3}ms",
        gpu.device_name()
    );

    let encode_budget_ms = if cfg!(debug_assertions) { 12.0 } else { 2.0 };
    assert!(
        enc_med < encode_budget_ms,
        "median CPU encode+submit {enc_med:.3}ms exceeded budget {encode_budget_ms:.1}ms"
    );
    assert!(
        !gpu_hw_ms_samples.is_empty(),
        "expected hardware GPU timings from MTLCommandBuffer"
    );

    Ok(())
}

#[test]
fn metal_renderer_handles_120_frames_resizes_and_bounded_atlas_eviction() -> TestResult {
    let mut gpu = MetalSceneRenderer::new()?;

    // 1. Clean resize transitions + 120 consecutive frames (autorelease pool & texture recreation).
    let dims = [
        (1440u32, 900u32, 2.0f64),
        (1024, 640, 2.0),
        (800, 600, 1.0),
        (1440, 900, 2.0),
    ];
    for frame_idx in 0..120u64 {
        let (w, h, scale) = dims[(frame_idx as usize / 30) % dims.len()];
        let mut scene = RenderScene::new(
            w,
            h,
            scale,
            ColorRgba::rgb(18, 20, 26),
            "ancient-temple",
            ChromeStyle::Pixel,
        );
        scene.push_quad(SceneQuad::v16_frame(
            "panel",
            Rect::new(20.0, 20.0, f64::from(w) - 40.0, f64::from(h) - 40.0),
            ColorRgba::rgb(28, 24, 22),
            ColorRgba::rgb(180, 130, 72),
            true,
        ));
        scene.push_text(SceneText::new(
            "counter",
            Rect::new(40.0, 40.0, 220.0, 28.0),
            format!("Frame #{frame_idx:03}"),
            14.0,
            true,
            ColorRgba::rgb(240, 235, 220),
            TextAlign::Left,
        ));
        let _ = gpu.render_to_offscreen_texture_no_readback(&scene)?;
    }

    // 2. Dynamic numeric UI strings must reuse cached per-grapheme tiles with ZERO atlas resets (`A4.3`).
    for batch in 0..24u32 {
        let mut scene = RenderScene::new(
            640,
            400,
            1.0,
            ColorRgba::rgb(10, 12, 16),
            "slate-dark",
            ChromeStyle::Minimal,
        );
        for row in 0..100u32 {
            let id = batch * 100 + row;
            scene.push_text(SceneText::new(
                format!("t{id}"),
                Rect::new(8.0, f64::from((row % 20) * 18), 320.0, 18.0),
                format!("Eviction stress line #{id:05} [ok]"),
                12.0,
                false,
                ColorRgba::rgb(230, 230, 230),
                TextAlign::Left,
            ));
        }
        let _ = gpu.render_to_offscreen_texture_no_readback(&scene)?;
    }

    let steady_stats = gpu.stats();
    assert_eq!(
        steady_stats.text_atlas_resets, 0,
        "2,400 dynamic numeric UI strings must reuse cached graphemes with 0 atlas resets"
    );
    assert!(
        steady_stats.text_atlas_entries < 128,
        "expected <128 cached grapheme tiles after 2,400 dynamic numeric strings, got {}",
        steady_stats.text_atlas_entries
    );

    // 3. Bounded text atlas eviction (> 2048 unique (style, grapheme) pairs triggers non-blocking shelf-LRU eviction).
    // Use a wide unclipped rect so every grapheme in `alphabet` (78 chars) enters the atlas
    // across 36 distinct font sizes (78 * 36 = 2,808 > 2,048).
    let alphabet =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*()-_=+[]{}";
    for size_step in 0..36u32 {
        let mut scene = RenderScene::new(
            1600,
            400,
            1.0,
            ColorRgba::rgb(10, 12, 16),
            "slate-dark",
            ChromeStyle::Minimal,
        );
        scene.push_text(SceneText::new(
            format!("sz{size_step}"),
            Rect::new(8.0, 8.0, 1580.0, 48.0),
            alphabet,
            10.0 + f64::from(size_step) * 0.5,
            size_step % 2 == 1,
            ColorRgba::rgb(230, 230, 230),
            TextAlign::Left,
        ));
        let _ = gpu.render_to_offscreen_texture_no_readback(&scene)?;
    }

    let stats = gpu.stats();
    assert!(
        stats.text_atlas_evictions > 0,
        "expected bounded text atlas to evict cleanly after >2048 unique (style, grapheme) tiles"
    );
    assert_eq!(
        stats.atlas_wait_stalls, 0,
        "non-blocking LRU/generation eviction must trigger zero waitUntilCompleted GPU stalls"
    );
    assert!(
        stats.text_atlas_entries <= 2048,
        "text atlas entry count {} exceeded bound 2048",
        stats.text_atlas_entries
    );

    // Final render after eviction must still draw crisp, non-empty glyphs and oversized dedicated sprites.
    let mut verify_scene = RenderScene::new(
        600,
        80,
        1.0,
        ColorRgba::rgb(10, 12, 16),
        "slate-dark",
        ChromeStyle::Minimal,
    );
    let wide_w = 520u32;
    let wide_h = 4u32;
    let mut wide_px = vec![0u8; (wide_w * wide_h * 4) as usize];
    for px in wide_px.as_chunks_mut::<4>().0 {
        *px = [64, 180, 255, 255];
    }
    verify_scene.push_sprite(
        SceneSprite::new(
            "wide-dedicated",
            Rect::new(10.0, 50.0, 520.0, 4.0),
            wide_w,
            wide_h,
            Arc::new(wide_px),
        )
        .with_z_layer(Z_PANEL),
    );
    verify_scene.push_text(SceneText::new(
        "post-evict",
        Rect::new(10.0, 10.0, 200.0, 30.0),
        "POST EVICT OK",
        14.0,
        true,
        ColorRgba::rgb(255, 255, 255),
        TextAlign::Left,
    ));
    let (verify_frame, _) = gpu.render_to_offscreen_texture(&verify_scene)?;
    assert_eq!(
        gpu.stats().dedicated_sprite_entries,
        1,
        "sprite wider than 512px must use dedicated MTLTexture LRU cache"
    );
    assert_eq!(
        verify_frame.pixel_at(260, 52),
        Some(ColorRgba::rgb(64, 180, 255))
    );
    let bright_px = verify_frame
        .rgba_pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] > 180 && px[1] > 180 && px[2] > 180)
        .count();
    assert!(
        bright_px > 40,
        "post-eviction glyphs must still render crisply, got {bright_px} bright pixels"
    );

    Ok(())
}

struct TempCaptureDir(PathBuf);

impl TempCaptureDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "owo-mux-metal-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempCaptureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn headless_mux_host_metal_target_renders_capture_and_matches_raster_parity() -> TestResult {
    let tmp = TempCaptureDir::new("host")?;
    let out_png = tmp.0.join("v16-metal.png");

    let mut metal_host =
        HeadlessMuxHost::new_metal(ManualClock::new(1_000))?.with_owo_home(tmp.0.clone());
    let expected_device = metal_host.target().device_name().to_owned();
    assert!(!expected_device.is_empty());
    assert_eq!(metal_host.target().backend_name(), expected_device);
    assert_ne!(metal_host.target().backend_name(), "CoreText+RGBA8");

    let req = CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(out_png.to_string_lossy().into_owned()),
        width: None,
        height: None,
        scale: Some(2.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    };
    let mut shell = BoringShell::new();
    let (scene, rects) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 1_000)?;
    let cap = metal_host.capture_scene(&req, &scene, &rects)?;
    assert_eq!((cap.width, cap.height), (2880, 1800));
    assert_eq!(
        cap.extra.get("renderer").and_then(Value::as_str),
        Some(expected_device.as_str())
    );
    let written_png = fs::read(&out_png)?;
    assert!(
        written_png.starts_with(b"\x89PNG\r\n\x1a\n") && written_png.len() > 256,
        "expected valid non-empty PNG written by Metal HeadlessMuxHost"
    );

    let png_bytes = metal_host.capture_png(&scene)?;
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n") && png_bytes.len() > 256);

    let gpu_frame = metal_host.target_mut().render_frame(&scene)?;
    let mut raster_host = HeadlessMuxHost::new_raster(ManualClock::new(1_000))?;
    let cpu_frame = raster_host.target_mut().render_frame(&scene)?;
    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad < 2.5,
        "HeadlessMuxHost Metal vs CPU raster MAD too high: {mad:.3}"
    );

    Ok(())
}

#[test]
fn metal_renderer_dynamic_ui_readouts_reuse_glyphs_with_zero_resets_and_aligned_parity()
-> TestResult {
    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;
    let bg = ColorRgba::rgb(14, 16, 22);

    // Warm up with one dynamic HUD frame covering Left, Center, and Right alignment.
    let build_hud_scene = |tick: u32| {
        let mut scene = RenderScene::new(360, 120, 2.0, bg, "slate-dark", ChromeStyle::Minimal);
        scene.push_text(SceneText::new(
            "left-fps",
            Rect::new(12.0, 12.0, 140.0, 20.0),
            format!("{} FPS", 60 + (tick % 61)),
            11.0,
            true,
            ColorRgba::rgb(74, 222, 128),
            TextAlign::Left,
        ));
        scene.push_text(SceneText::new(
            "center-timer",
            Rect::new(12.0, 44.0, 336.0, 20.0),
            format!("{:02}:{:02}.{}", (tick / 60) % 60, tick % 60, tick % 10),
            11.0,
            false,
            ColorRgba::rgb(246, 238, 220),
            TextAlign::Center,
        ));
        scene.push_text(SceneText::new(
            "right-stats",
            Rect::new(12.0, 76.0, 336.0, 20.0),
            format!(
                "CPU {:02}%  RAM {:03}M  GPU {:02}%",
                tick % 100,
                80 + (tick % 40),
                tick % 30
            ),
            10.0,
            false,
            ColorRgba::rgb(203, 213, 225),
            TextAlign::Right,
        ));
        scene
    };

    // Prime all digits 0-9 across the three styles.
    for tick in 0..10u32 {
        let _ = gpu.render_to_offscreen_texture_no_readback(&build_hud_scene(tick * 11))?;
    }
    let after_warmup = gpu.stats();

    // Render 250 distinct changing telemetry frames: ZERO new atlas entries and ZERO resets!
    for tick in 10..260u32 {
        let _ = gpu.render_to_offscreen_texture_no_readback(&build_hud_scene(tick))?;
    }
    let after_stream = gpu.stats();
    assert_eq!(
        after_stream.text_atlas_resets, 0,
        "live numeric UI readouts must trigger zero GPU text atlas resets"
    );
    assert_eq!(
        after_stream.text_atlas_entries, after_warmup.text_atlas_entries,
        "once digits/labels are cached, 250 changing numeric frames must add 0 new atlas entries"
    );

    // Verify Left, Center, and Right alignment parity against CPU CoreText rasterizer.
    let parity_scene = build_hud_scene(123);
    let (gpu_frame, _) = gpu.render_to_offscreen_texture(&parity_scene)?;
    let cpu_frame = cpu.render_frame(&parity_scene)?;
    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad < 2.5,
        "per-grapheme Left/Center/Right UI text parity MAD too high: {mad:.3}"
    );
    Ok(())
}

#[test]
fn cli_headless_capture_renderer_selection_and_verify_parity() -> TestResult {
    let tmp = TempCaptureDir::new("cli")?;
    let fake_home = tmp.0.join("home");
    let owo_home = tmp.0.join("owo-home");
    fs::create_dir_all(&fake_home)?;
    fs::create_dir_all(&owo_home)?;
    let mux_bin = env!("CARGO_BIN_EXE_owo-mux");
    let expected_device = MetalSceneRenderer::new()?.device_name().to_owned();

    let mux_cmd = || {
        let mut cmd = Command::new(mux_bin);
        cmd.arg("--owo-home")
            .arg(&owo_home)
            .env("HOME", &fake_home)
            .env("OWO_HOME", &owo_home)
            .env_remove("OWO_CTL_SOCK");
        cmd
    };

    // 1. Default (`--renderer auto`): uses live MetalSceneRenderer on Apple Silicon.
    let auto_png = tmp.0.join("auto.png");
    let auto_out = mux_cmd()
        .arg("--headless-capture")
        .arg(&auto_png)
        .output()?;
    assert!(
        auto_out.status.success(),
        "default --headless-capture failed: {}",
        String::from_utf8_lossy(&auto_out.stderr)
    );
    let auto_json: Value = serde_json::from_slice(&auto_out.stdout)?;
    assert_eq!(
        auto_json.get("renderer").and_then(Value::as_str),
        Some(expected_device.as_str())
    );
    assert!(fs::read(&auto_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));

    // 2. Explicit `--renderer metal --verify-parity`: runs Metal GPU + CPU parity check.
    let metal_png = tmp.0.join("metal.png");
    let metal_out = mux_cmd()
        .arg("--headless-capture")
        .arg(&metal_png)
        .arg("--renderer")
        .arg("metal")
        .arg("--biome")
        .arg("ancient-temple")
        .arg("--verify-parity")
        .output()?;
    assert!(
        metal_out.status.success(),
        "--renderer metal --verify-parity failed: {}",
        String::from_utf8_lossy(&metal_out.stderr)
    );
    let metal_json: Value = serde_json::from_slice(&metal_out.stdout)?;
    assert_eq!(
        metal_json.get("renderer").and_then(Value::as_str),
        Some(expected_device.as_str())
    );
    let parity_mad = metal_json
        .get("parity_mad")
        .and_then(Value::as_f64)
        .ok_or("missing parity_mad in --verify-parity JSON output")?;
    assert!(
        parity_mad.is_finite() && parity_mad < 3.0,
        "expected Metal vs CPU parity_mad < 3.0, got {parity_mad}"
    );
    assert!(fs::read(&metal_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));

    // 3. Explicit `--renderer raster` and `--renderer=cpu`: forces CPU SceneRasterTarget.
    let raster_png = tmp.0.join("raster.png");
    let raster_out = mux_cmd()
        .arg("--headless-capture")
        .arg(&raster_png)
        .arg("--renderer")
        .arg("raster")
        .output()?;
    assert!(
        raster_out.status.success(),
        "--renderer raster failed: {}",
        String::from_utf8_lossy(&raster_out.stderr)
    );
    let raster_json: Value = serde_json::from_slice(&raster_out.stdout)?;
    assert_eq!(
        raster_json.get("renderer").and_then(Value::as_str),
        Some("CoreText+RGBA8")
    );

    let cpu_png = tmp.0.join("cpu.png");
    let cpu_out = mux_cmd()
        .arg("--headless-capture")
        .arg(&cpu_png)
        .arg("--renderer=cpu")
        .output()?;
    assert!(
        cpu_out.status.success(),
        "--renderer=cpu failed: {}",
        String::from_utf8_lossy(&cpu_out.stderr)
    );
    let cpu_json: Value = serde_json::from_slice(&cpu_out.stdout)?;
    assert_eq!(
        cpu_json.get("renderer").and_then(Value::as_str),
        Some("CoreText+RGBA8")
    );

    // 4. Invalid `--renderer` and conflicting `--verify-parity --renderer=cpu` fail cleanly.
    let bad_renderer = mux_cmd()
        .arg("--headless-capture")
        .arg(tmp.0.join("bad.png"))
        .arg("--renderer")
        .arg("vulkan")
        .output()?;
    assert!(!bad_renderer.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_renderer.stderr);
    assert!(
        bad_stderr.contains("invalid --renderer"),
        "expected clean --renderer parse error, got: {bad_stderr}"
    );

    let bad_parity = mux_cmd()
        .arg("--headless-capture")
        .arg(tmp.0.join("bad-parity.png"))
        .arg("--renderer=cpu")
        .arg("--verify-parity")
        .output()?;
    assert!(!bad_parity.status.success());

    Ok(())
}

#[test]
fn metal_renderer_zero_stalls_over_2500_unicode_cjk_emoji_and_ring_buffers() -> TestResult {
    use owo_mux::render_target::{CellGridStyle, UnderlineStyle};

    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;
    let bg = ColorRgba::rgb(12, 14, 20);
    let fg = ColorRgba::rgb(236, 240, 248);
    let style = CellGridStyle::new(8.06);

    // 1. Stream >2,500 distinct Unicode/CJK/emoji glyphs (2,560 CJK + 80 color emoji = 2,640)
    // across 33 frames without triggering a single blocking waitUntilCompleted atlas stall.
    let mut cjk_cp: u32 = 0x4E00;
    let emoji_pool: Vec<char> = (0x1F300u32..0x1F350u32)
        .filter_map(char::from_u32)
        .collect();
    for frame_idx in 0..33usize {
        let mut scene = RenderScene::new(1400, 96, 2.0, bg, "clean-studio", ChromeStyle::Minimal);
        let mut cjk_line = String::with_capacity(80 * 3);
        for _ in 0..80 {
            if let Some(ch) = char::from_u32(cjk_cp) {
                cjk_line.push(ch);
            }
            cjk_cp += 1;
        }
        scene.push_text(SceneText::cell_grid(
            format!("cjk_{frame_idx}"),
            Rect::new(8.0, 8.0, 1380.0, 22.0),
            cjk_line,
            13.0,
            false,
            fg,
            style,
        ));
        let mut emoji_line = String::new();
        for k in 0..8usize {
            let e = emoji_pool[(frame_idx * 3 + k) % emoji_pool.len()];
            emoji_line.push(e);
            emoji_line.push(' ');
        }
        scene.push_text(SceneText::cell_grid(
            format!("emoji_{frame_idx}"),
            Rect::new(8.0, 40.0, 1380.0, 22.0),
            emoji_line,
            13.0,
            false,
            fg,
            style,
        ));
        let _ = gpu.render_to_offscreen_texture_no_readback(&scene)?;
    }

    let stress_stats = gpu.stats();
    assert_eq!(
        stress_stats.atlas_wait_stalls, 0,
        "2,640 distinct CJK + emoji glyphs must trigger zero waitUntilCompleted atlas stalls"
    );
    assert!(
        stress_stats.text_atlas_evictions > 0,
        "expected non-blocking LRU/generation eviction once >2,048 distinct glyphs were cached"
    );
    assert!(
        stress_stats.text_atlas_entries <= 2048,
        "monochrome text atlas entries {} exceeded bound 2048",
        stress_stats.text_atlas_entries
    );
    assert!(
        stress_stats.color_text_atlas_entries > 0 && stress_stats.color_text_atlas_entries <= 512,
        "color emoji atlas entries {} out of expected bounded range (1..=512)",
        stress_stats.color_text_atlas_entries
    );

    // 2. Triple-buffered ring MTLBuffers: 60 steady-state frames must perform zero new buffer allocs.
    let steady_scene = build_boring_2880x1800_scene(3_000)?;
    for _ in 0..4 {
        let _ = gpu.render_to_offscreen_texture_no_readback(&steady_scene)?;
    }
    let allocs_before = gpu.stats().frame_buffer_allocations;
    for _ in 0..60 {
        let _ = gpu.render_to_offscreen_texture_no_readback(&steady_scene)?;
    }
    let allocs_after = gpu.stats().frame_buffer_allocations;
    assert_eq!(
        allocs_before, allocs_after,
        "steady-state 60 frames must reuse triple-buffered ring MTLBuffers with 0 new allocations (before={allocs_before}, after={allocs_after})"
    );
    assert!(
        allocs_after <= 6,
        "ring buffer allocations should stay tiny across warmup + growth, got {allocs_after}"
    );

    // 3. Final mixed verification scene after heavy eviction: ASCII + CJK + Emoji + Curly underline.
    let mut final_scene = RenderScene::new(420, 80, 2.0, bg, "clean-studio", ChromeStyle::Minimal);
    final_scene.push_text(SceneText::cell_grid(
        "post_stress",
        Rect::new(12.0, 16.0, 396.0, 22.0),
        "OK 中文 🔥 🚀 🦀",
        13.0,
        false,
        fg,
        style
            .with_underline_style(UnderlineStyle::Curly)
            .with_underline_color(Some(ColorRgba::rgb(255, 80, 80))),
    ));
    let (gpu_frame, _) = gpu.render_to_offscreen_texture(&final_scene)?;
    let cpu_frame = cpu.render_frame(&final_scene)?;
    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 3.0,
        "post-eviction mixed CJK/emoji/undercurl GPU vs CPU parity drifted: MAD={mad:.3}"
    );

    Ok(())
}

#[test]
fn gamma_corrected_text_blending_boosts_dark_mode_and_preserves_metal_cpu_parity() -> TestResult {
    use owo_mux::render_target::{CellGridStyle, gamma_correct_text_mask};

    // Endpoints stay exact (zero background bleed, exact solid strokes).
    assert_eq!(
        gamma_correct_text_mask(0.0, ColorRgba::rgb(255, 255, 255)),
        0.0
    );
    assert_eq!(
        gamma_correct_text_mask(1.0, ColorRgba::rgb(255, 255, 255)),
        1.0
    );
    assert_eq!(gamma_correct_text_mask(0.0, ColorRgba::rgb(0, 0, 0)), 0.0);
    assert_eq!(gamma_correct_text_mask(1.0, ColorRgba::rgb(0, 0, 0)), 1.0);

    // Light text on dark boosts mid-coverage stems; dark text on light avoids over-thickening.
    let light_mid = gamma_correct_text_mask(0.5, ColorRgba::rgb(245, 248, 255));
    let dark_mid = gamma_correct_text_mask(0.5, ColorRgba::rgb(16, 20, 28));
    assert!(
        light_mid > 0.62 && light_mid < 0.76,
        "light-on-dark gamma-1.8 mid coverage should be ~0.68, got {light_mid:.3}"
    );
    assert!(
        dark_mid > 0.24 && dark_mid < 0.38,
        "dark-on-light gamma-1.8 mid coverage should be ~0.32, got {dark_mid:.3}"
    );

    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;

    // Verify both dark-mode and light-mode scenes achieve tight Metal vs CPU parity.
    for (label, bg, fg) in [
        (
            "dark",
            ColorRgba::rgb(13, 17, 23),
            ColorRgba::rgb(230, 237, 243),
        ),
        (
            "light",
            ColorRgba::rgb(248, 250, 252),
            ColorRgba::rgb(15, 23, 42),
        ),
    ] {
        let mut scene = RenderScene::new(360, 72, 2.0, bg, "clean-studio", ChromeStyle::Minimal);
        scene.push_text(SceneText::cell_grid(
            "gamma_sample",
            Rect::new(16.0, 16.0, 328.0, 21.0),
            "fn main() -> Result<(), Error> { a != b }",
            13.0,
            false,
            fg,
            CellGridStyle::new(8.0),
        ));
        let (gpu_frame, _) = gpu.render_to_offscreen_texture(&scene)?;
        let cpu_frame = cpu.render_frame(&scene)?;
        let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
        assert!(
            mad <= 2.5,
            "{label}-mode gamma-corrected text parity drifted: MAD={mad:.3}"
        );
    }
    Ok(())
}

#[test]
fn cursor_blink_dec_12_and_selection_foreground_contrast() -> TestResult {
    use owo_mux::render_target::wcag_contrast_ratio;

    let mut shell = BoringShell::new();
    let _ = shell.select_biome("slate-dark");
    // Focus terminal viewport and enable DEC ?12h blinking cursor.
    shell.terminal_mut().feed_bytes(b"\x1b[?12hhello world");
    assert!(
        shell.terminal().with_vt(|vt| vt.cursor()).blinking,
        "DEC ?12h must set CursorState.blinking = true"
    );
    assert!(
        shell.has_blinking_terminal_cursor(),
        "focused live terminal with DEC ?12h must report blinking cursor for FramePacer"
    );

    // Deterministic Clock blink: visible at t=0, hidden at t=500ms, visible again at t=1000ms.
    let (scene_on_0, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 0)?;
    let (scene_off_500, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 500)?;
    let (scene_on_1000, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 1000)?;
    assert!(
        scene_on_0.quads.iter().any(|q| q.id == "terminal_cursor"),
        "blinking cursor must be visible at t=0ms"
    );
    assert!(
        !scene_off_500
            .quads
            .iter()
            .any(|q| q.id == "terminal_cursor"),
        "blinking cursor must hide during off-phase at t=500ms"
    );
    assert!(
        scene_on_1000
            .quads
            .iter()
            .any(|q| q.id == "terminal_cursor"),
        "blinking cursor must reappear at t=1000ms"
    );

    // Recent typing/PTY activity holds the blinking cursor steady for 500 ms before hiding.
    shell.record_cursor_activity(450);
    let (scene_active_500, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 500)?;
    let (scene_idle_950, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 950)?;
    assert!(
        scene_active_500
            .quads
            .iter()
            .any(|q| q.id == "terminal_cursor"),
        "recent cursor activity at t=450ms must keep cursor steadily visible at t=500ms"
    );
    assert!(
        !scene_idle_950
            .quads
            .iter()
            .any(|q| q.id == "terminal_cursor"),
        "blinking cursor must hide 500ms after last activity (t=950ms)"
    );

    // Window blur stops 2 Hz blink wakeups so unfocused windows never spin at idle.
    let _ = shell.on_window_blur();
    assert!(
        !shell.has_blinking_terminal_cursor(),
        "unfocused window must disable cursor blink wakeups"
    );
    let _ = shell.on_window_focus();
    assert!(
        shell.has_blinking_terminal_cursor(),
        "refocused window with DEC ?12h must resume cursor blink"
    );

    // Reduce motion disables blink wakeups and keeps cursor steady.
    shell.set_reduce_motion(true, 1000);
    assert!(
        !shell.has_blinking_terminal_cursor(),
        "display.reduce_motion must suppress cursor blink wakeups"
    );
    let (scene_rm_500, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 500)?;
    assert!(
        scene_rm_500.quads.iter().any(|q| q.id == "terminal_cursor"),
        "reduce_motion must keep cursor steadily visible at t=500ms"
    );
    shell.set_reduce_motion(false, 1000);

    // DEC ?12l turns off cursor blinking -> zero idle wakeups & steady cursor at t=500ms.
    shell.terminal_mut().feed_bytes(b"\x1b[?12l");
    assert!(!shell.terminal().with_vt(|vt| vt.cursor()).blinking);
    assert!(!shell.has_blinking_terminal_cursor());
    let (scene_steady_500, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 500)?;
    assert!(
        scene_steady_500
            .quads
            .iter()
            .any(|q| q.id == "terminal_cursor"),
        "DEC ?12l steady cursor must stay visible at t=500ms"
    );

    // Selection foreground contrast across default dark, mid-gray rgb(138,138,138), and teal rgb(0,180,160) backgrounds.
    let cases: &[(&str, &[u8], Option<ColorRgba>)] = &[
        (
            "SELECTED_CYAN",
            b"\x1b[2J\x1b[1;1H\x1b[38;2;56;189;248mSELECTED_CYAN\x1b[0m",
            None,
        ),
        (
            "MIDGRAY_CELL",
            b"\x1b[2J\x1b[1;1H\x1b[38;2;138;138;138;48;2;138;138;138mMIDGRAY_CELL\x1b[0m",
            Some(ColorRgba::rgb(138, 138, 138)),
        ),
        (
            "TEAL_CELL",
            b"\x1b[2J\x1b[1;1H\x1b[38;2;0;180;160;48;2;0;180;160mTEAL_CELL\x1b[0m",
            Some(ColorRgba::rgb(0, 180, 160)),
        ),
    ];
    for &(marker, seq, explicit_bg) in cases {
        shell.terminal_mut().feed_bytes(seq);
        let _ = shell.terminal_mut().surface_mut().select_all();
        let (sel_scene, _) =
            shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 0)?;
        let sel_quad = sel_scene
            .quads
            .iter()
            .find(|q| q.id == "terminal_sel_0")
            .ok_or("missing terminal_sel_0 quad")?;
        let sel_text = sel_scene
            .texts
            .iter()
            .find(|t| t.display_text().contains(marker))
            .ok_or("missing selected marker text run")?;
        let bg_base = explicit_bg.unwrap_or_else(|| {
            sel_scene
                .quads
                .iter()
                .find(|q| q.id == "terminal_main_frame")
                .map_or(ColorRgba::rgb(13, 17, 23), |q| q.color)
        });
        let sa = f64::from(sel_quad.color.a) / 255.0;
        let blended_bg = ColorRgba::rgb(
            (f64::from(sel_quad.color.r) * sa + f64::from(bg_base.r) * (1.0 - sa)).round() as u8,
            (f64::from(sel_quad.color.g) * sa + f64::from(bg_base.g) * (1.0 - sa)).round() as u8,
            (f64::from(sel_quad.color.b) * sa + f64::from(bg_base.b) * (1.0 - sa)).round() as u8,
        );
        let ratio = wcag_contrast_ratio(sel_text.color, blended_bg);
        assert!(
            ratio >= 4.5,
            "{marker}: selected fg {:?} over selection bg {:?} must meet WCAG AA >= 4.5 (got {ratio:.2})",
            sel_text.color,
            blended_bg
        );
    }
    Ok(())
}

fn b64_encode_test(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn make_gradient_rgba(w: u32, h: u32, alpha: u8) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let r = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let b = 220u8.saturating_sub((((x + y) * 120) / (w + h).max(1)) as u8);
            rgba.extend_from_slice(&[r, g, b, alpha]);
        }
    }
    rgba
}

#[test]
fn kitty_graphics_png_rgba_alpha_crop_zorder_scroll_placeholders_animation_clear_and_parity()
-> TestResult {
    use owo_mux::headless::encode_rgba_png;
    use owo_mux::palette::PaletteRegistry;
    use owo_mux::render_target::{RenderedFrame, Z_CHROME_ORNAMENT, Z_MODAL_SCRIM};
    use owo_mux::terminal_workspace::TerminalSession;

    let theme = PaletteRegistry::new().resolve("slate-dark");
    let pane_rect = Rect::new(0.0, 0.0, 640.0, 320.0);
    let mut term = TerminalSession::new("kitty-354", 64, 12)?;
    term.feed_bytes(b"\x1b[2J\x1b[H\x1b[?25l");

    // 1. Hostile file-medium (`t=f`) transmission must be rejected by sandbox.
    let hostile_path = b64_encode_test(b"/etc/passwd");
    let hostile_seq = format!("\x1b_Ga=T,f=32,t=f,s=1,v=1,i=99;{hostile_path}\x1b\\");
    term.feed_bytes(hostile_seq.as_bytes());
    assert!(
        term.with_vt(|vt| vt.image_placements().is_empty()),
        "file-medium Kitty graphics transmission must remain blocked"
    );

    // 2. Inline PNG (`f=100`) encoded via pure-Rust encoder (48x42 gradient) placed at row 0, col 2.
    let png_rgba = make_gradient_rgba(48, 42, 255);
    let png_bytes = encode_rgba_png(48, 42, &png_rgba)?;
    let b64_png = b64_encode_test(&png_bytes);
    let cmd_png = format!("\x1b[1;3H\x1b_Ga=T,f=100,i=1,p=1,c=6,r=2,z=5;{b64_png}\x1b\\");
    term.feed_bytes(cmd_png.as_bytes());

    // 3. Raw RGBA (`f=32`) with semi-transparent alpha (a=128) placed at row 0, col 12.
    let alpha_rgba = [255u8, 64, 192, 128].repeat(16 * 16);
    let b64_alpha = b64_encode_test(&alpha_rgba);
    let cmd_alpha =
        format!("\x1b[1;13H\x1b_Ga=T,f=32,s=16,v=16,i=2,p=2,c=4,r=2,z=2;{b64_alpha}\x1b\\");
    term.feed_bytes(cmd_alpha.as_bytes());

    // 4. Raw RGB (`f=24`, 4x4 4-quadrant color block) cropped to bottom-right quadrant (x=2,y=2,w=2,h=2 -> pure blue).
    let mut quad_rgb = Vec::with_capacity(4 * 4 * 3);
    for y in 0..4u32 {
        for x in 0..4u32 {
            let rgb = match (x >= 2, y >= 2) {
                (false, false) => [255, 0, 0],
                (true, false) => [0, 255, 0],
                (false, true) => [255, 255, 0],
                (true, true) => [20, 140, 255],
            };
            quad_rgb.extend_from_slice(&rgb);
        }
    }
    let b64_quad = b64_encode_test(&quad_rgb);
    let cmd_crop = format!(
        "\x1b[1;21H\x1b_Ga=T,f=24,s=4,v=4,x=2,y=2,w=2,h=2,i=3,p=3,c=4,r=2,z=3;{b64_quad}\x1b\\"
    );
    term.feed_bytes(cmd_crop.as_bytes());

    // 5. Z-order comparison on row 4:
    //    - cols 2..8: red image z=-1 (BelowText) with bright white text "BELOW" -> text stays visible!
    //    - cols 12..18: solid green image z=10 (AboveText) with bright white text "ABOVE" -> image covers text!
    //    - cols 22..28: yellow image z=-1_100_000_000 (BelowBackground) with explicit blue bg on cols 25..28 ->
    //      default-bg cols 22..24 show yellow image, explicit-bg cols 25..27 occlude yellow image!
    let red_px = [220u8, 20, 30, 255].repeat(8 * 8);
    let green_px = [20u8, 220, 60, 255].repeat(8 * 8);
    let yellow_px = [240u8, 210, 20, 255].repeat(8 * 8);
    let cmd_below = format!(
        "\x1b[5;3H\x1b[38;2;255;255;255mBELOW\x1b[0m\x1b[5;3H\x1b_Ga=T,f=32,s=8,v=8,i=4,p=4,c=6,r=1,z=-1;{}\x1b\\",
        b64_encode_test(&red_px)
    );
    let cmd_above = format!(
        "\x1b[5;13H\x1b[38;2;255;255;255mABOVE\x1b[0m\x1b[5;13H\x1b_Ga=T,f=32,s=8,v=8,i=5,p=5,c=6,r=1,z=10;{}\x1b\\",
        b64_encode_test(&green_px)
    );
    let cmd_below_bg = format!(
        "\x1b[5;26H\x1b[48;2;25;45;140m   \x1b[0m\x1b[5;23H\x1b_Ga=T,f=32,s=8,v=8,i=7,p=7,c=6,r=1,z=-1100000000;{}\x1b\\",
        b64_encode_test(&yellow_px)
    );
    term.feed_bytes(cmd_below.as_bytes());
    term.feed_bytes(cmd_above.as_bytes());
    term.feed_bytes(cmd_below_bg.as_bytes());

    // 6. Unicode placeholder virtual placement (`U=1`, cyan 8x8 image) on row 7, cols 2..4.
    let cyan_px = [0u8, 210, 240, 255].repeat(8 * 8);
    let cmd_virt = format!(
        "\x1b_Ga=T,U=1,f=32,s=8,v=8,i=6,c=2,r=1;{}\x1b\\\x1b[8;3H\x1b[38;5;6m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}\x1b[0m",
        b64_encode_test(&cyan_px)
    );
    term.feed_bytes(cmd_virt.as_bytes());
    // Add crisp captions next to each fixture for visual inspection (never overlapping test cells).
    term.feed_bytes(
        b"\x1b[3;3H\x1b[38;2;160;175;195mPNG(f=100) Alpha    Crop(f=24)\x1b[0m\
          \x1b[6;3H\x1b[38;2;160;175;195mz=-1 Below z=+10 Above z<<0 BelowBg\x1b[0m\
          \x1b[8;7H\x1b[38;2;160;175;195m<- U+10EEEE Unicode placeholder (U=1)\x1b[0m",
    );

    // Render full scene in both Metal GPU and CPU SceneRasterTarget at 2x Retina scale.
    let render_pane = |t: &TerminalSession,
                       gpu: &mut MetalSceneRenderer,
                       cpu: &mut SceneRasterTarget,
                       with_overlays: bool|
     -> Result<
        (RenderScene, RenderedFrame, RenderedFrame),
        Box<dyn std::error::Error>,
    > {
        let mut scene = RenderScene::new(
            640,
            320,
            2.0,
            theme.tokens.bg,
            "clean-studio",
            ChromeStyle::Minimal,
        );
        let mut hits = Vec::new();
        t.append_terminal_scene_with_options(
            pane_rect,
            &theme,
            owo_mux::terminal_workspace::TerminalRenderOptions {
                viewport_focused: true,
                cursor_blink_visible: true,
                empty_placeholder: None,
            },
            &mut scene,
            &mut hits,
        );
        if with_overlays {
            // Fun ornament at z=25 and modal scrim at Z_MODAL_SCRIM (40) overlapping top-left image.
            scene.push_quad(
                SceneQuad::new(
                    "fun_ornament_z25",
                    "ornament",
                    32.0,
                    18.0,
                    12.0,
                    12.0,
                    ColorRgba::rgb(255, 220, 0),
                )
                .with_z_layer(25),
            );
            scene.push_quad(
                SceneQuad::new(
                    "modal_scrim_test",
                    "scrim",
                    48.0,
                    18.0,
                    12.0,
                    12.0,
                    ColorRgba::rgba(10, 10, 20, 200),
                )
                .with_z_layer(Z_MODAL_SCRIM),
            );
            const {
                assert!(25 > Z_CHROME_ORNAMENT && Z_MODAL_SCRIM > 25);
            }
        }
        let (gpu_frame, _) = gpu.render_to_offscreen_texture(&scene)?;
        let cpu_frame = cpu.render_frame(&scene)?;
        Ok((scene, gpu_frame, cpu_frame))
    };

    let mut gpu = MetalSceneRenderer::new()?;
    let mut cpu = SceneRasterTarget::new()?;
    let (scene, gpu_frame, cpu_frame) = render_pane(&term, &mut gpu, &mut cpu, true)?;

    assert!(
        scene.sprites.len() >= 6,
        "expected >=6 Kitty graphics sprites in RenderScene, got {}",
        scene.sprites.len()
    );
    // Verify U+10EEEE Unicode placeholder never leaks into SceneText runs.
    assert!(
        scene
            .texts
            .iter()
            .all(|t| !t.display_text().contains('\u{10EEEE}')),
        "U+10EEEE placeholder codepoint must be suppressed from visible text runs"
    );

    let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels);
    assert!(
        mad <= 3.0,
        "Kitty graphics Metal vs CPU parity drifted: MAD={mad:.3}"
    );

    // Optional proof PNG export for tools/proof/proof.py.
    if let Ok(path) = std::env::var("OWO_PROOF_KITTY_PNG") {
        let (_, proof_gpu, _) = render_pane(&term, &mut gpu, &mut cpu, false)?;
        let png = encode_rgba_png(proof_gpu.width, proof_gpu.height, &proof_gpu.rgba_pixels)?;
        std::fs::write(path, png)?;
    }

    // Check pixel fidelity on both Metal and CPU frames:
    // Grid origin inside pane_rect (0,0,640,320): FRAME_CONTENT_INSET(2) + TERM_PAD_X(16) = 18pt -> 36px @ 2x;
    // y: FRAME_CONTENT_INSET(2) + TERM_PAD_Y(14) = 16pt -> 32px @ 2x; cell = 16x42px @ 2x.
    let cell_px_x = |col: u32| 36 + col * 16;
    let cell_px_y = |row: u32| 32 + row * 42;

    for (label, frame) in [("Metal", &gpu_frame), ("CPU", &cpu_frame)] {
        // Fun ornament at (32pt..44pt, 18pt..30pt) -> (64..88, 36..60) must sit ABOVE Kitty PNG image!
        let orn_px = frame.pixel_at(72, 46).ok_or("missing ornament pixel")?;
        assert!(
            orn_px.r > 230 && orn_px.g > 200 && orn_px.b < 30,
            "{label}: z=25 Fun ornament must composite above Kitty image, got {orn_px:?}"
        );
        // Modal scrim at (48pt..60pt, 18pt..30pt) -> (96..120, 36..60) must darken image below it!
        let scrim_px = frame.pixel_at(106, 46).ok_or("missing scrim pixel")?;
        assert!(
            scrim_px.r < 90 && scrim_px.g < 90 && scrim_px.b < 90,
            "{label}: Z_MODAL_SCRIM must composite above Kitty image, got {scrim_px:?}"
        );

        // Semi-transparent alpha image at col 12..16, row 0..2: pink blended over dark term_bg.
        let alpha_px = frame
            .pixel_at(cell_px_x(13) + 4, cell_px_y(0) + 16)
            .ok_or("missing alpha pixel")?;
        assert!(
            alpha_px.r > 100 && alpha_px.r < 210 && alpha_px.b > 80 && alpha_px.b < 180,
            "{label}: semi-transparent Kitty RGBA must alpha-blend cleanly, got {alpha_px:?}"
        );

        // Cropped bottom-right quadrant of RGB image at col 20..24: must be pure blue (20, 140, 255).
        let crop_px = frame
            .pixel_at(cell_px_x(21) + 4, cell_px_y(0) + 16)
            .ok_or("missing crop pixel")?;
        assert!(
            crop_px.b > 230 && crop_px.r < 40 && crop_px.g > 110 && crop_px.g < 170,
            "{label}: cropped Kitty RGB quadrant must sample blue (20,140,255), got {crop_px:?}"
        );

        // BelowText (row 4, col 2..7): red image background + white text strokes visible!
        let mut white_below = 0usize;
        let mut red_below = 0usize;
        for y in cell_px_y(4)..cell_px_y(5) {
            for x in cell_px_x(2)..cell_px_x(7) {
                if let Some(px) = frame.pixel_at(x, y) {
                    if px.r > 200 && px.g > 200 && px.b > 200 {
                        white_below += 1;
                    } else if px.r > 180 && px.g < 60 && px.b < 60 {
                        red_below += 1;
                    }
                }
            }
        }
        assert!(
            white_below > 40 && red_below > 200,
            "{label}: BelowText placement must show white text ({white_below}) over red image ({red_below})"
        );

        // AboveText (row 4, col 12..17): solid green image completely covers white text!
        let mut white_above = 0usize;
        let mut green_above = 0usize;
        for y in cell_px_y(4)..cell_px_y(5) {
            for x in cell_px_x(12)..cell_px_x(17) {
                if let Some(px) = frame.pixel_at(x, y) {
                    if px.r > 200 && px.g > 200 && px.b > 200 {
                        white_above += 1;
                    } else if px.g > 180 && px.r < 60 && px.b < 90 {
                        green_above += 1;
                    }
                }
            }
        }
        assert_eq!(
            white_above, 0,
            "{label}: opaque AboveText placement must occlude text underneath"
        );
        assert!(
            green_above > 500,
            "{label}: opaque AboveText placement must draw green image ({green_above})"
        );

        // BelowBackground (row 4, col 22..25 default bg shows yellow; col 25..28 explicit blue bg occludes yellow!).
        let bbg_default = frame
            .pixel_at(cell_px_x(23) + 4, cell_px_y(4) + 20)
            .ok_or("missing BelowBackground default-bg pixel")?;
        assert!(
            bbg_default.r > 200 && bbg_default.g > 180 && bbg_default.b < 60,
            "{label}: BelowBackground image must show through default-bg cell, got {bbg_default:?}"
        );
        let bbg_occluded = frame
            .pixel_at(cell_px_x(26) + 4, cell_px_y(4) + 20)
            .ok_or("missing BelowBackground explicit-bg pixel")?;
        assert!(
            bbg_occluded.b > 110 && bbg_occluded.r < 60,
            "{label}: explicit cell background must occlude BelowBackground image, got {bbg_occluded:?}"
        );

        // Unicode placeholder virtual placement (row 7, col 2..4): cyan pixels rendered!
        let mut cyan_virt = 0usize;
        for y in cell_px_y(7)..cell_px_y(8) {
            for x in cell_px_x(2)..cell_px_x(4) {
                if let Some(px) = frame.pixel_at(x, y) {
                    if px.b > 200 && px.g > 180 && px.r < 40 {
                        cyan_virt += 1;
                    }
                }
            }
        }
        assert!(
            cyan_virt > 100,
            "{label}: Unicode placeholder virtual placement must render cyan pixels ({cyan_virt})"
        );
    }

    // 6b. Verify cursor & selection highlight remain visible ABOVE an opaque `BelowText` (z=-1) image.
    {
        use owo_mux::terminal_workspace::TerminalSelection;
        let mut cursor_term = TerminalSession::new("kitty-cursor-sel", 40, 8)?;
        let red_block = [220u8, 20, 30, 255].repeat(8 * 8);
        let seq = format!(
            "\x1b[2J\x1b[H\x1b[?25h\x1b[1;1HHELLO\x1b[1;1H\x1b_Ga=T,f=32,s=8,v=8,i=30,c=6,r=1,z=-1;{}\x1b\\\x1b[1;2H",
            b64_encode_test(&red_block)
        );
        cursor_term.feed_bytes(seq.as_bytes());
        cursor_term.surface_mut().set_selection(TerminalSelection {
            anchor: (0, 3),
            focus: (0, 4),
        });
        let (cs_scene, cs_gpu, cs_cpu) = render_pane(&cursor_term, &mut gpu, &mut cpu, false)?;
        let img_z = cs_scene
            .sprites
            .iter()
            .find(|s| s.id.starts_with("kitty_img_30_"))
            .map(|s| s.z_layer)
            .ok_or("missing BelowText image 30")?;
        let cur_z = cs_scene
            .quads
            .iter()
            .find(|q| q.id == "terminal_cursor")
            .map(|q| q.z_layer)
            .ok_or("missing terminal_cursor quad")?;
        let sel_z = cs_scene
            .quads
            .iter()
            .find(|q| q.id == "terminal_sel_0")
            .map(|q| q.z_layer)
            .ok_or("missing terminal_sel_0 quad")?;
        assert!(
            cur_z > img_z && sel_z > img_z,
            "cursor (z={cur_z}) and selection (z={sel_z}) must composite above BelowText image (z={img_z})"
        );
        for (label, frame) in [("Metal", &cs_gpu), ("CPU", &cs_cpu)] {
            // Cursor at col 1, row 0 uses theme accent (blueish, NOT pure red image).
            let cur_px = frame
                .pixel_at(cell_px_x(1) + 2, cell_px_y(0) + 4)
                .ok_or("missing cursor pixel")?;
            assert!(
                cur_px.b > cur_px.r,
                "{label}: cursor must remain visible above opaque BelowText Kitty image, got {cur_px:?}"
            );
            // Selection at col 4, row 0 blends accent blue over the red image (blue channel elevated).
            let sel_px = frame
                .pixel_at(cell_px_x(4) + 2, cell_px_y(0) + 4)
                .ok_or("missing selection pixel")?;
            assert!(
                sel_px.b > 60,
                "{label}: selection highlight must remain visible above opaque BelowText Kitty image, got {sel_px:?}"
            );
        }
    }

    // 7. Scrolling placement: push newlines so row-0 images scroll upward cleanly and clip at top.
    let row0_y_before = scene
        .sprites
        .iter()
        .find(|s| s.id.starts_with("kitty_img_1_"))
        .map(|s| s.y)
        .ok_or("missing kitty_img_1 sprite before scroll")?;
    term.feed_bytes(b"\x1b[12;1H\r\n\r\n");
    let (scrolled_scene, scrolled_gpu, scrolled_cpu) =
        render_pane(&term, &mut gpu, &mut cpu, false)?;
    assert!(
        scrolled_scene.sprites.iter().all(|s| s.y >= 16.0),
        "all scrolled Kitty sprites must clip inside grid_content_rect"
    );
    assert!(
        !scrolled_scene
            .sprites
            .iter()
            .any(|s| s.id.starts_with("kitty_img_1_") && s.y == row0_y_before),
        "scrolling terminal output must shift/scroll row-0 Kitty placement off row 0"
    );
    let scroll_mad = mean_abs_channel_diff(&scrolled_gpu.rgba_pixels, &scrolled_cpu.rgba_pixels);
    assert!(
        scroll_mad <= 3.0,
        "scrolled Kitty placement parity drifted: MAD={scroll_mad:.3}"
    );

    // 8. Animation tick advances frame pixels cleanly.
    let f1 = [255u8, 0, 0, 255].repeat(4 * 4);
    let f2 = [0u8, 0, 255, 255].repeat(4 * 4);
    let anim_seq = format!(
        "\x1b[2;3H\x1b_Ga=T,f=32,s=4,v=4,i=20,c=2,r=1;{}\x1b\\\
         \x1b_Ga=f,f=32,s=4,v=4,i=20,z=30;{}\x1b\\\
         \x1b_Ga=a,i=20,s=3,v=1,z=30;\x1b\\",
        b64_encode_test(&f1),
        b64_encode_test(&f2)
    );
    term.feed_bytes(anim_seq.as_bytes());
    let gen_before = term
        .with_vt(|vt| {
            vt.image_placements()
                .iter()
                .find(|p| p.image_id == 20)
                .map(|p| p.image_generation)
        })
        .ok_or("missing animated image 20")?;
    assert!(term.surface_mut().tick_kitty_animations(0).is_some());
    assert!(term.surface_mut().tick_kitty_animations(100).is_some());
    let gen_after = term
        .with_vt(|vt| {
            vt.image_placements()
                .iter()
                .find(|p| p.image_id == 20)
                .map(|p| p.image_generation)
        })
        .ok_or("missing animated image 20 after tick")?;
    assert_ne!(
        gen_before, gen_after,
        "tick_kitty_animations past frame gap must advance placement image_generation"
    );

    // 8b. Finite-loop animation (`v=2` = 1 play): advancing onto the final frame returns `None`
    //     from `tick_kitty_animations` yet must still sync final-frame pixels and bump generation.
    let fin_seq = format!(
        "\x1b[2;8H\x1b_Ga=T,f=32,s=4,v=4,i=21,c=2,r=1;{}\x1b\\\
         \x1b_Ga=f,f=32,s=4,v=4,i=21,z=30;{}\x1b\\\
         \x1b_Ga=a,i=21,s=3,v=2,z=30;\x1b\\",
        b64_encode_test(&f1),
        b64_encode_test(&f2)
    );
    term.feed_bytes(fin_seq.as_bytes());
    let fin_gen0 = term
        .with_vt(|vt| {
            vt.image_placements()
                .iter()
                .find(|p| p.image_id == 21)
                .map(|p| p.image_generation)
        })
        .ok_or("missing finite-loop animated image 21")?;
    let screen_gen0 = term.with_vt(|vt| vt.generation());
    let _ = term.surface_mut().tick_kitty_animations(0);
    let _ = term.surface_mut().tick_kitty_animations(100);
    let fin_gen1 = term
        .with_vt(|vt| {
            vt.image_placements()
                .iter()
                .find(|p| p.image_id == 21)
                .map(|p| p.image_generation)
        })
        .ok_or("missing finite-loop animated image 21 after final tick")?;
    assert_ne!(
        fin_gen0, fin_gen1,
        "finite-loop animation must sync final frame even when animation stops"
    );
    assert!(
        term.with_vt(|vt| vt.generation()) > screen_gen0,
        "finite-loop final frame sync must advance TerminalSession::generation()"
    );

    // 9. Alt-screen enter clears visible Kitty placements; exit restores primary placements;
    //    CSI 2 J + Kitty delete clears all placements cleanly.
    term.feed_bytes(b"\x1b[?1049h");
    assert!(
        term.with_vt(|vt| vt.image_placements().is_empty()),
        "entering alt screen must clear primary Kitty placements from active viewport"
    );
    term.feed_bytes(b"\x1b[?1049l");
    assert!(
        !term.with_vt(|vt| vt.image_placements().is_empty()),
        "exiting alt screen must restore primary Kitty placements"
    );
    term.feed_bytes(b"\x1b[2J\x1b_Ga=d,d=A;\x1b\\");
    assert!(
        term.with_vt(|vt| vt.image_placements().is_empty()),
        "ED + Kitty delete-all must clear all image placements"
    );

    Ok(())
}

#[test]
fn kitty_graphics_lru_eviction_enforces_64mib_budget_and_reclaims_cleanly() -> TestResult {
    use owo_mux::metal_renderer::MAX_GPU_ATLAS_BUDGET_BYTES;

    let mut gpu = MetalSceneRenderer::new()?;
    let bg = ColorRgba::rgb(12, 14, 20);

    // Stream 14 distinct 1024x1024 RGBA8 Kitty images (4 MiB each = 56 MiB total > 40 MiB dedicated cap).
    // Fixed atlases = 24 MiB, so total GPU residency must remain strictly <= 64 MiB at every frame.
    for idx in 0..14u8 {
        let mut px = vec![0u8; 1024 * 1024 * 4];
        for (i, chunk) in px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            chunk[0] = idx.wrapping_mul(17);
            chunk[1] = (i & 0xff) as u8;
            chunk[2] = ((i >> 8) & 0xff) as u8;
            chunk[3] = 255;
        }
        let mut scene = RenderScene::new(256, 256, 1.0, bg, "clean-studio", ChromeStyle::Minimal);
        scene.push_sprite(
            SceneSprite::new(
                format!("big_kitty_{idx}"),
                Rect::new(0.0, 0.0, 256.0, 256.0),
                1024,
                1024,
                Arc::new(px),
            )
            .with_z_layer(Z_PANEL + 2),
        );
        let _ = gpu.render_to_offscreen_texture_no_readback(&scene)?;
        let stats = gpu.stats();
        assert!(
            stats.total_gpu_atlas_bytes <= MAX_GPU_ATLAS_BUDGET_BYTES,
            "frame {idx}: GPU texture cache {} exceeded CHARTER §10.6 64 MiB cap ({MAX_GPU_ATLAS_BUDGET_BYTES})",
            stats.total_gpu_atlas_bytes
        );
    }

    let final_stats = gpu.stats();
    assert!(
        final_stats.dedicated_sprite_evictions >= 4,
        "expected >=4 LRU dedicated texture evictions after streaming 56 MiB, got {}",
        final_stats.dedicated_sprite_evictions
    );
    assert!(
        final_stats.total_gpu_atlas_bytes <= MAX_GPU_ATLAS_BUDGET_BYTES,
        "final GPU texture budget {} exceeded 64 MiB cap",
        final_stats.total_gpu_atlas_bytes
    );
    Ok(())
}
