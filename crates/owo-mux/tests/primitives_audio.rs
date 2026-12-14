//! Integration and negative-boundary tests for `owo-mux` Wave 5 primitives,
//! CoreAudio `AudioQueue`, and ProMotion / occlusion / Reduce Motion pacing
//! (`OwO-Workshop/owo-core-v2#11`, `CHARTER.md` §§5, 8, 9, 10).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::{AudioCmd, LayoutRect, ShmRegion, MAX_STATE_PAYLOAD_BYTES};
use owo_mux::atlas_cache::{AtlasCache, AtlasError, AtlasSpriteSheet, DEFAULT_ATLAS_BUDGET_BYTES};
use owo_mux::audio_queue::{
    encode_wav_pcm16_mono_22050, parse_wav_pcm16_mono_22050, synthesize_tone_pcm16, AudioError,
    MockAudioBackend, MuxAudioEngine, AUDIO_BITS_PER_SAMPLE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_U32,
    MAX_WAV_BYTES,
};
use owo_mux::frame_pacing::{
    ActivityDemand, FrameAction, FramePacer, WindowOcclusionState,
    NS_WINDOW_OCCLUSION_STATE_VISIBLE, PROMOTION_MAX_HZ, STANDARD_REFRESH_HZ,
};
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::headless::DEFAULT_BORING_SKIN;
use owo_mux::headless::{LEFT_RAIL_WIDTH, STATUS_STRIP_HEIGHT, TOP_BAR_HEIGHT};
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::mux_skin::{
    MuxSkin, MuxSkinSpec, SkinError, SkinOrnamentSpec, ORNAMENT_PASSTHROUGH_KIND, ORNAMENT_Z_INDEX,
};
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE};
use owo_mux::render_target::{ColorRgba, MuxSlotBridge};
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::render_target::{RenderScene, SceneQuad};
use owo_mux::slot_canvas::{
    AmbientSlotDescriptor, CanvasQuadSpec, ShmSlotFrame, SlotCanvas, SlotCanvasError,
    SlotTransportMode, SpriteDrawCall, MAX_AMBIENT_DESCRIPTOR_BYTES, MAX_SHM_STREAM_HZ,
    MIN_SHM_STREAM_HZ,
};
use owo_mux::DisplayMode;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct PrivateTempDir {
    path: PathBuf,
}

impl PrivateTempDir {
    fn new(tag: &str) -> Result<Self, std::io::Error> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("owo-mux-w5-{}-{tag}-{id}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn slot_bounds() -> LayoutRect {
    LayoutRect {
        id: "slot_habitat".into(),
        x: 0.0,
        y: TOP_BAR_HEIGHT,
        width: LEFT_RAIL_WIDTH,
        height: STATUS_STRIP_HEIGHT,
        kind: Some("slot".into()),
        extra: serde_json::Map::new(),
    }
}

fn make_sheet(
    key: &str,
    pack_rev: u64,
    width: u32,
    height: u32,
    frame_count: u32,
    fill: [u8; 4],
) -> Result<AtlasSpriteSheet, AtlasError> {
    let pixel_count = (width as usize) * (height as usize);
    let rgba = fill.repeat(pixel_count);
    AtlasSpriteSheet::new(key, pack_rev, width, height, frame_count, 2, rgba)
}

#[cfg(feature = "embedded-fun-assets")]
#[test]
fn mux_skin_applies_tokens_without_mutating_layout_geometry_and_falls_back_to_boring() -> TestResult
{
    let reg = PaletteRegistry::new();

    // When owo-buddy is absent, Fun requests fail closed to clean-studio / Boring.
    let boring_skin = MuxSkin::from_registry(
        &reg,
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        "ancient-temple",
        false,
    );
    assert_eq!(boring_skin.mode(), DisplayMode::Boring);
    assert_eq!(boring_skin.active_id(), DEFAULT_BORING_SKIN);
    assert!(boring_skin.ornaments().is_empty());

    // Valid Fun skin with z-index 25 pointer_events=false ornament.
    let fun_json = r##"{
        "id": "pixel-temple-custom",
        "label": "Pixel Temple",
        "mode": "fun",
        "palette_id": "ancient-temple",
        "chrome": { "border_px": 2, "corner_radius_px": 0, "shadow_alpha": 160, "pixel_snapped": true },
        "ornaments": [
            { "id": "vine_tl", "x": 4.0, "y": 40.0, "width": 16.0, "height": 12.0, "color": "#84cc16", "z_index": 25, "pointer_events": false }
        ]
    }"##;
    let parsed = MuxSkinSpec::from_json(fun_json, &reg)?;
    assert_eq!(parsed.ornaments.len(), 1);
    assert_eq!(parsed.ornaments[0].z_index, ORNAMENT_Z_INDEX);
    assert!(!parsed.ornaments[0].pointer_events);

