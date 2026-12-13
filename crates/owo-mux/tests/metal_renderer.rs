//! Offscreen Apple Silicon Metal GPU verification and benchmark suite for
//! [`MetalSceneRenderer`] (`OwO-Workshop/owo-core-v2#103`).

#![cfg(target_os = "macos")]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use owo_ctl::CaptureRequest;
use owo_mux::clock::ManualClock;
use owo_mux::fps_overlay::{append_fps_overlay, card_rect, FpsHistory};
use owo_mux::headless::{HeadlessCaptureState, HeadlessMuxHost};
use owo_mux::metal_renderer::MetalSceneRenderer;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, Rect, RenderScene, SceneGlow, SceneQuad, SceneSprite, SceneText,
    TextAlign, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, Z_BACKDROP, Z_CHROME_ORNAMENT,
    Z_PANEL,
};
use owo_mux::shell::BoringShell;
use owo_mux::DisplayMode;
use serde_json::{Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn build_fun_ancient_temple_2880x1800_scene(
    now_ms: u64,
) -> Result<RenderScene, Box<dyn std::error::Error>> {
    let mut shell = BoringShell::new();
    shell.set_buddy_installed(true);
    shell.set_display_mode(DisplayMode::Fun);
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
    shell.terminal_mut().screen_mut().feed_bytes(&term_bytes);
    let (scene, _rects) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, now_ms)?;
    Ok(scene)
}

fn build_boring_2880x1800_scene(now_ms: u64) -> Result<RenderScene, Box<dyn std::error::Error>> {
    let mut shell = BoringShell::new();
    shell.set_buddy_installed(false);
    shell.set_display_mode(DisplayMode::Boring);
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
    let mut scene = RenderScene::new(360, 220, 1.0, bg, "ancient-temple", DisplayMode::Fun);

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

    // Color-independent R8Unorm text atlas reuse: 3 text items with 2 unique strings -> 2 entries!
    let stats = gpu.stats();
    assert_eq!(
        stats.text_atlas_entries, 2,
        "identical text in different colors must reuse one R8Unorm atlas entry"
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
            DisplayMode::Fun,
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

    // 2. Bounded text atlas eviction (> 2048 unique strings must trigger clean reset and stay bounded).
    for batch in 0..24u32 {
        let mut scene = RenderScene::new(
            640,
            400,
            1.0,
            ColorRgba::rgb(10, 12, 16),
            "slate-dark",
            DisplayMode::Boring,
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

    let stats = gpu.stats();
    assert!(
        stats.text_atlas_resets > 0,
        "expected bounded text atlas to reset cleanly after >2048 unique runs"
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
        DisplayMode::Boring,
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

    let mut metal_host = HeadlessMuxHost::new_metal(ManualClock::new(1_000))?;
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
    let cap = metal_host.capture(&req)?;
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

    let (scene, _) = metal_host.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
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
fn cli_headless_capture_renderer_selection_and_verify_parity() -> TestResult {
    let tmp = TempCaptureDir::new("cli")?;
    let mux_bin = env!("CARGO_BIN_EXE_owo-mux");
    let expected_device = MetalSceneRenderer::new()?.device_name().to_owned();

    // 1. Default (`--renderer auto`): uses live MetalSceneRenderer on Apple Silicon.
    let auto_png = tmp.0.join("auto.png");
    let auto_out = Command::new(mux_bin)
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
    let metal_out = Command::new(mux_bin)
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
    let raster_out = Command::new(mux_bin)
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
    let cpu_out = Command::new(mux_bin)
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
    let bad_renderer = Command::new(mux_bin)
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

    let bad_parity = Command::new(mux_bin)
        .arg("--headless-capture")
        .arg(tmp.0.join("bad-parity.png"))
        .arg("--renderer=cpu")
        .arg("--verify-parity")
        .output()?;
    assert!(!bad_parity.status.success());

    Ok(())
}
