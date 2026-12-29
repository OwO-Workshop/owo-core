//! Sprite atlas LRU, hybrid `SlotCanvas`, `MuxSkin`, and ProMotion pacing micro-benchmark
//! (`OwO-Workshop/owo-core-v2#11`).
//!
//! Supports `cargo bench -p owo-mux --bench buddy_sprites_bench -- --test` (fast CI smoke mode)
//! and full benchmark runs without adding external benchmark crate dependencies (`--locked`).

use std::hint::black_box;
use std::process::ExitCode;
use std::time::Instant;

use owo_ctl::LayoutRect;
use owo_mux::atlas_cache::{AtlasCache, AtlasSpriteSheet};
use owo_mux::frame_pacing::{ActivityDemand, FramePacer, PROMOTION_MAX_HZ};
use owo_mux::headless::{
    DEFAULT_BORING_SKIN, LEFT_RAIL_WIDTH, STATUS_STRIP_HEIGHT, TOP_BAR_HEIGHT,
};
use owo_mux::mux_skin::MuxSkin;
use owo_mux::palette::{PaletteRegistry, DEFAULT_BIOME};
use owo_mux::render_target::{ColorRgba, RenderScene, SceneQuad};
use owo_mux::slot_canvas::{
    AmbientSlotDescriptor, CanvasQuadSpec, ShmSlotFrame, SlotCanvas, SpriteDrawCall,
};
use owo_mux::ChromeStyle;

fn build_test_sheet(
    key: &str,
    pack_rev: u64,
    width: u32,
    height: u32,
    frames: u32,
) -> Result<AtlasSpriteSheet, String> {
    let bytes = vec![0x9Au8; (width as usize) * (height as usize) * 4];
    AtlasSpriteSheet::new(key, pack_rev, width, height, frames, 2, bytes).map_err(|e| e.to_string())
}