    let mut skin = MuxSkin::boring_default();
    let outcome = skin.apply_spec(Ok(parsed.clone()), true);
    assert!(!outcome.fell_back_to_boring);
    assert_eq!(outcome.effective_mode, DisplayMode::Fun);
    assert_eq!(outcome.active_skin_id, "pixel-temple-custom");

    let initial_quads = vec![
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
            "auth_pill",
            "accent",
            420.0,
            7.0,
            180.0,
            26.0,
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
    ];
    let mut scene = RenderScene {
        logical_width: 1440,
        logical_height: 900,
        scale: 2.0,
        clear_color: ColorRgba::rgb(0, 0, 0),
        skin: DEFAULT_BORING_SKIN.into(),
        display_mode: DisplayMode::Boring,
        frame_time_ms: 0,
        anim_seed: 0,
        glows: Vec::new(),
        quads: initial_quads.clone(),
        texts: Vec::new(),
        sprites: Vec::new(),
    };
    skin.apply_to_scene(&mut scene);

    assert_eq!(scene.display_mode, DisplayMode::Fun);
    assert_eq!(scene.skin, "pixel-temple-custom");
    assert_eq!(scene.clear_color, skin.tokens().bg);
    // Original interactive quad geometry is strictly unchanged (Layout Invariant).
    for (before, after) in initial_quads.iter().zip(scene.quads.iter()) {
        assert_eq!(before.id, after.id);
        assert_eq!(before.x, after.x);
        assert_eq!(before.y, after.y);
        assert_eq!(before.width, after.width);
        assert_eq!(before.height, after.height);
    }
    assert_eq!(scene.quads[1].color, skin.tokens().accent);
    // Decorative ornament appended as non-interactive passthrough.
    assert_eq!(scene.quads.len(), initial_quads.len() + 1);
    assert_eq!(scene.quads[3].kind, ORNAMENT_PASSTHROUGH_KIND);

    // Applying a Fun skin when owo-buddy is NOT installed falls back cleanly to Boring.
    let gated = skin.apply_spec(Ok(parsed), false);
    assert!(gated.fell_back_to_boring);
    assert_eq!(gated.effective_mode, DisplayMode::Boring);
    assert_eq!(gated.active_skin_id, DEFAULT_BORING_SKIN);
    assert!(gated.fallback_notice.is_some());

    // Rejects pointer-intercepting ornaments, wrong JSON types, pixel radius != 0, unknown
    // palette_id, remote/data URIs, and executable fields fail-closed.
    let bad_ornament = SkinOrnamentSpec {
        id: "hijack".into(),
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        color: ColorRgba::rgb(255, 0, 0),
        z_index: ORNAMENT_Z_INDEX,
        pointer_events: true,
    };
    assert!(matches!(
        bad_ornament.validate(),
        Err(SkinError::InvalidOrnament(_))
    ));

    for hostile_json in [
        r##"{ "schema": "owo.unknown.v1", "id": "wrong-schema", "mode": "boring" }"##,
        r##"{ "id": "https://evil.invalid/skin", "mode": "fun", "palette_id": "ancient-temple" }"##,
        r##"{ "id": "data_uri", "label": "data:text/html,x", "mode": "fun", "palette_id": "ancient-temple" }"##,
        r##"{ "id": "scripted", "mode": "fun", "palette_id": "ancient-temple", "script": "alert(1)" }"##,
        r##"{ "id": "bad-mode-type", "mode": 123, "palette_id": "slate-dark" }"##,
        r##"{ "id": "unknown-pal", "mode": "fun", "palette_id": "nonexistent-biome" }"##,
        r##"{ "id": "rounded-pixel", "mode": "fun", "palette_id": "ancient-temple", "chrome": { "pixel_snapped": true, "corner_radius_px": 4 } }"##,
        r##"{ "id": "bad-z", "mode": "fun", "palette_id": "ancient-temple", "ornaments": [{ "id": "o1", "x": 1.0, "y": 1.0, "width": 8.0, "height": 8.0, "color": "#ffffff", "z_index": -1 }] }"##,
        r##"{ "id": "bad-pe", "mode": "fun", "palette_id": "ancient-temple", "ornaments": [{ "id": "o1", "x": 1.0, "y": 1.0, "width": 8.0, "height": 8.0, "color": "#ffffff", "pointer_events": "true" }] }"##,
    ] {
        assert!(
            MuxSkinSpec::from_json(hostile_json, &reg).is_err(),
            "expected fail-closed rejection for: {hostile_json}"
        );
    }

