//! Regression and acceptance tests for OwO Mux GPU/RAM footprint (#464):
//! - Single shared `Arc<Mutex<MetalSceneRenderer>>` (`SharedMetalRenderTarget`)
//! - Double-buffered `CAMetalLayer` drawables (`maximumDrawableCount == 2`) & staging ring (`FRAME_BUFFER_RING_LEN == 2`)
//! - `offscreen_texture` dropped immediately after readback
//! - Total atlas/frame cache budget strictly `< 64 MiB` (`32 MiB` GPU + `16 MiB` `AtlasCache` + `12 MiB` `BuddyCatalog` = `60 MiB`)
//! - Occlusion `MTLPurgeableStateVolatile`, forced `MTLPurgeableStateEmpty`, and `purge_caches()` recovery
//!   rendering pixel-for-pixel identically without blank textures.

use std::sync::{Arc, Mutex};

use owo_mux::atlas_cache::{
    AtlasSpriteSheet, BuddyCatalog, BuddyPose, DEFAULT_ATLAS_BUDGET_BYTES,
    MAX_BUDDY_DECODED_FRAMES_BYTES,
};
use owo_mux::display_pack_store::DisplayPackStore;
use owo_mux::metal_renderer::{
    MetalSceneRenderer, SharedMetalRenderTarget, FRAME_BUFFER_RING_LEN,
    MAX_GPU_ATLAS_BUDGET_BYTES, MAX_METAL_DRAWABLE_COUNT,
};
use owo_mux::render_target::{
    CellGridStyle, ColorRgba, MuxRenderTarget, Rect, RenderScene, SceneGlow, SceneQuad,
    SceneSprite, SceneText, TextAlign, UnderlineStyle, Z_PANEL,
};
use owo_mux::slot_canvas::{AmbientSlotDescriptor, SlotCanvas, SpriteDrawCall};
use owo_mux::ChromeStyle;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_checker_rgba(w: u32, h: u32, seed: u8) -> Vec<u8> {
    let mut px = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let checker = ((x / 8) ^ (y / 8)) & 1;
            px[idx] = if checker == 0 { seed.wrapping_add(40) } else { 220 };
            px[idx + 1] = ((x.wrapping_mul(3) + u32::from(seed)) & 0xff) as u8;
            px[idx + 2] = ((y.wrapping_mul(5) + 90) & 0xff) as u8;
            px[idx + 3] = 255;
        }
    }
    px
}