fn run_bench(iterations: usize) -> Result<(), String> {
    // 1. AtlasCache LRU lookup + real eviction throughput (12 * 64 KiB = 768 KiB > 512 KiB budget)
    let mut cache = AtlasCache::with_max_bytes(512 * 1024);
    let _ = cache.sync_pack_rev(1, None);
    let keys: Vec<String> = (0..12u32).map(|i| format!("buddy_strip_{i}")).collect();
    for key in &keys {
        let sheet = build_test_sheet(key, 1, 256, 64, 4)?;
        cache.insert(sheet).map_err(|e| e.to_string())?;
    }
    if cache.evictions() == 0 {
        return Err("expected LRU evictions during AtlasCache bench setup".into());
    }

    let resident_keys: Vec<String> = cache.lru_order_keys();
    let t0 = Instant::now();
    let mut hit_sum = 0u64;
    for i in 0..iterations {
        let key = &resident_keys[i % resident_keys.len()];
        if let Some(sheet) = cache.get(key) {
            let (fx, _, fw, _) = sheet.frame_rect((i as u32) % 4);
            hit_sum = hit_sum.wrapping_add(u64::from(fx + fw));
        }
    }
    let atlas_elapsed = t0.elapsed();
    if black_box(hit_sum) == 0 {
        return Err("unexpected zero hit_sum during AtlasCache bench".into());
    }

    // 2. SlotCanvas ambient render + binary OWOS shm decode throughput
    let bounds = LayoutRect {
        id: "status_strip".into(),
        x: 0.0,
        y: TOP_BAR_HEIGHT,
        width: LEFT_RAIL_WIDTH,
        height: STATUS_STRIP_HEIGHT,
        kind: Some("slot".into()),
        extra: serde_json::Map::new(),
    };
    let mut canvas = SlotCanvas::new("status_strip", bounds);
    let _ = canvas.sync_pack_rev(1, None);
    let strip = build_test_sheet("buddy_strip_0", 1, 256, 64, 4)?;
    canvas
        .atlas_mut()
        .insert(strip)
        .map_err(|e| e.to_string())?;

    let ambient = AmbientSlotDescriptor {
        pack_rev: 1,
        frame_seq: 1,
        sprites: vec![SpriteDrawCall {
            id: "actor".into(),
            atlas_key: "buddy_strip_0".into(),
            frame_index: 1,
            x: 16.0,
            y: 12.0,
            width: 64.0,
            height: 64.0,
            fallback_color: [255, 159, 28, 255],
        }],
        quads: Vec::new(),
    };
    canvas.apply_ambient(ambient).map_err(|e| e.to_string())?;

    let shm_frame = ShmSlotFrame {
        frame_seq: 1,
        target_hz: 60,
        pack_rev: 1,
        sprites: Vec::new(),
        quads: vec![
            CanvasQuadSpec {
                id: "q0".into(),
                kind: "shm_quad".into(),
                x: 8.0,
                y: 8.0,
                width: 32.0,
                height: 32.0,
                color: [255, 106, 92, 255],
            },
            CanvasQuadSpec {
                id: "q1".into(),
                kind: "shm_quad".into(),
                x: 120.0,
                y: 40.0,
                width: 24.0,
                height: 36.0,
                color: [94, 234, 212, 255],
            },
        ],
    };
    let encoded_shm = shm_frame.encode_binary().map_err(|e| e.to_string())?;

    let t1 = Instant::now();
    let mut rendered_quads = 0usize;
    for i in 0..iterations {
        let decoded = ShmSlotFrame::decode_shm_bytes(&encoded_shm).map_err(|e| e.to_string())?;
        rendered_quads = rendered_quads.wrapping_add(decoded.quads.len());
        if let Some(desc) = canvas
            .render(i as u64, true)
            .map_err(|e| e.to_string())?
        {
            rendered_quads = rendered_quads.wrapping_add(desc.quads.len());
        }
    }
    let slot_elapsed = t1.elapsed();
    if black_box(rendered_quads) == 0 {
        return Err("unexpected zero rendered_quads during SlotCanvas bench".into());
    }

    // 3. MuxSkin token application throughput
    let reg = PaletteRegistry::new();
    let skin = MuxSkin::from_registry(&reg, DEFAULT_BIOME);
    let mut scene = RenderScene {
        logical_width: 1440,
        logical_height: 900,
        scale: 2.0,
        clear_color: ColorRgba::rgb(0, 0, 0),
        skin: DEFAULT_BORING_SKIN.into(),
        chrome_style: ChromeStyle::Minimal,
        slot_mode: owo_packs::SlotMode::Metrics,
        color_scheme: Some(owo_packs::DEFAULT_COLOR_SCHEME_ID.into()),
        frame_time_ms: 0,
        anim_seed: 0,
        terminal_font_family: None,
        glows: Vec::new(),
        quads: vec![
            SceneQuad::new(
                "top_bar",
                "chrome",
                0.0,
                0.0,
                1440.0,
                40.0,
                ColorRgba::rgb(0, 0, 0),
            ),
            SceneQuad::new(
                "tile_0",
                "panel",
                0.0,
                132.0,
                288.0,
                62.0,
                ColorRgba::rgb(0, 0, 0),
            ),
        ],
        texts: Vec::new(),
        sprites: Vec::new(),
    };
    let t_skin = Instant::now();
    for _ in 0..iterations {
        skin.apply_to_scene(&mut scene);
        let _ = black_box(scene.clear_color);
    }
    let skin_elapsed = t_skin.elapsed();

    // 4. ProMotion 120 Hz FramePacer tick throughput
    let mut pacer = FramePacer::new(PROMOTION_MAX_HZ, false);
    let t2 = Instant::now();
    let mut now_ns = 0u64;
    for _ in 0..iterations {
        let act = pacer.poll_frame(
            now_ns,
            ActivityDemand::InteractiveStream { desired_hz: 120 },
        );
        let met = pacer.finish_frame(now_ns.saturating_add(1_000_000));
        let _ = black_box((act, met));
        now_ns = now_ns.saturating_add(8_333_333);
    }
    let pacer_elapsed = t2.elapsed();

    println!(
        "buddy_sprites_bench ({iterations} iters): atlas={:.2} ms (evictions={}), slot+shm={:.2} ms, skin={:.2} ms, pacer={:.2} ms",
        atlas_elapsed.as_secs_f64() * 1_000.0,
        cache.evictions(),
        slot_elapsed.as_secs_f64() * 1_000.0,
        skin_elapsed.as_secs_f64() * 1_000.0,
        pacer_elapsed.as_secs_f64() * 1_000.0,
    );
    Ok(())
}

fn main() -> ExitCode {
    let test_mode = std::env::args().any(|arg| arg == "--test");
    let iterations = if test_mode { 256 } else { 20_000 };
    match run_bench(iterations) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("buddy_sprites_bench failed: {err}");
            ExitCode::FAILURE
        }
    }
}