    Ok(())
}

#[test]
fn atlas_cache_enforces_exact_64_mib_lru_budget_and_pack_rev_invalidation() -> TestResult {
    assert_eq!(DEFAULT_ATLAS_BUDGET_BYTES, 64 * 1024 * 1024);

    // Exact 64 MiB boundary test with 16 MiB sprite sheets (2048x2048 RGBA8 = 16 MiB each).
    let mut cache = AtlasCache::new();
    assert_eq!(cache.max_bytes(), DEFAULT_ATLAS_BUDGET_BYTES);
    let _ = cache.sync_pack_rev(1, None);

    let sixteen_mib = 16 * 1024 * 1024;
    for i in 0..4u32 {
        let sheet = make_sheet(
            &format!("atlas-{i}"),
            1,
            2048,
            2048,
            4,
            [i as u8, 128, 64, 255],
        )?;
        assert_eq!(sheet.byte_size(), sixteen_mib);
        let evicted = cache.insert(sheet)?;
        assert_eq!(evicted, 0);
    }
    assert_eq!(cache.used_bytes(), DEFAULT_ATLAS_BUDGET_BYTES);
    assert_eq!(cache.len(), 4);

    // Touch atlas-0 so atlas-1 becomes the least-recently-used entry.
    assert!(cache.get("atlas-0").is_some());
    assert_eq!(
        cache.lru_order_keys(),
        vec!["atlas-0", "atlas-3", "atlas-2", "atlas-1"]
    );

    // Inserting a 5th 16 MiB sheet must evict strictly LRU (`atlas-1`) and stay <= 64 MiB.
    let fifth = make_sheet("atlas-4", 1, 2048, 2048, 4, [200, 100, 50, 255])?;
    let evicted = cache.insert(fifth)?;
    assert_eq!(evicted, 1);
    assert_eq!(cache.evictions(), 1);
    assert!(cache.used_bytes() <= DEFAULT_ATLAS_BUDGET_BYTES);
    assert_eq!(cache.used_bytes(), DEFAULT_ATLAS_BUDGET_BYTES);
    assert!(cache.peek("atlas-1").is_none());
    assert!(cache.peek("atlas-0").is_some());
    assert!(cache.peek("atlas-4").is_some());

    // Fail-closed rejection when a single entry exceeds the cache budget.
    let mut tiny = AtlasCache::with_max_bytes(1024);
    let too_big = make_sheet("giant", 0, 32, 32, 1, [255, 255, 255, 255])?; // 4096 B > 1024 B
    assert!(matches!(
        tiny.insert(too_big),
        Err(AtlasError::EntryExceedsBudget {
            entry_bytes: 4096,
            max_bytes: 1024
        })
    ));

    // Monotonic pack_rev sync: retain unchanged content-addressed hashes, purge stale ones.
    let mut retained = HashSet::new();
    retained.insert("atlas-0".to_owned());
    let sync = cache.sync_pack_rev(2, Some(&retained));
    assert!(!sync.ignored_regression);
    assert_eq!(sync.previous_rev, 1);
    assert_eq!(sync.active_rev, 2);
    assert_eq!(sync.retained_entries, 1);
    assert_eq!(sync.invalidated_entries, 3);
    assert_eq!(sync.freed_bytes, 3 * sixteen_mib);
    assert_eq!(cache.used_bytes(), sixteen_mib);
    assert_eq!(
        cache.get("atlas-0").map(AtlasSpriteSheet::pack_rev),
        Some(2)
    );
    assert!(cache.get("atlas-4").is_none());

    // Inserting a stale pack_rev entry fails closed.
    let stale = make_sheet("stale-asset", 1, 16, 16, 1, [1, 2, 3, 255])?;
    assert!(matches!(
        cache.insert(stale),
        Err(AtlasError::StalePackRev {
            entry_rev: 1,
            active_rev: 2
        })
    ));

    // Regressing pack_rev is ignored monotonically.
    let reg = cache.sync_pack_rev(1, None);
    assert!(reg.ignored_regression);
    assert_eq!(cache.active_pack_rev(), 2);

    // Full invalidation on pack_rev bump with `retained_keys = None` clears everything in O(1).
    let full_purge = cache.sync_pack_rev(3, None);
    assert_eq!(full_purge.invalidated_entries, 1);
    assert_eq!(cache.used_bytes(), 0);
    assert!(cache.is_empty());

    Ok(())
}