fn build_rich_recovery_scene() -> RenderScene {
    let bg = ColorRgba::rgb(16, 18, 26);
    let mut scene = RenderScene::new(512, 320, 2.0, bg, "clean-studio", ChromeStyle::Pixel);

    scene.push_glow(SceneGlow::new(
        "ambient_glow",
        256.0,
        160.0,
        120.0,
        [
            ColorRgba::rgba(110, 180, 255, 96),
            ColorRgba::rgba(110, 180, 255, 32),
            ColorRgba::rgba(110, 180, 255, 0),
        ],
        Z_PANEL,
    ));

    scene.push_quad(
        SceneQuad::new(
            "card",
            "panel",
            16.0,
            16.0,
            480.0,
            288.0,
            ColorRgba::rgb(28, 32, 44),
        )
        .with_radius(12.0)
        .with_border(ColorRgba::rgb(82, 148, 226), 1.5)
        .with_z_layer(Z_PANEL + 1),
    );

    // Shelf sprite (64x64 <= MAX_SHELF_SPRITE_DIM) -> exercises RGBA8 shelf atlas.
    let shelf_px = Arc::new(make_checker_rgba(64, 64, 17));
    scene.push_sprite(
        SceneSprite::new(
            "shelf_sprite",
            Rect::new(28.0, 28.0, 64.0, 64.0),
            64,
            64,
            shelf_px,
        )
        .with_z_layer(Z_PANEL + 2),
    );

    // Dedicated oversized sprite (640x640 > MAX_SHELF_SPRITE_DIM) -> exercises dedicated MTLTexture LRU.
    let big_px = Arc::new(make_checker_rgba(640, 640, 91));
    scene.push_sprite(
        SceneSprite::new(
            "dedicated_sprite",
            Rect::new(112.0, 28.0, 128.0, 128.0),
            640,
            640,
            big_px,
        )
        .with_z_layer(Z_PANEL + 2),
    );

    // Monochrome UI text -> exercises R8Unorm text atlas.
    scene.push_text(
        SceneText::new(
            "ui_heading",
            Rect::new(260.0, 36.0, 220.0, 24.0),
            "OwO Mux Pressure Test",
            14.0,
            true,
            ColorRgba::rgb(240, 244, 252),
            TextAlign::Left,
        )
        .with_z_layer(Z_PANEL + 3),
    );

    // Cell-grid terminal text with underline + strikethrough (exercises mono pinned solid patch)
    // and color emoji (exercises BGRA8 color emoji atlas).
    let underlined = CellGridStyle::new(8.5)
        .with_underline_style(UnderlineStyle::Single)
        .with_strikethrough(true);
    scene.push_text(
        SceneText::cell_grid(
            "term_underlined",
            Rect::new(28.0, 184.0, 456.0, 24.0),
            "ASCII + 中文 + 🔥 🚀 🦀",
            14.0,
            false,
            ColorRgba::rgb(228, 236, 248),
            underlined,
        )
        .with_z_layer(Z_PANEL + 3),
    );

    let curly = CellGridStyle::new(8.5)
        .with_underline_style(UnderlineStyle::Curly)
        .with_underline_color(Some(ColorRgba::rgb(255, 108, 120)));
    scene.push_text(
        SceneText::cell_grid(
            "term_curly",
            Rect::new(28.0, 224.0, 456.0, 24.0),
            "undercurl recovery check",
            14.0,
            false,
            ColorRgba::rgb(176, 224, 186),
            curly,
        )
        .with_z_layer(Z_PANEL + 3),
    );

    scene
}

#[test]
fn budgets_drawable_count_and_shared_single_renderer_meet_charter_ceiling() -> TestResult {
    assert_eq!(MAX_GPU_ATLAS_BUDGET_BYTES, 32 * 1024 * 1024);
    assert_eq!(DEFAULT_ATLAS_BUDGET_BYTES, 16 * 1024 * 1024);
    assert_eq!(MAX_BUDDY_DECODED_FRAMES_BYTES, 12 * 1024 * 1024);
    assert_eq!(MAX_METAL_DRAWABLE_COUNT, 2);
    assert_eq!(FRAME_BUFFER_RING_LEN, 2);

    let combined = MAX_GPU_ATLAS_BUDGET_BYTES
        + DEFAULT_ATLAS_BUDGET_BYTES
        + MAX_BUDDY_DECODED_FRAMES_BYTES;
    assert!(
        combined <= 60 * 1024 * 1024,
        "combined atlas/frame ceiling ({combined} B) must stay <= 60 MiB (< 64 MiB CHARTER §10.6)"
    );

    #[cfg(target_os = "macos")]
    {
        let shared = Arc::new(Mutex::new(MetalSceneRenderer::new()?));
        let mut capture_target = SharedMetalRenderTarget::new(Arc::clone(&shared));
        assert!(
            Arc::ptr_eq(capture_target.shared_renderer(), &shared),
            "capture target and surface must share the exact same Arc<Mutex<MetalSceneRenderer>>"
        );
        assert_eq!(
            Arc::strong_count(&shared),
            2,
            "exactly two handles (surface + capture target) must reference the single renderer"
        );

        let scene = build_rich_recovery_scene();
        let frame = capture_target.render_frame(&scene)?;
        assert_eq!(frame.width, 1024);
        assert_eq!(frame.height, 640);
        assert!(!frame.rgba_pixels.is_empty());

        let guard = shared
            .lock()
            .map_err(|_| "shared renderer mutex poisoned")?;
        assert!(
            !guard.has_offscreen_texture(),
            "offscreen_texture must be dropped immediately after readback"
        );
        let stats = guard.stats();
        assert!(
            stats.total_gpu_atlas_bytes <= MAX_GPU_ATLAS_BUDGET_BYTES,
            "GPU atlas residency {} exceeded 32 MiB cap",
            stats.total_gpu_atlas_bytes
        );
        assert!(
            stats.frame_buffer_allocations <= FRAME_BUFFER_RING_LEN as u64,
            "double-buffered staging ring allocated {} > {} slots on initial capture",
            stats.frame_buffer_allocations,
            FRAME_BUFFER_RING_LEN
        );
        drop(guard);

        // Background mux.capture while window is occluded must preserve Volatile state and drop offscreen_texture.
        shared
            .lock()
            .map_err(|_| "shared renderer mutex poisoned")?
            .mark_resources_volatile();
        let occluded_frame = capture_target.render_frame(&scene)?;
        assert_eq!(
            occluded_frame.rgba_pixels, frame.rgba_pixels,
            "occluded SharedMetalRenderTarget capture must match baseline pixels"
        );
        let guard = shared
            .lock()
            .map_err(|_| "shared renderer mutex poisoned")?;
        assert!(
            guard.is_resources_volatile(),
            "SharedMetalRenderTarget must re-mark textures Volatile after occluded capture"
        );
        assert!(
            !guard.has_offscreen_texture(),
            "offscreen_texture must be dropped after occluded capture"
        );
        drop(guard);

        // Large Kitty/biome sprite (1920x1200 RGBA8 = 8.79 MiB, <= 16 MiB pack max) must still fit
        // within the 20 MiB dedicated budget under the 32 MiB total GPU cap.
        let mut large_scene = RenderScene::new(
            256,
            160,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "clean-studio",
            ChromeStyle::Minimal,
        );
        large_scene.push_sprite(
            SceneSprite::new(
                "large_kitty_1920x1200",
                Rect::new(0.0, 0.0, 256.0, 160.0),
                1920,
                1200,
                Arc::new(make_checker_rgba(1920, 1200, 77)),
            )
            .with_z_layer(Z_PANEL + 2),
        );
        let large_frame = capture_target.render_frame(&large_scene)?;
        let non_black = large_frame
            .rgba_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 0 || px[1] > 0 || px[2] > 0)
            .count();
        assert!(
            non_black > 10_000,
            "1920x1200 (8.79 MiB) dedicated sprite must render non-blank under 32 MiB GPU cap (non_black={non_black})"
        );
        let guard = shared
            .lock()
            .map_err(|_| "shared renderer mutex poisoned")?;
        assert!(
            guard.stats().total_gpu_atlas_bytes <= MAX_GPU_ATLAS_BUDGET_BYTES,
            "GPU residency {} exceeded 32 MiB cap after 1920x1200 sprite",
            guard.stats().total_gpu_atlas_bytes
        );
    }

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn cametal_layer_accepts_double_buffered_maximum_drawable_count() -> TestResult {
    use std::ffi::{c_char, c_void};
    use std::ptr::NonNull;

    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    let pool = unsafe { objc_autoreleasePoolPush() };
    let res = (|| -> TestResult {
        let cls = unsafe { objc_getClass(c"CAMetalLayer".as_ptr()) }
            .ok_or("CAMetalLayer class unavailable")?;
        let sel_layer =
            unsafe { sel_registerName(c"layer".as_ptr()) }.ok_or("layer selector missing")?;
        let sel_set_max = unsafe { sel_registerName(c"setMaximumDrawableCount:".as_ptr()) }
            .ok_or("setMaximumDrawableCount: selector missing")?;
        let sel_get_max = unsafe { sel_registerName(c"maximumDrawableCount".as_ptr()) }
            .ok_or("maximumDrawableCount selector missing")?;

        let new_layer: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) -> Option<NonNull<c_void>> =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        let set_max: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>, usize) =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        let get_max: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) -> usize =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };

        let layer = unsafe { new_layer(cls, sel_layer) }.ok_or("CAMetalLayer layer nil")?;
        unsafe { set_max(layer, sel_set_max, MAX_METAL_DRAWABLE_COUNT) };
        let actual = unsafe { get_max(layer, sel_get_max) };
        assert_eq!(actual, 2, "CAMetalLayer maximumDrawableCount must be 2");
        Ok(())
    })();
    unsafe { objc_autoreleasePoolPop(pool) };
    res
}