#[test]
fn slot_canvas_handles_bounded_ambient_state_table_and_60hz_shm_stream() -> TestResult {
    assert_eq!(MAX_AMBIENT_DESCRIPTOR_BYTES, MAX_STATE_PAYLOAD_BYTES);
    assert_eq!(MIN_SHM_STREAM_HZ, 30);
    assert_eq!(MAX_SHM_STREAM_HZ, 60);

    let mut canvas = SlotCanvas::new("status_strip", slot_bounds());
    let _ = canvas.sync_pack_rev(5, None);
    let sprite = make_sheet("sprite_hash_a", 5, 64, 16, 4, [255, 160, 40, 255])?;
    canvas.atlas_mut().insert(sprite)?;

    // Reject oversized (> 4_096 B) ambient StateTable descriptors fail-closed, while exact 4_096 B passes.
    let oversized = vec![b' '; MAX_AMBIENT_DESCRIPTOR_BYTES + 1];
    assert!(matches!(
        canvas.apply_ambient_json(&oversized),
        Err(SlotCanvasError::AmbientPayloadTooLarge { .. })
    ));

    let base_json = br#"{"pack_rev":5,"frame_seq":0,"sprites":[],"quads":[]}"#;
    let mut exact_4k = Vec::with_capacity(MAX_AMBIENT_DESCRIPTOR_BYTES);
    exact_4k.extend_from_slice(base_json);
    exact_4k.resize(MAX_AMBIENT_DESCRIPTOR_BYTES, b' ');
    assert_eq!(exact_4k.len(), MAX_AMBIENT_DESCRIPTOR_BYTES);
    canvas.apply_ambient_json(&exact_4k)?;

    // Valid < 4 KiB ambient descriptor.
    let ambient = AmbientSlotDescriptor {
        pack_rev: 5,
        frame_seq: 1,
        sprites: vec![SpriteDrawCall {
            id: "actor_0".into(),
            atlas_key: "sprite_hash_a".into(),
            frame_index: 2,
            x: 12.0,
            y: 16.0,
            width: 32.0,
            height: 32.0,
            fallback_color: [10, 20, 30, 255],
        }],
        quads: vec![CanvasQuadSpec {
            id: "floor_strip".into(),
            kind: "slot_quad".into(),
            x: 0.0,
            y: 72.0,
            width: 400.0, // intentionally wider than 288px slot to verify strict clamping
            height: 20.0,
            color: [40, 50, 60, 255],
        }],
    };
    let raw_ambient = serde_json::to_vec(&ambient)?;
    assert!(raw_ambient.len() < MAX_AMBIENT_DESCRIPTOR_BYTES);
    canvas.apply_ambient_json(&raw_ambient)?;
    assert_eq!(
        canvas.transport_mode(),
        SlotTransportMode::AmbientStateTable
    );

    // Boring mode renders strictly None (zero Fun quads).
    assert!(canvas.render(100, DisplayMode::Boring)?.is_none());

    // Fun mode renders clamped quads inside bounds and emits real SceneSprite from AtlasCache.
    let Some(desc) = canvas.render(100, DisplayMode::Fun)? else {
        return Err("expected Fun slot descriptor".into());
    };
    assert_eq!(desc.pack_rev, 5);
    assert_eq!(desc.sprites.len(), 1);
    assert_eq!(desc.sprites[0].y, TOP_BAR_HEIGHT + 16.0);
    assert_eq!((desc.sprites[0].tex_w, desc.sprites[0].tex_h), (16, 16));
    assert_eq!(&desc.sprites[0].rgba_pixels[0..4], &[255, 160, 40, 255]);
    assert_eq!(desc.quads.len(), 1);
    assert!(desc.quads[0].x + desc.quads[0].width <= slot_bounds().x + slot_bounds().width);

    // Negative or NaN bounds fail closed cleanly with zero panics (`f64::clamp` regression guard).
    let mut bad_bounds_canvas = SlotCanvas::new(
        "degenerate",
        LayoutRect {
            id: "deg".into(),
            x: 0.0,
            y: 0.0,
            width: -10.0,
            height: f64::NAN,
            kind: None,
            extra: serde_json::Map::new(),
        },
    );
    bad_bounds_canvas.apply_ambient(ambient)?;
    let Some(deg_desc) = bad_bounds_canvas.render(100, DisplayMode::Fun)? else {
        return Err("expected degenerate slot descriptor".into());
    };
    assert!(deg_desc.quads.is_empty());

    // Attach a real unlinked 0600 `stream.open` seqlock `ShmRegion` and stream at 60 Hz.
    let tmp = PrivateTempDir::new("shm")?;
    let (writer_region, shm_fd) = ShmRegion::create_unlinked(tmp.path(), 16 * 1024)?;
    canvas.attach_shm_fd(&shm_fd)?;
    drop(shm_fd);

    let shm_frame = ShmSlotFrame {
        frame_seq: 42,
        target_hz: 60,
        pack_rev: 5,
        sprites: Vec::new(),
        quads: vec![
            CanvasQuadSpec {
                id: "actor_shm".into(),
                kind: "shm_quad".into(),
                x: 48.0,
                y: 20.0,
                width: 24.0,
                height: 24.0,
                color: [255, 106, 92, 255],
            },
            CanvasQuadSpec {
                id: "obstacle_shm".into(),
                kind: "shm_quad".into(),
                x: 180.0,
                y: 36.0,
                width: 18.0,
                height: 28.0,
                color: [94, 234, 212, 255],
            },
        ],
    };
    let encoded = shm_frame.encode_binary()?;
    let seq = writer_region.write_slot(&encoded, 1)?;
    assert_eq!(seq, 2);

    // MuxSlotBridge seam picks up the shm frame seamlessly in Fun mode.
    let Some(shm_desc) = canvas.sync_frame(116, DisplayMode::Fun)? else {
        return Err("expected shm slot descriptor".into());
    };
    assert_eq!(
        canvas.transport_mode(),
        SlotTransportMode::ShmStream { target_hz: 60 }
    );
    assert_eq!(shm_desc.frame_seq, 42);
    assert_eq!(shm_desc.quads.len(), 2);
    assert_eq!(shm_desc.quads[0].color, ColorRgba::rgba(255, 106, 92, 255));

    // Reject out-of-range shm stream rates (< 30 Hz or > 60 Hz) and f32-overflow geometry.
    let bad_rate_frame = ShmSlotFrame {
        frame_seq: 43,
        target_hz: 15,
        pack_rev: 5,
        sprites: Vec::new(),
        quads: Vec::new(),
    };
    assert!(matches!(
        bad_rate_frame.encode_binary(),
        Err(SlotCanvasError::InvalidStreamRate { hz: 15 })
    ));

    let overflow_frame = ShmSlotFrame {
        frame_seq: 44,
        target_hz: 60,
        pack_rev: 5,
        sprites: Vec::new(),
        quads: vec![CanvasQuadSpec {
            id: "huge".into(),
            kind: "shm_quad".into(),
            x: 1e40,
            y: 0.0,
            width: 10.0,
            height: 10.0,
            color: [255, 255, 255, 255],
        }],
    };
    assert!(matches!(
        overflow_frame.encode_binary(),
        Err(SlotCanvasError::InvalidGeometry(_))
    ));

    // Live resize preserves shm stream and updates clamping bounds.
    canvas.set_bounds(LayoutRect {
        width: 100.0,
        ..slot_bounds()
    });
    let Some(resized_desc) = canvas.render(120, DisplayMode::Fun)? else {
        return Err("expected resized shm descriptor".into());
    };
    assert_eq!(resized_desc.quads.len(), 1); // obstacle at x=180 clipped out of 100px width

    // Detaching shm falls back immediately to ambient descriptor.
    canvas.detach_shm();
    assert_eq!(
        canvas.transport_mode(),
        SlotTransportMode::AmbientStateTable
    );

    // Reduce Motion freezes animated sprite frame selection cleanly.
    canvas.set_reduce_motion(true);
    let Some(reduced_desc) = canvas.render(200, DisplayMode::Fun)? else {
        return Err("expected reduced-motion slot descriptor".into());
    };
    assert_eq!(reduced_desc.sprites.len(), 1);
    assert_eq!(
        &reduced_desc.sprites[0].rgba_pixels[0..4],
        &[255, 160, 40, 255]
    );
    // Missing atlas key falls back cleanly to a tinted quad (`slot_sprite_frame_0`).
    canvas.atlas_mut().remove("sprite_hash_a");
    let Some(fallback_desc) = canvas.render(201, DisplayMode::Fun)? else {
        return Err("expected fallback slot descriptor".into());
    };
    assert!(fallback_desc.sprites.is_empty());
    assert_eq!(fallback_desc.quads[0].kind, "slot_sprite_frame_0");
    assert_eq!(
        fallback_desc.quads[0].color,
        ColorRgba::rgba(10, 20, 30, 255)
    );

    // Advancing pack_rev invalidates stale ambient frames from older pack_rev.
    let sync_6 = canvas.sync_pack_rev(6, None);
    assert_eq!(sync_6.active_rev, 6);
    assert_eq!(canvas.transport_mode(), SlotTransportMode::Idle);
    assert!(canvas.render(210, DisplayMode::Fun)?.is_none());

    Ok(())
}