#[test]
fn buddy_catalog_enforces_12mib_lru_and_purges_cleanly() -> TestResult {
    let default_catalog = BuddyCatalog::new_empty();
    assert_eq!(
        default_catalog.decoded_frame_budget_bytes(),
        MAX_BUDDY_DECODED_FRAMES_BYTES
    );

    // 512x256 sheet = 8x4 grid of 64x64 frames (16 KiB per RGBA frame).
    // Budget of 64 KiB fits exactly 4 frames; requesting 10 distinct frames must trigger >= 6 LRU evictions.
    let budget = 64 * 1024;
    let catalog = BuddyCatalog::new_empty().with_decoded_frame_budget(budget);
    let sheet_rgba = make_checker_rgba(512, 256, 33);
    let sheet = AtlasSpriteSheet::new_grid("pincer", 1, 512, 256, 8, 4, sheet_rgba)?;
    catalog.register_runtime_buddy(
        "pincer".into(),
        "Pincer".into(),
        "test".into(),
        sheet,
    );

    let baseline_frame0 = catalog
        .frame_rgba("pincer", BuddyPose::Typing, 0)
        .ok_or("missing frame 0")?;

    for idx in 0..8u32 {
        let _ = catalog
            .frame_rgba("pincer", BuddyPose::Typing, idx)
            .ok_or("missing typing frame")?;
    }
    for idx in 0..4u32 {
        let _ = catalog
            .frame_rgba("pincer", BuddyPose::Waving, idx)
            .ok_or("missing waving frame")?;
    }

    assert!(
        catalog.decoded_frame_bytes() <= budget,
        "decoded_frame_bytes {} exceeded LRU budget {budget}",
        catalog.decoded_frame_bytes()
    );
    assert!(
        catalog.decoded_frame_evictions() >= 6,
        "expected >= 6 LRU evictions, got {}",
        catalog.decoded_frame_evictions()
    );

    let freed = catalog.purge_decoded_frames();
    assert!(freed > 0, "purge_decoded_frames must report freed bytes");
    assert_eq!(catalog.decoded_frame_bytes(), 0);
    assert_eq!(catalog.decoded_frame_count(), 0);

    // Re-extracting after purge produces byte-for-byte identical pixels.
    let recovered_frame0 = catalog
        .frame_rgba("pincer", BuddyPose::Typing, 0)
        .ok_or("missing recovered frame 0")?;
    assert_eq!(*recovered_frame0, *baseline_frame0);

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn occlusion_volatile_empty_and_memory_pressure_recovery_render_identically() -> TestResult {
    let mut gpu = MetalSceneRenderer::new()?;
    let scene = build_rich_recovery_scene();

    let (baseline, _) = gpu.render_to_offscreen_texture(&scene)?;
    assert!(
        !gpu.has_offscreen_texture(),
        "offscreen_texture must be dropped after readback"
    );
    let stats_warm = gpu.stats();
    assert!(stats_warm.text_atlas_entries > 0);
    assert!(stats_warm.color_text_atlas_entries > 0);
    assert!(stats_warm.sprite_atlas_entries > 0);
    assert_eq!(stats_warm.dedicated_sprite_entries, 1);
    assert!(
        stats_warm.total_gpu_atlas_bytes <= MAX_GPU_ATLAS_BUDGET_BYTES,
        "warm residency {} exceeded 32 MiB budget",
        stats_warm.total_gpu_atlas_bytes
    );

    // Confirm rendered output is non-blank (contains multiple distinct pixel colors).
    let (chunks, _) = baseline.rgba_pixels.as_chunks::<4>();
    let first_px = chunks.first().copied().unwrap_or([0; 4]);
    let varied_pixels = chunks.iter().filter(|&&px| px != first_px).count();
    assert!(
        varied_pixels > 10_000,
        "baseline render appears blank (varied_pixels={varied_pixels})"
    );

    // 1. Window occlusion -> mark GPU atlases + dedicated textures MTLPurgeableStateVolatile.
    gpu.mark_resources_volatile();
    assert!(gpu.is_resources_volatile());
    let volatile_states = gpu.query_purgeable_states();
    assert!(
        volatile_states.len() >= 4,
        "expected >= 4 tracked GPU textures (3 atlases + 1 dedicated), got {}",
        volatile_states.len()
    );
    assert!(
        volatile_states.iter().all(|&s| s == 3 || s == 4),
        "all textures must be Volatile (3) or Empty (4) while occluded, got {volatile_states:?}"
    );

    // Unocclusion -> restore NonVolatile before encode and verify identical pixels.
    let (after_volatile, _) = gpu.render_to_offscreen_texture(&scene)?;
    assert!(!gpu.is_resources_volatile());
    assert_eq!(
        after_volatile.rgba_pixels, baseline.rgba_pixels,
        "render after Volatile->NonVolatile restore differed from baseline"
    );

    // 2. Occlusion + simulated OS purge to MTLPurgeableStateEmpty -> must rebuild cleanly.
    gpu.mark_resources_volatile();
    gpu.simulate_os_purge_empty();
    let empty_states = gpu.query_purgeable_states();
    assert!(
        empty_states.iter().all(|&s| s == 4),
        "simulated OS purge must transition all textures to Empty (4), got {empty_states:?}"
    );

    let (after_empty, _) = gpu.render_to_offscreen_texture(&scene)?;
    assert!(!gpu.is_resources_volatile());
    assert!(
        gpu.stats().purge_rebuilds >= 1,
        "recovering from MTLPurgeableStateEmpty must record purge_rebuilds >= 1"
    );
    assert_eq!(
        after_empty.rgba_pixels, baseline.rgba_pixels,
        "render after MTLPurgeableStateEmpty rebuild differed from baseline (blank/corrupt texture)"
    );

    // 3. Memory pressure WARN | CRITICAL -> purge_caches() clears Metal caches, next render recovers identically.
    gpu.purge_caches();
    let stats_purged = gpu.stats();
    assert_eq!(stats_purged.text_atlas_entries, 0);
    assert_eq!(stats_purged.color_text_atlas_entries, 0);
    assert_eq!(stats_purged.sprite_atlas_entries, 0);
    assert_eq!(stats_purged.dedicated_sprite_entries, 0);
    assert_eq!(stats_purged.dedicated_sprite_bytes, 0);
    assert!(!gpu.has_offscreen_texture());

    let (after_pressure, _) = gpu.render_to_offscreen_texture(&scene)?;
    assert_eq!(
        after_pressure.rgba_pixels, baseline.rgba_pixels,
        "render after memory-pressure purge_caches() differed from baseline"
    );

    Ok(())
}

#[test]
fn slot_canvas_and_display_pack_store_purge_atlas_under_memory_pressure() -> TestResult {
    // 1. Direct SlotCanvas default AtlasCache uses the 16 MiB budget.
    let mut canvas = SlotCanvas::new(
        "habitat_strip",
        owo_ctl::LayoutRect {
            id: "habitat_strip".into(),
            x: 0.0,
            y: 0.0,
            width: 240.0,
            height: 64.0,
            kind: Some("slot".into()),
            extra: serde_json::Map::new(),
        },
    );
    assert_eq!(canvas.atlas_mut().max_bytes(), DEFAULT_ATLAS_BUDGET_BYTES);
    let sheet = AtlasSpriteSheet::new_grid(
        "buddy_habitat",
        0,
        512,
        256,
        8,
        4,
        make_checker_rgba(512, 256, 7),
    )?;
    let _ = canvas.atlas_mut().insert(sheet)?;
    assert!(canvas.atlas_mut().used_bytes() > 0);
    canvas.atlas_mut().clear();
    assert_eq!(canvas.atlas_mut().used_bytes(), 0);

    // 2. DisplayPackStore::purge_atlas() clears loaded atlas bytes and active sync_slot_frame
    //    lazily repopulates `"buddy_habitat"` from resident in-memory buddy sheets only when
    //    referenced — never scanning disk on the render thread and never inflating when idle.
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let tmp_root = std::env::temp_dir().join(format!(
        "owo_mux_464_pressure_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let tmp_guard = TempDirGuard(tmp_root.clone());
    let buddy_dir = tmp_guard
        .0
        .join("buddy")
        .join("global")
        .join("buddies")
        .join("owo_bot");
    std::fs::create_dir_all(&buddy_dir)?;
    let png_bytes =
        owo_mux::headless::encode_rgba_png(512, 256, &make_checker_rgba(512, 256, 11))?;
    std::fs::write(buddy_dir.join("sheet.png"), png_bytes)?;

    let mut store = DisplayPackStore::new();
    let _ = store.reload_packs(&tmp_guard.0, 1);
    // Idle slot with zero sprite draw calls must NOT eagerly allocate a 512 KiB slot atlas copy.
    assert!(store.sync_slot_frame(900, true)?.is_none());
    assert_eq!(
        store.atlas_used_bytes(),
        0,
        "idle DisplayPackStore must not inflate slot_canvas atlas bytes"
    );

    let ambient = AmbientSlotDescriptor {
        pack_rev: 1,
        frame_seq: 1,
        sprites: vec![SpriteDrawCall {
            id: "slot_buddy_sprite".into(),
            atlas_key: "buddy_habitat".into(),
            frame_index: 0,
            x: 20.0,
            y: 20.0,
            width: 40.0,
            height: 40.0,
            fallback_color: [125, 211, 252, 255],
        }],
        quads: Vec::new(),
    };
    store.apply_ambient_json(&serde_json::to_vec(&ambient)?)?;
    let initial = store
        .sync_slot_frame(950, true)?
        .ok_or("expected initial active SlotDescriptor")?;
    assert!(!initial.sprites.is_empty());
    let pre_purge_bytes = store.atlas_used_bytes();
    assert!(
        pre_purge_bytes > 0,
        "DisplayPackStore should hold on-demand habitat atlas bytes before purge"
    );

    // Delete sheet.png on disk BEFORE purging to prove recovery does zero render-thread disk I/O.
    std::fs::remove_file(buddy_dir.join("sheet.png"))?;

    let freed = store.purge_atlas();
    assert!(freed > 0, "purge_atlas must free loaded habitat atlas bytes");
    assert_eq!(store.atlas_used_bytes(), 0);

    let recovered = store.sync_slot_frame(1_000, true)?;
    assert!(
        store.atlas_used_bytes() > 0 && store.atlas_used_bytes() <= pre_purge_bytes,
        "active sync_slot_frame must lazily repopulate purged habitat atlas from memory without inflating residency"
    );
    let slot = recovered.ok_or("expected active SlotDescriptor after purge recovery")?;
    assert!(
        !slot.sprites.is_empty(),
        "habitat slot must emit real sprites after atlas purge recovery"
    );

    // Clearing the ambient slot and purging keeps atlas residency at 0 on subsequent syncs.
    let quad_only = AmbientSlotDescriptor {
        pack_rev: 1,
        frame_seq: 2,
        sprites: Vec::new(),
        quads: Vec::new(),
    };
    store.apply_ambient_json(&serde_json::to_vec(&quad_only)?)?;
    let _ = store.purge_atlas();
    let _ = store.sync_slot_frame(1_050, true)?;
    assert_eq!(
        store.atlas_used_bytes(),
        0,
        "sync_slot_frame without buddy_habitat draw call must not re-inflate atlas_used_bytes"
    );
    Ok(())
}