#[test]
fn audio_queue_disposes_in_boring_mode_and_hard_mutes_on_speak_listening() -> TestResult {
    let mut engine = MuxAudioEngine::new(MockAudioBackend::new());

    // Default state: Boring mode, display.audio = false, queue NOT alive (0% idle CPU).
    assert_eq!(engine.display_mode(), DisplayMode::Boring);
    assert!(!engine.display_audio_enabled());
    assert!(engine.is_effectively_muted());
    assert!(!engine.is_queue_alive());

    // Encode and parse valid 16-bit mono 22.05 kHz WAV <= 128 KiB.
    let tone = synthesize_tone_pcm16(440, 40, 0.5)?;
    let wav = encode_wav_pcm16_mono_22050(&tone.samples)?;
    assert!(wav.len() <= MAX_WAV_BYTES);
    let parsed = parse_wav_pcm16_mono_22050(&wav)?;
    assert_eq!(parsed.samples.len(), tone.samples.len());
    assert_eq!(AUDIO_SAMPLE_RATE_U32, 22_050);
    assert_eq!(AUDIO_CHANNELS, 1);
    assert_eq!(AUDIO_BITS_PER_SAMPLE, 16);

    // Oversized (> 128 KiB) WAV fails closed.
    let oversized_wav = vec![0u8; MAX_WAV_BYTES + 1];
    assert!(matches!(
        parse_wav_pcm16_mono_22050(&oversized_wav),
        Err(AudioError::WavTooLarge { .. })
    ));

    engine.register_wav_cue("jump", &wav)?;

    // In Boring mode or with display.audio=false, cues are suppressed and queue never starts.
    let played_boring = engine.apply_cmd(&AudioCmd::PlayCue {
        cue_id: "jump".into(),
        gain: Some(0.8),
        pack_id: None,
    })?;
    assert!(!played_boring);
    assert!(!engine.is_queue_alive());
    assert_eq!(engine.backend().start_calls, 0);

    // Enable Fun mode + opt-in display.audio -> cue plays and starts queue.
    engine.set_display_mode(DisplayMode::Fun);
    engine.set_display_audio_enabled(true);
    let played_fun = engine.apply_cmd(&AudioCmd::PlayCue {
        cue_id: "jump".into(),
        gain: Some(0.8),
        pack_id: None,
    })?;
    assert!(played_fun);
    assert!(engine.is_queue_alive());
    assert!(engine.backend().running);
    assert_eq!(engine.backend().enqueued_clips.len(), 1);

    // Fail-closed OwO Speak Listening hard-mute stops audio immediately and blocks all playback.
    engine.set_speak_listening(true);
    assert!(engine.is_effectively_muted());
    assert!(!engine.backend().running);
    assert!(engine.backend().stop_calls >= 1);
    assert_eq!(engine.backend().volume, 0.0);

    // Even an explicit AudioCmd::SetMute { muted: false } MUST NOT bypass Listening hard-mute.
    assert!(!engine.apply_cmd(&AudioCmd::SetMute {
        muted: false,
        reason: Some("attempted_unmute".into()),
    })?);
    assert!(engine.is_effectively_muted());

    let played_while_listening = engine.apply_cmd(&AudioCmd::PlayCue {
        cue_id: "jump".into(),
        gain: Some(1.0),
        pack_id: None,
    })?;
    assert!(!played_while_listening);
    let tone_while_listening = engine.apply_cmd(&AudioCmd::PlayTone {
        freq_hz: 880,
        duration_ms: 30,
        gain: Some(0.5),
    })?;
    assert!(!tone_while_listening);
    assert_eq!(engine.backend().enqueued_clips.len(), 1);

    // Leaving Listening resumes playback AND restarts the stopped queue (`running == true`).
    engine.set_speak_listening(false);
    assert!(!engine.is_effectively_muted());
    let played_after = engine.apply_cmd(&AudioCmd::PlayTone {
        freq_hz: 660,
        duration_ms: 25,
        gain: Some(0.5),
    })?;
    assert!(played_after);
    assert!(engine.backend().running);
    assert_eq!(engine.backend().start_calls, 2);
    assert_eq!(engine.backend().enqueued_clips.len(), 2);

    // owo-buddyd SetMute("speak_listening") / SetMute("speak_idle") sync without explicit_mute drift.
    assert!(!engine.apply_cmd(&AudioCmd::SetMute {
        muted: true,
        reason: Some("speak_listening".into()),
    })?);
    assert!(engine.is_effectively_muted());
    assert!(!engine.apply_cmd(&AudioCmd::SetMute {
        muted: false,
        reason: Some("speak_idle".into()),
    })?);
    assert!(!engine.is_effectively_muted());

    // Backend stop failure while entering Listening fails closed by disposing the queue.
    assert!(engine.apply_cmd(&AudioCmd::PlayCue {
        cue_id: "jump".into(),
        gain: Some(0.5),
        pack_id: None,
    })?);
    assert!(engine.is_queue_alive());
    engine.backend_mut().fail_next_stop = true;
    engine.set_speak_listening(true);
    assert!(!engine.is_queue_alive());
    engine.set_speak_listening(false);

    // Returning to Boring mode MUST completely dispose the AudioQueue for 0% idle CPU.
    assert!(engine.apply_cmd(&AudioCmd::PlayCue {
        cue_id: "jump".into(),
        gain: Some(0.5),
        pack_id: None,
    })?);
    assert!(engine.is_queue_alive());
    engine.set_display_mode(DisplayMode::Boring);
    assert!(!engine.is_queue_alive());
    assert!(engine.backend().dispose_calls >= 2);
    assert!(engine.is_effectively_muted());

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn core_audio_backend_starts_in_disposed_zero_cpu_state() {
    use owo_mux::audio_queue::{AudioOutputBackend, CoreAudioBackend};

    let mut backend = CoreAudioBackend::new();
    assert!(!backend.is_alive());
    // Disposing an already-disposed backend is an infallible no-op.
    backend.dispose();
    assert!(!backend.is_alive());
}

#[test]
fn frame_pacer_enforces_zero_fps_occlusion_promotion_deadlines_and_reduce_motion() -> TestResult {
    assert_eq!(
        WindowOcclusionState::from_nswindow_occlusion_state(NS_WINDOW_OCCLUSION_STATE_VISIBLE),
        WindowOcclusionState::Visible
    );
    assert_eq!(
        WindowOcclusionState::from_nswindow_occlusion_state(0),
        WindowOcclusionState::Occluded
    );

    let mut pacer = FramePacer::new(PROMOTION_MAX_HZ, false);

    // ProMotion 120 Hz deadline pacing (~8.333 ms per frame).
    let interval_120 =
        FramePacer::frame_interval_ns(PROMOTION_MAX_HZ).ok_or("120 Hz interval must be Some")?;
    assert_eq!(interval_120, 8_333_333);

    let action = pacer.poll_frame(
        1_000_000,
        ActivityDemand::InteractiveStream { desired_hz: 120 },
    );
    let FrameAction::RenderNow {
        frame_seq,
        deadline_ns,
        target_hz,
        animations_enabled,
    } = action
    else {
        return Err(format!("expected RenderNow, got {action:?}").into());
    };
    assert_eq!(frame_seq, 1);
    assert_eq!(target_hz, 120);
    assert_eq!(deadline_ns, 1_000_000 + interval_120);
    assert!(animations_enabled);
    assert!(pacer.finish_frame(1_000_000 + 2_000_000)); // met 8.33 ms deadline
    assert_eq!(pacer.metrics().presented_frames, 1);
    assert_eq!(pacer.metrics().missed_deadlines, 0);

    // Double finish_frame without an active frame MUST NOT inflate presented_frames.
    assert!(pacer.finish_frame(1_000_000 + 3_000_000));
    assert_eq!(pacer.metrics().presented_frames, 1);

    // Polling before the next deadline returns WaitUntil without redundant rendering.
    let wait = pacer.poll_frame(
        4_000_000,
        ActivityDemand::InteractiveStream { desired_hz: 120 },
    );
    assert!(matches!(
        wait,
        FrameAction::WaitUntil {
            next_tick_ns,
            target_hz: 120
        } if next_tick_ns == 1_000_000 + interval_120
    ));

    // Upgrading rate from 30 Hz to 120 Hz must NOT stall waiting for the old 33.3 ms tick.
    let slow_t = 100_000_000;
    assert!(matches!(
        pacer.poll_frame(slow_t, ActivityDemand::AmbientAnimation { desired_hz: 30 }),
        FrameAction::RenderNow { target_hz: 30, .. }
    ));
    assert!(pacer.finish_frame(slow_t + 1_000_000));
    let upgrade = pacer.poll_frame(
        slow_t + interval_120,
        ActivityDemand::InteractiveStream { desired_hz: 120 },
    );
    assert!(matches!(
        upgrade,
        FrameAction::RenderNow { target_hz: 120, .. }
    ));
    assert!(pacer.finish_frame(slow_t + interval_120 + 1_000_000));

    // Overrunning a deadline increments missed_deadlines accurately.
    let overrun_start = slow_t + 100_000_000;
    let action2 = pacer.poll_frame(
        overrun_start,
        ActivityDemand::InteractiveStream {
            desired_hz: STANDARD_REFRESH_HZ,
        },
    );
    assert!(matches!(
        action2,
        FrameAction::RenderNow { target_hz: 60, .. }
    ));
    assert!(!pacer.finish_frame(overrun_start + 25_000_000)); // > 16.66 ms
    assert_eq!(pacer.metrics().missed_deadlines, 1);

    // NSWindow occlusion immediately drops to 0 fps (`PausedOccluded`) with zero wakes.
    pacer.apply_nswindow_occlusion_bits(0);
    assert!(pacer.is_occluded());
    assert_eq!(
        pacer.effective_target_hz(ActivityDemand::InteractiveStream { desired_hz: 120 }),
        0
    );
    assert_eq!(
        pacer.poll_frame(overrun_start + 50_000_000, ActivityDemand::DiscreteDirty),
        FrameAction::PausedOccluded
    );
    assert_eq!(pacer.metrics().skipped_occluded_frames, 1);

    // Restoring visibility resumes cleanly without catch-up burst.
    pacer.apply_nswindow_occlusion_bits(NS_WINDOW_OCCLUSION_STATE_VISIBLE);
    assert!(!pacer.is_occluded());
    assert!(matches!(
        pacer.poll_frame(overrun_start + 100_000_000, ActivityDemand::DiscreteDirty),
        FrameAction::RenderNow { .. }
    ));

    // macOS Reduce Motion disables continuous decorative animations while keeping discrete redraws.
    pacer.set_reduce_motion(true);
    assert!(pacer.reduce_motion());
    assert!(!pacer.animations_enabled());
    assert_eq!(
        pacer.effective_target_hz(ActivityDemand::AmbientAnimation { desired_hz: 60 }),
        0
    );
    assert_eq!(
        pacer.poll_frame(
            overrun_start + 200_000_000,
            ActivityDemand::AmbientAnimation { desired_hz: 60 }
        ),
        FrameAction::IdleSleep
    );
    let discrete = pacer.poll_frame(overrun_start + 220_000_000, ActivityDemand::DiscreteDirty);
    assert!(matches!(
        discrete,
        FrameAction::RenderNow {
            animations_enabled: false,
            ..
        }
    ));

    Ok(())
}
