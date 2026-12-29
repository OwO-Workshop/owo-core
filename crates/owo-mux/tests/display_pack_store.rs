//! Consolidated isolated temp-dir test suite for `#603`:
//! single-owner `DisplayPackStore`, zero cross-instance global leakage,
//! direct `SlotCanvas` SHM + ambient + `pack_rev` lifecycle, fail-closed `mux.skin`
//! ornament validation without post-pass re-coloring, unified per-biome presentation
//! metadata, and structural deletion/no-scatter guards (`PROG-100`).

mod common;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::{CaptureRequest, InjectBatchParams, ShmRegion};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::display_pack_store::{
    biome_alias_candidates, biome_presentation, fuzzy_biome_alias_match, BiomeStatusPipStyle,
    DisplayPackStore, DisplaySelectionUpdate,
};
use owo_mux::headless::DEFAULT_BORING_SKIN;
use owo_mux::mux_skin::MAX_SKIN_ORNAMENTS;
use owo_mux::palette::DEFAULT_BIOME;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{ColorRgba, ORNAMENT_PASSTHROUGH_KIND};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::BoringShell;
use owo_mux::slot_canvas::{
    AmbientSlotDescriptor, CanvasQuadSpec, ShmSlotFrame, SlotTransportMode, SpriteDrawCall,
};
use owo_mux::terminal_workspace::ReplayFrameDecoder;
use owo_mux::ChromeStyle;
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn Error>>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> std::io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "owo-mux-603-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_custom_biome_pack(
    owo_home: &Path,
    slug: &str,
    name: &str,
    bg_css: &str,
    accent_css: &str,
) -> TestResult {
    let dir = owo_home.join("packs").join("biomes").join(slug);
    fs::create_dir_all(dir.join("assets"))?;
    let manifest = json!({
        "schema": "owo.biome-pack.v2",
        "id": slug,
        "name": name,
        "short_label": name,
        "tag": name.to_ascii_uppercase(),
        "mode": "pixel",
        "chrome_style": "pixel",
        "show_habitat": true,
        "palette": {
            "bg": bg_css,
            "surface": "#1c1024",
            "chrome": "#2a1836",
            "border": "#a855f7",
            "accent": accent_css,
            "glow": "rgba(251, 113, 133, 0.5)",
            "text": "#fff1f2",
            "muted": "#f9a8d4"
        },
        "rooms": {
            "habitat_diorama": {
                "sky_stops": ["#1c1024", "#2a1836", "#382048"],
                "ground_asset": "assets/ground.png",
                "prop_left_frames": ["assets/la.png", "assets/lb.png"],
                "prop_right_frames": ["assets/ra.png", "assets/rb.png"],
                "accent_color": accent_css,
                "sub_color": "#a855f7"
            }
        }
    });
    let tiny_png =
        owo_packs::encode_rgba_png(16, 16, &[0xFB, 0x71, 0x85, 0xFF].repeat(16 * 16))?;
    let prop_png =
        owo_packs::encode_rgba_png(16, 20, &[0xA8, 0x55, 0xF7, 0xFF].repeat(16 * 20))?;
    fs::write(dir.join("assets/ground.png"), &tiny_png)?;
    fs::write(dir.join("assets/la.png"), &prop_png)?;
    fs::write(dir.join("assets/lb.png"), &prop_png)?;
    fs::write(dir.join("assets/ra.png"), &prop_png)?;
    fs::write(dir.join("assets/rb.png"), &prop_png)?;
    fs::write(dir.join("biome.json"), serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

fn write_buddy_sheet(owo_home: &Path, buddy_id: &str, fill_rgba: [u8; 4]) -> TestResult {
    let dir = owo_home
        .join("buddy")
        .join("global")
        .join("buddies")
        .join(buddy_id);
    fs::create_dir_all(&dir)?;
    let pixels = fill_rgba.repeat(512 * 256);
    let png = owo_packs::encode_rgba_png(512, 256, &pixels)?;
    fs::write(dir.join("sheet.png"), png)?;
    Ok(())
}

#[test]
fn ac1_display_pack_store_isolation_and_fail_closed_symlink_lkg() -> TestResult {
    let home_a = TempDir::new("ac1-a")?;
    let home_b = TempDir::new("ac1-b")?;
    write_custom_biome_pack(
        home_a.path(),
        "custom-neon",
        "Custom Neon",
        "#0f0a1f",
        "#22d3ee",
    )?;

    let mut store_a = DisplayPackStore::new();
    let mut store_b = DisplayPackStore::new();
    assert_eq!(
        store_a.slot_canvas_mut().atlas().active_pack_rev(),
        store_a.pack_rev(),
        "DisplayPackStore::new() must synchronize SlotCanvas pack_rev immediately"
    );

    let report_a = store_a.reload_packs(home_a.path(), 1);
    assert!(report_a.notices.is_empty(), "notices: {:?}", report_a.notices);
    assert_eq!(report_a.fun_biomes_loaded, 1);

    let report_b = store_b.reload_packs(home_b.path(), 1);
    assert!(report_b.notices.is_empty());
    assert_eq!(report_b.fun_biomes_loaded, 0);

    let out_a = store_a.apply_selection(DisplaySelectionUpdate {
        biome_id: Some("custom-neon".into()),
        ..DisplaySelectionUpdate::default()
    });
    assert!(out_a.biome_applied);
    assert_eq!(out_a.effective_chrome_style, ChromeStyle::Pixel);

    let disp_a = store_a.resolve_display();
    assert_eq!(disp_a.theme.palette_id, "custom-neon");
    assert_eq!(disp_a.theme.tokens.bg, ColorRgba::rgb(0x0f, 0x0a, 0x1f));
    assert_eq!(disp_a.theme.tokens.accent, ColorRgba::rgb(0x22, 0xd3, 0xee));
    assert_eq!(disp_a.presentation.rim_glow, ColorRgba::rgb(0x22, 0xd3, 0xee));
    assert!(disp_a.theme.biome_art().is_some());

    // Instance B must NOT see Instance A's custom-neon pack or artwork.
    assert!(!store_b.has_runtime_biome("custom-neon"));
    let out_b = store_b.apply_selection(DisplaySelectionUpdate {
        biome_id: Some("custom-neon".into()),
        ..DisplaySelectionUpdate::default()
    });
    assert!(!out_b.biome_applied);
    let disp_b = store_b.resolve_display();
    assert_eq!(disp_b.theme.palette_id, DEFAULT_BIOME);
    assert_eq!(disp_b.theme.chrome_style, ChromeStyle::Minimal);
    assert!(disp_b.theme.biome_art().is_none());

    // End-to-end MuxRuntime build_scene isolation across A and B.
    let mut rt_a = MuxRuntime::new(
        ManualClock::new(1_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
    )?
    .with_owo_home(home_a.path().to_path_buf());
    let mut rt_b = MuxRuntime::new(
        ManualClock::new(1_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
    )?
    .with_owo_home(home_b.path().to_path_buf());

    let cfg = json!({ "display.biome": "custom-neon" });
    let cfg_obj = cfg.as_object().ok_or("cfg obj")?;
    assert_eq!(rt_a.apply_config_map(cfg_obj)?, ChromeStyle::Pixel);
    assert_eq!(rt_b.apply_config_map(cfg_obj)?, ChromeStyle::Minimal);
    let (scene_a, _) = rt_a.build_scene(1440, 900, 1.0)?;
    let (scene_b, _) = rt_b.build_scene(1440, 900, 1.0)?;
    assert_eq!(scene_a.chrome_style, ChromeStyle::Pixel);
    assert_eq!(scene_a.clear_color, ColorRgba::rgb(0x0f, 0x0a, 0x1f));
    assert_eq!(scene_b.chrome_style, ChromeStyle::Minimal);
    assert_ne!(scene_b.clear_color, scene_a.clear_color);

    // Fail-closed symlink pack rejection preserves LKG `custom-neon` on reload!
    #[cfg(unix)]
    {
        let evil_outside = TempDir::new("ac1-outside")?;
        let symlink_pack = home_a.path().join("packs").join("biomes").join("evil-link");
        std::os::unix::fs::symlink(evil_outside.path(), &symlink_pack)?;
        let report_lkg = store_a.reload_packs(home_a.path(), 2);
        assert!(
            report_lkg
                .notices
                .iter()
                .any(|n| n.contains("symlink")),
            "expected symlink rejection notice, got: {:?}",
            report_lkg.notices
        );
        assert!(
            store_a.has_runtime_biome("custom-neon"),
            "LKG custom-neon must survive sibling symlink rejection"
        );
        assert!(!store_a.has_runtime_biome("evil-link"));
    }

    Ok(())
}

#[test]
fn ac2_direct_slot_canvas_shm_corrupt_lkg_and_pack_rev_invalidation() -> TestResult {
    let tmp = TempDir::new("ac2-slot")?;
    write_buddy_sheet(tmp.path(), "owo_bot", [255, 140, 32, 255])?;
    write_custom_biome_pack(
        tmp.path(),
        "custom-arcade",
        "Custom Arcade",
        "#120820",
        "#e879f9",
    )?;

    let mut store = DisplayPackStore::new();
    let report1 = store.reload_packs(tmp.path(), 1);
    assert!(report1.notices.is_empty(), "notices: {:?}", report1.notices);
    assert_eq!(report1.buddies_loaded, 1);
    assert_eq!(store.pack_rev(), 1);
    assert!(store.buddies().has_buddy("owo_bot"));

    // Inactive habitat returns Ok(None) even when ambient/SHM data is present.
    let amb = AmbientSlotDescriptor {
        pack_rev: 1,
        frame_seq: 10,
        sprites: Vec::new(),
        quads: vec![CanvasQuadSpec {
            id: "amb_q".into(),
            kind: "habitat_ambient".into(),
            x: 8.0,
            y: 8.0,
            width: 32.0,
            height: 12.0,
            color: [94, 234, 212, 255],
        }],
    };
    store.apply_ambient_json(&serde_json::to_vec(&amb)?)?;
    assert!(store.sync_slot_frame(1_000, false)?.is_none());
    let amb_desc = store
        .sync_slot_frame(1_000, true)?
        .ok_or("expected ambient SlotDescriptor")?;
    assert_eq!(amb_desc.pack_rev, 1);
    assert_eq!(amb_desc.quads.len(), 1);
    assert_eq!(amb_desc.quads[0].id, "amb_q");

    // Attach real unlinked ShmRegion and publish OWOS binary frame directly through SlotCanvas.
    let shm_dir = tmp.path().join("shm");
    fs::create_dir_all(&shm_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))?;
    }
    let (writer, shm_fd) = ShmRegion::create_unlinked(&shm_dir, 16 * 1024)?;
    store.attach_shm_fd(&shm_fd)?;
    assert!(store.is_shm_attached());

    let owos_frame = ShmSlotFrame {
        frame_seq: 7,
        target_hz: 60,
        pack_rev: 1,
        sprites: Vec::new(),
        quads: vec![CanvasQuadSpec {
            id: "owos_box".into(),
            kind: "shm_quad".into(),
            x: 12.0,
            y: 12.0,
            width: 20.0,
            height: 20.0,
            color: [255, 106, 92, 255],
        }],
    };
    let _ = writer.write_slot(&owos_frame.encode_binary()?, 1)?;
    let owos_desc = store
        .sync_slot_frame(1_016, true)?
        .ok_or("expected OWOS SlotDescriptor")?;
    assert_eq!(
        store.transport_mode(),
        SlotTransportMode::ShmStream { target_hz: 60 }
    );
    assert_eq!(owos_desc.frame_seq, 7);
    assert_eq!(owos_desc.quads.len(), 1);
    assert_eq!(owos_desc.quads[0].color, ColorRgba::rgba(255, 106, 92, 255));

    // Publish ShmMinigameFrameView JSON directly through unified SlotCanvas::poll_shm.
    let mg_json = json!({
        "game_id": "crabby-jump",
        "tick": 12,
        "score": 25,
        "player_x": 140,
        "player_y": 220,
        "jumping": true,
        "obstacles": [{ "x": 360, "y": 280, "width": 24, "height": 32 }]
    });
    let _ = writer.write_slot(mg_json.to_string().as_bytes(), 1)?;
    let mg_desc = store
        .sync_slot_frame(1_032, true)?
        .ok_or("expected minigame SlotDescriptor")?;
    assert!(mg_desc.quads.iter().any(|q| q.id == "shm_mg_player"));
    assert!(mg_desc.quads.iter().any(|q| q.id == "shm_mg_obs_0"));

    // Corrupt SHM payload must increment fault count and preserve LKG minigame frame!
    let _ = writer.write_slot(b"OWOS\x01\x00corrupt", 1)?;
    let lkg_desc = store
        .sync_slot_frame(1_048, true)?
        .ok_or("corrupt SHM must preserve LKG frame")?;
    assert_eq!(store.corrupt_shm_frames(), 1);
    assert!(lkg_desc.quads.iter().any(|q| q.id == "shm_mg_player"));

    // Hot-reload to pack_rev = 2 MUST invalidate stale pack_rev = 1 SHM and ambient frames!
    let _ = store.reload_packs(tmp.path(), 2);
    assert_eq!(store.pack_rev(), 2);
    assert!(
        store.sync_slot_frame(1_064, true)?.is_none(),
        "pack_rev = 2 reload must invalidate stale pack_rev = 1 SHM and ambient frames"
    );

    // At pack_rev == 2, poll_shm MUST reject a stale `pack_rev: 0` OWOS frame and
    // apply_ambient_json MUST ignore a stale `pack_rev: 1` ambient descriptor.
    let stale_zero_owos = ShmSlotFrame {
        frame_seq: 99,
        target_hz: 60,
        pack_rev: 0,
        sprites: Vec::new(),
        quads: vec![CanvasQuadSpec {
            id: "stale_zero".into(),
            kind: "shm_quad".into(),
            x: 4.0,
            y: 4.0,
            width: 10.0,
            height: 10.0,
            color: [255, 0, 0, 255],
        }],
    };
    let _ = writer.write_slot(&stale_zero_owos.encode_binary()?, 2)?;
    assert!(
        store.sync_slot_frame(1_080, true)?.is_none(),
        "pack_rev == 0 SHM frame must not bypass active_rev == 2 check"
    );
    let stale_amb = AmbientSlotDescriptor {
        pack_rev: 1,
        frame_seq: 11,
        sprites: Vec::new(),
        quads: vec![CanvasQuadSpec {
            id: "stale_amb_q".into(),
            kind: "habitat_ambient".into(),
            x: 8.0,
            y: 8.0,
            width: 16.0,
            height: 16.0,
            color: [10, 20, 30, 255],
        }],
    };
    store.apply_ambient_json(&serde_json::to_vec(&stale_amb)?)?;
    assert!(
        store.sync_slot_frame(1_096, true)?.is_none(),
        "stale ambient descriptor (pack_rev 1 < active_rev 2) must be ignored"
    );

    // Detach SHM cleanly.
    store.detach_shm();
    assert!(!store.is_shm_attached());
    assert_eq!(store.transport_mode(), SlotTransportMode::Idle);

    // On-demand `"buddy_habitat"` atlas population: quad-only / idle does not inflate atlas,
    // while a sprite draw call referencing `"buddy_habitat"` populates it automatically.
    assert_eq!(store.atlas_used_bytes(), 0);
    let sprite_amb = AmbientSlotDescriptor {
        pack_rev: 2,
        frame_seq: 12,
        sprites: vec![SpriteDrawCall {
            id: "on_demand_buddy".into(),
            atlas_key: "buddy_habitat".into(),
            frame_index: 0,
            x: 16.0,
            y: 16.0,
            width: 32.0,
            height: 32.0,
            fallback_color: [255, 140, 32, 255],
        }],
        quads: Vec::new(),
    };
    store.apply_ambient_json(&serde_json::to_vec(&sprite_amb)?)?;
    let on_demand_desc = store
        .sync_slot_frame(1_112, true)?
        .ok_or("expected on-demand buddy_habitat sprite SlotDescriptor")?;
    assert!(store.atlas_used_bytes() > 0);
    assert!(on_demand_desc
        .sprites
        .iter()
        .any(|s| s.id == "on_demand_buddy"));

    // Single-decode habitat sprite: BoringShell renders `habitat_buddy_sprite` directly
    // without synthesizing or splicing `buddy_ambient_sprite`.
    let mut shell = BoringShell::new();
    let _ = shell.load_runtime_packs_from(tmp.path());
    assert!(shell.select_biome("custom-arcade"));
    shell.set_buddy_enabled(true);
    let (scene, _) = shell.build_scene(1440, 900, 1.0, 2_000)?;
    assert!(
        scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" && s.tex_w == 64 && s.tex_h == 64),
        "expected single decoded 64x64 habitat_buddy_sprite"
    );
    assert!(
        !scene.sprites.iter().any(|s| s.id == "buddy_ambient_sprite"),
        "retired buddy_ambient_sprite splice hack must not appear in ambient scene"
    );

    // When a live SHM minigame stream replaces Buddy, shadow + rim glow MUST be stripped too.
    let (mg_writer, mg_fd) = ShmRegion::create_unlinked(&shm_dir, 16 * 1024)?;
    shell.pack_store_mut().attach_shm_fd(&mg_fd)?;
    let _ = mg_writer.write_slot(mg_json.to_string().as_bytes(), 1)?;
    let (mg_scene, _) = shell.build_scene(1440, 900, 1.0, 2_016)?;
    assert!(
        !mg_scene
            .sprites
            .iter()
            .any(|s| s.id.starts_with("habitat_buddy_")),
        "replaces_buddy SHM frame must strip habitat_buddy_sprite"
    );
    assert!(
        !mg_scene.quads.iter().any(|q| q.id == "habitat_buddy_shadow"),
        "replaces_buddy SHM frame must strip habitat_buddy_shadow"
    );
    assert!(
        !mg_scene
            .glows
            .iter()
            .any(|g| g.id == "habitat_buddy_sprite_rim_glow"),
        "replaces_buddy SHM frame must strip habitat_buddy_sprite_rim_glow"
    );

    Ok(())
}

#[test]
fn ac3_ornament_validation_and_fail_closed_skin_without_post_pass() -> TestResult {
    let tmp = TempDir::new("ac3-skin")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;

    let mut rt = MuxRuntime::new_demo(
        ManualClock::new(10_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
    )?
    .with_owo_home(tmp.path().to_path_buf());

    // Start in active pixel biome `ancient-temple`.
    let _ = rt.apply_config_map(
        json!({ "display.biome": "ancient-temple" })
            .as_object()
            .ok_or("obj")?,
    )?;
    let base_cap = rt.capture(&CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(1440),
        height: Some(900),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;

    // (a) Valid `owo.skin-pack.v1` JSON with `z_index: 25, pointer_events: false` ornament.
    let valid_skin = json!({
        "schema": "owo.skin-pack.v1",
        "id": "neon-temple-v1",
        "label": "Neon Temple",
        "chrome_style": "pixel",
        "palette_id": "ancient-temple",
        "tokens": { "bg": "#110918", "accent": "#38bdf8" },
        "chrome": { "border_px": 2, "corner_radius_px": 0, "shadow_alpha": 140, "pixel_snapped": true },
        "ornaments": [
            {
                "id": "corner_vine",
                "x": 16.0,
                "y": 48.0,
                "width": 14.0,
                "height": 10.0,
                "color": "#84cc16",
                "z_index": 25,
                "pointer_events": false
            }
        ]
    })
    .to_string();

    // Attach a non-blocking PTY peer to verify OSC 10/11 theme color sync on `mux.skin` updates.
    let (mux_stream, mut peer) = UnixStream::pair()?;
    peer.set_nonblocking(true)?;
    rt.shell_mut()
        .terminal_mut()
        .attach_stream_with_decoder(mux_stream, ReplayFrameDecoder::Live)?;

    // Prime hit rects once before applying custom skin so we can observe hit_rect_rebuild_count().
    let _ = rt.build_scene(1440, 900, 1.0)?;
    let rebuilds_before_skin = rt.shell().hit_rect_rebuild_count();

    let eff = rt.apply_config_map(
        json!({ "mux.skin": valid_skin })
            .as_object()
            .ok_or("obj")?,
    )?;
    assert_eq!(eff, ChromeStyle::Pixel);
    // An `inject` right after `mux.skin` must observe a different `hit_rects_fingerprint`
    // and rebuild cached hit rects (whereas a second identical inject hits the cache).
    let noop_move: InjectBatchParams = serde_json::from_value(json!({
        "surface": "mux",
        "events": [{
            "kind": "pointer_move",
            "x": 10.0,
            "y": 10.0,
            "button": "left",
            "count": 0,
            "meta": false
        }]
    }))?;
    let _ = rt.inject(&noop_move)?;
    let rebuilds_after_skin = rt.shell().hit_rect_rebuild_count();
    assert!(
        rebuilds_after_skin > rebuilds_before_skin,
        "applying mux.skin must invalidate hit_rects_fingerprint"
    );
    let _ = rt.inject(&noop_move)?;
    assert_eq!(
        rt.shell().hit_rect_rebuild_count(),
        rebuilds_after_skin,
        "unchanged mux.skin must reuse cached hit_rects_fingerprint"
    );
    let (valid_scene, valid_rects) = rt.build_scene(1440, 900, 1.0)?;

    // Query terminal OSC 10/11 and assert the custom skin's `tokens` synced to VT palette!
    peer.write_all(b"\x1b]10;?\x07\x1b]11;?\x1b\\")?;
    let _ = rt.shell_mut().terminal_mut().poll_output()?;
    let mut osc_buf = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        match peer.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => osc_buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => return Err(Box::new(err)),
        }
    }
    let osc_replies = String::from_utf8(osc_buf)?;
    let skin_theme = rt.shell().resolved_theme();
    let expected_osc11 = format!(
        "\x1b]11;rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}",
        skin_theme.tokens.term_bg.r, skin_theme.tokens.term_bg.g, skin_theme.tokens.term_bg.b
    );
    assert!(
        osc_replies.contains(&expected_osc11),
        "expected OSC 11 reply {expected_osc11:?} after mux.skin apply, got {osc_replies:?}"
    );

    let valid_cap = rt.capture(&CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(1440),
        height: Some(900),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let valid_status = rt.status();

    assert_eq!(valid_scene.skin, "neon-temple-v1");
    assert_eq!(valid_scene.clear_color, ColorRgba::rgb(0x11, 0x09, 0x18));
    assert_eq!(valid_cap.skin, "neon-temple-v1");
    assert_eq!(
        valid_status.get("biome").and_then(Value::as_str),
        Some("ancient-temple")
    );
    assert_eq!(
        valid_status.get("skin").and_then(Value::as_str),
        Some("neon-temple-v1")
    );
    assert_eq!(
        valid_status.get("chrome_style").and_then(Value::as_str),
        Some("pixel")
    );
    assert_eq!(
        valid_scene
            .quads
            .iter()
            .filter(|q| q.kind == ORNAMENT_PASSTHROUGH_KIND)
            .count(),
        1,
        "valid passthrough ornament must be emitted directly during scene build"
    );
    assert_eq!(
        base_cap.layout_rects, valid_cap.layout_rects,
        "valid custom skin + ornament must preserve Strict Layout Invariant"
    );
    assert_eq!(
        Some(valid_rects),
        valid_cap.layout_rects,
        "build_scene and capture rects must agree"
    );

    // Unknown `display.biome` MUST fail closed and preserve the active custom `mux.skin`!
    let eff_unknown = rt.apply_config_map(
        json!({ "display.biome": "uninstalled-pack" })
            .as_object()
            .ok_or("obj")?,
    )?;
    assert_eq!(eff_unknown, ChromeStyle::Pixel);
    assert_eq!(
        rt.status().get("skin").and_then(Value::as_str),
        Some("neon-temple-v1"),
        "unknown display.biome must not wipe active custom mux.skin"
    );

    // Minimal custom skin with `palette_id: "paper-light"` derives `color_scheme == Some("paper-light")`.
    let paper_skin = json!({
        "schema": "owo.skin-pack.v1",
        "id": "paper-custom-skin",
        "label": "Paper Custom",
        "chrome_style": "minimal",
        "palette_id": "paper-light"
    })
    .to_string();
    assert_eq!(
        rt.apply_config_map(json!({ "mux.skin": paper_skin }).as_object().ok_or("obj")?)?,
        ChromeStyle::Minimal
    );
    let paper_theme = rt.shell().resolved_theme();
    assert_eq!(paper_theme.color_scheme.as_deref(), Some("paper-light"));
    assert_eq!(
        rt.status().get("biome").and_then(Value::as_str),
        Some("paper-light")
    );

    // Clearing `mux.skin` via `null` restores underlying `ancient-temple` cleanly.
    assert_eq!(
        rt.apply_config_map(json!({ "mux.skin": Value::Null }).as_object().ok_or("obj")?)?,
        ChromeStyle::Pixel
    );
    assert_eq!(
        rt.status().get("biome").and_then(Value::as_str),
        Some("ancient-temple")
    );
    assert!(
        rt.status().get("skin_fallback_notice").is_none(),
        "clearing mux.skin must clear skin_fallback_notice"
    );

    // Open BuddyPicker modal in pixel mode, then trigger fail-closed `mux.skin` — modal must dismiss!
    let _ = rt.apply_config_map(json!({ "buddy.enabled": true }).as_object().ok_or("obj")?)?;
    let _ = rt.build_scene(1440, 900, 1.0)?;
    let open_picker: InjectBatchParams = serde_json::from_value(json!({
        "surface": "mux",
        "events": [{
            "kind": "pointer_click",
            "x": 0.0,
            "y": 0.0,
            "button": "left",
            "count": 1,
            "target_id": "habitat_buddy",
            "meta": false
        }]
    }))?;
    let _ = rt.inject(&open_picker)?;
    assert!(
        rt.shell().buddy_picker_open(),
        "expected BuddyPicker open after clicking habitat_buddy"
    );
    let (picker_scene, _) = rt.build_scene(1440, 900, 1.0)?;
    assert!(
        picker_scene.quads.iter().any(|q| q.id == "buddy_picker_scrim")
            && picker_scene.quads.iter().any(|q| q.id == "buddy_picker"),
        "expected BuddyPicker buddy_picker_scrim + buddy_picker quads before fail-closed skin"
    );

    // (b) Invalid `mux.skin` specs (including > MAX_SKIN_ORNAMENTS and non-string JSON values)
    //     MUST fail closed to minimal `clean-studio` / `slate-dark` with 0 ornaments, dismissed
    //     habitat-only modals, non-empty fallback notice, and ZERO status/capture/scene divergence!
    let too_many_ornaments: Vec<Value> = (0..=MAX_SKIN_ORNAMENTS)
        .map(|i| {
            json!({
                "id": format!("orn_{i}"),
                "x": 4.0,
                "y": 4.0,
                "width": 8.0,
                "height": 8.0,
                "color": "#84cc16",
                "z_index": 25,
                "pointer_events": false
            })
        })
        .collect();
    let bad_skins: Vec<Value> = vec![
        // pointer_events: true
        Value::String(
            json!({
                "schema": "owo.skin-pack.v1",
                "id": "bad-pointer",
                "chrome_style": "pixel",
                "palette_id": "ancient-temple",
                "ornaments": [{
                    "id": "evil_hit", "x": 10.0, "y": 10.0, "width": 20.0, "height": 20.0,
                    "color": "#ff0000", "z_index": 25, "pointer_events": true
                }]
            })
            .to_string(),
        ),
        // z_index: 30
        Value::String(
            json!({
                "schema": "owo.skin-pack.v1",
                "id": "bad-z",
                "chrome_style": "pixel",
                "palette_id": "ancient-temple",
                "ornaments": [{
                    "id": "evil_z", "x": 10.0, "y": 10.0, "width": 20.0, "height": 20.0,
                    "color": "#ff0000", "z_index": 30, "pointer_events": false
                }]
            })
            .to_string(),
        ),
        // pixel_snapped: true with corner_radius_px: 4
        Value::String(
            json!({
                "schema": "owo.skin-pack.v1",
                "id": "bad-radius",
                "chrome_style": "pixel",
                "palette_id": "ancient-temple",
                "chrome": { "border_px": 2, "corner_radius_px": 4, "shadow_alpha": 128, "pixel_snapped": true }
            })
            .to_string(),
        ),
        // MAX_SKIN_ORNAMENTS + 1 (33 ornaments)
        Value::String(
            json!({
                "schema": "owo.skin-pack.v1",
                "id": "bad-count",
                "chrome_style": "pixel",
                "palette_id": "ancient-temple",
                "ornaments": too_many_ornaments
            })
            .to_string(),
        ),
        // corrupt JSON string
        Value::String("{not valid json".to_owned()),
        // non-string config value
        json!(12345),
    ];

    for bad in bad_skins {
        let eff_bad = rt.apply_config_map(
            json!({ "mux.skin": bad })
                .as_object()
                .ok_or("obj")?,
        )?;
        assert_eq!(eff_bad, ChromeStyle::Minimal);

        let (bad_scene, _) = rt.build_scene(1440, 900, 1.0)?;
        let bad_cap = rt.capture(&CaptureRequest {
            surface: Some("mux".into()),
            out_path: None,
            width: Some(1440),
            height: Some(900),
            scale: Some(1.0),
            include_layout_rects: true,
            host_id: None,
            extra: Map::new(),
        })?;
        let bad_status = rt.status();

        assert_eq!(bad_scene.skin, DEFAULT_BORING_SKIN);
        assert_eq!(bad_scene.chrome_style, ChromeStyle::Minimal);
        assert!(
            !rt.shell().buddy_picker_open()
                && !bad_scene.quads.iter().any(|q| q.id == "buddy_picker_scrim")
                && !bad_scene.quads.iter().any(|q| q.id == "buddy_picker"),
            "fail-closed minimal skin must dismiss habitat-only BuddyPicker modal"
        );
        assert_eq!(
            bad_scene
                .quads
                .iter()
                .filter(|q| q.kind == ORNAMENT_PASSTHROUGH_KIND)
                .count(),
            0,
            "invalid skin must emit 0 ornaments"
        );
        assert_eq!(bad_cap.skin, DEFAULT_BORING_SKIN);
        assert_eq!(bad_cap.chrome_style.as_deref(), Some("minimal"));
        assert_eq!(
            bad_status.get("biome").and_then(Value::as_str),
            Some(DEFAULT_BIOME),
            "MuxRuntime::status().biome must reflect fail-closed minimal palette"
        );
        assert_eq!(
            rt.shell().resolved_theme().color_scheme.as_deref(),
            Some("slate-dark"),
            "fail-closed minimal skin must resolve default slate-dark color scheme"
        );
        assert_eq!(
            bad_status.get("skin").and_then(Value::as_str),
            Some(DEFAULT_BORING_SKIN),
            "MuxRuntime::status().skin must match CaptureResult.skin"
        );
        assert_eq!(
            bad_status.get("chrome_style").and_then(Value::as_str),
            Some("minimal"),
            "MuxRuntime::status().chrome_style must match CaptureResult.chrome_style"
        );
        assert!(
            bad_status
                .get("skin_fallback_notice")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()),
            "invalid skin must publish non-empty skin_fallback_notice"
        );
        assert_eq!(
            base_cap.layout_rects, bad_cap.layout_rects,
            "fail-closed skin fallback must preserve Strict Layout Invariant"
        );
    }

    // Clearing `mux.skin` via empty string `""` also restores underlying `ancient-temple`.
    assert_eq!(
        rt.apply_config_map(json!({ "mux.skin": "" }).as_object().ok_or("obj")?)?,
        ChromeStyle::Pixel
    );
    assert_eq!(
        rt.status().get("biome").and_then(Value::as_str),
        Some("ancient-temple")
    );
    assert!(rt.status().get("skin_fallback_notice").is_none());

    Ok(())
}

#[test]
fn ac4_consolidated_per_biome_presentation_rules_and_custom_pack_defaults() -> TestResult {
    let tmp = TempDir::new("ac4-pres")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;
    write_custom_biome_pack(
        tmp.path(),
        "custom-sunset",
        "Custom Sunset",
        "#1c1024",
        "#fb7185",
    )?;

    let mut store = DisplayPackStore::new();
    let report = store.reload_packs(tmp.path(), 1);
    assert!(report.notices.is_empty(), "notices: {:?}", report.notices);

    // Every shipped pixel biome resolves distinct canonical presentation through DisplayPackStore.
    for biome_id in common::SHIPPED_BIOME_IDS {
        let out = store.apply_selection(DisplaySelectionUpdate {
            biome_id: Some((*biome_id).into()),
            ..DisplaySelectionUpdate::default()
        });
        assert!(out.biome_applied, "failed to select {biome_id}");
        let disp = store.resolve_display();
        let canonical = biome_presentation(biome_id);
        assert_eq!(disp.presentation, canonical);
        assert_ne!(disp.presentation.status_pip, BiomeStatusPipStyle::Default);
        assert!(!disp.presentation.thought.is_empty());
        assert!(!disp.presentation.props.0.prop_id.is_empty());
        assert!(!disp.presentation.props.1.prop_id.is_empty());
    }

    // Custom user biome `custom-sunset` derives deterministic accent-matched presentation
    // without touching any secondary hardcoded match table!
    let custom_out = store.apply_selection(DisplaySelectionUpdate {
        biome_id: Some("custom-sunset".into()),
        ..DisplaySelectionUpdate::default()
    });
    assert!(custom_out.biome_applied);
    let custom_disp = store.resolve_display();
    assert_eq!(
        custom_disp.presentation.rim_glow,
        custom_disp.theme.tokens.accent,
        "custom biome rim_glow must derive consistently from its resolved accent token"
    );
    assert_eq!(
        custom_disp.presentation.frame_chrome.outer_outline,
        custom_disp.theme.tokens.bg
    );
    assert_eq!(
        custom_disp.presentation.status_pip,
        BiomeStatusPipStyle::Default
    );
    assert!(!custom_disp.presentation.thought.is_empty());

    // Canonical alias & fuzzy alias resolution lives in DisplayPackStore.
    assert!(biome_alias_candidates("neon").contains(&"cyber-arcade"));
    assert_eq!(fuzzy_biome_alias_match("haloween"), Some("halloween"));

    // Live BoringShell::build_scene for `custom-sunset` MUST emit derived custom frame chrome
    // (`outer_outline == #1c1024`, bevel accent `#fb7185`) and buddy rim glow (`#fb7185`),
    // NOT hardcoded Ancient Temple `#120d0a` / `#ff9f1c`!
    write_buddy_sheet(tmp.path(), "owo_bot", [255, 140, 32, 255])?;
    let mut shell = BoringShell::new();
    let _ = shell.load_runtime_packs_from(tmp.path());
    assert!(shell.select_biome("custom-sunset"));
    shell.set_buddy_enabled(true);
    let (scene, _) = shell.build_scene(1440, 900, 1.0, 3_000)?;
    let left_rail = scene
        .quads
        .iter()
        .find(|q| q.id == "left_rail")
        .ok_or("missing left_rail quad")?;
    assert_eq!(
        left_rail.outer_outline_color,
        Some(ColorRgba::rgb(0x1c, 0x10, 0x24)),
        "custom-sunset left_rail outer_outline_color must match derived bg #1c1024"
    );
    let bevel = left_rail
        .bevel_top_left
        .ok_or("custom-sunset left_rail missing pixel bevel_top_left")?;
    assert_eq!(
        (bevel.r, bevel.g, bevel.b),
        (0xfb, 0x71, 0x85),
        "custom-sunset left_rail bevel_top_left RGB must derive from accent #fb7185"
    );
    let rim_glow = scene
        .glows
        .iter()
        .find(|g| g.id == "habitat_buddy_sprite_rim_glow")
        .ok_or("missing habitat_buddy_sprite_rim_glow in custom-sunset scene")?;
    assert_eq!(
        (
            rim_glow.inner_color.r,
            rim_glow.inner_color.g,
            rim_glow.inner_color.b
        ),
        (0xfb, 0x71, 0x85),
        "custom-sunset buddy rim glow must match derived accent #fb7185, not ancient-temple #ff9f1c"
    );

    Ok(())
}

#[test]
fn ac5_apply_selection_reduce_motion_and_active_buddy_sync() -> TestResult {
    let tmp = TempDir::new("ac5-sync")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;
    write_buddy_sheet(tmp.path(), "owo_bot", [255, 140, 32, 255])?;
    write_buddy_sheet(tmp.path(), "neko", [120, 220, 255, 255])?;

    // Exercise all 6 fields of DisplayPackStore::apply_selection directly.
    let mut store = DisplayPackStore::new();
    let _ = store.reload_packs(tmp.path(), 1);
    let out = store.apply_selection(DisplaySelectionUpdate {
        biome_id: Some("minimal".into()),
        color_scheme: Some("paper-light".into()),
        custom_palette: Some(Some(json!({ "bg": "#111111", "accent": "#ff00aa" }))),
        custom_skin_json: None,
        active_buddy_id: Some("neko".into()),
        reduce_motion: Some(true),
    });
    assert!(out.biome_applied);
    assert!(out.color_scheme_applied);
    assert!(out.custom_palette_error.is_none());
    assert!(store.reduce_motion());
    assert_eq!(
        store.active_buddy_sheet().map(|s| s.key().to_owned()),
        Some("neko".to_owned())
    );

    // Invalid custom_palette returns a 3-part error and preserves LKG palette.
    let bad_pal = store.apply_selection(DisplaySelectionUpdate {
        custom_palette: Some(Some(json!("not-an-object"))),
        ..DisplaySelectionUpdate::default()
    });
    assert!(bad_pal.custom_palette_error.is_some());

    // BoringShell::sync_shell_from_settings propagates reduce_motion to DisplayPackStore/SlotCanvas,
    // and apply_persisted_workspace keeps BoringShell::buddy_sheet() synced with left_rail helper!
    let mut shell = BoringShell::new();
    let _ = shell.load_runtime_packs_from(tmp.path());
    let _ = shell
        .settings_mut()
        .set_value("display.biome", json!("ancient-temple"), 4_999)?;
    let _ = shell
        .settings_mut()
        .set_value("display.reduce_motion", json!(true), 5_000)?;
    let _ = shell
        .settings_mut()
        .set_value("buddy.enabled", json!(true), 5_001)?;
    shell.sync_shell_from_settings();
    assert!(
        shell.pack_store().reduce_motion(),
        "sync_shell_from_settings must sync reduce_motion into DisplayPackStore/SlotCanvas"
    );

    let mut ws = shell.persisted_workspace_state();
    ws.habitat_buddy_id = Some("neko".to_owned());
    shell.apply_persisted_workspace(ws);
    assert_eq!(shell.left_rail().habitat().helper_buddy_id(), "neko");
    assert_eq!(
        shell.buddy_sheet().map(|s| s.key().to_owned()),
        Some("neko".to_owned()),
        "BoringShell::buddy_sheet() must match left_rail.habitat().helper_buddy_id() after apply_persisted_workspace"
    );

    Ok(())
}

#[test]
fn structural_deletion_and_single_owner_ratchet_guard() -> TestResult {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let forbidden_symbols = [
        "WiredHabitatSlotBridge",
        "HabitatBridgeState",
        "trait MuxSlotBridge",
        "BoringSlotBridge",
        "register_slot_bridge",
        "fn apply_to_scene",
        "fn biome_store",
        "fn set_display(&mut self, skin:",
        "enum MuxSlotId",
        "buddy_ambient_sprite",
    ];

    for entry in fs::read_dir(&src_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        for sym in forbidden_symbols {
            assert!(
                !text.contains(sym),
                "deleted symbol '{sym}' must not exist in {}",
                path.display()
            );
        }
    }

    // Verify zero hardcoded per-biome presentation tables or `match biome_id` branches remain
    // in the 5 retired files.
    let no_biome_table_files = [
        ("render_target.rs", "fn biome_frame_chrome("),
        ("render_target.rs", "match biome_id"),
        ("px_icon.rs", "\"ancient-temple\" =>"),
        ("px_icon.rs", "match biome_id"),
        ("left_rail.rs", "\"telemetry-console\""),
        ("left_rail.rs", "match biome_id"),
        ("atlas_cache.rs", "b\"cyber-arcade\" =>"),
        ("atlas_cache.rs", "match biome_id"),
        ("shell.rs", "fn biome_alias_candidates("),
        ("shell.rs", "fn fuzzy_biome_alias_match("),
        ("shell.rs", "match biome_id"),
    ];
    for (file, pattern) in no_biome_table_files {
        let text = fs::read_to_string(src_dir.join(file))?;
        assert!(
            !text.contains(pattern),
            "scattered per-biome table '{pattern}' must be consolidated out of {file} into display_pack_store.rs"
        );
    }

    // Verify BuddyCatalog::global() is never referenced in runtime display/render files.
    for file in [
        "main.rs",
        "left_rail.rs",
        "right_panel.rs",
        "shell.rs",
        "runtime_bridge.rs",
    ] {
        let text = fs::read_to_string(src_dir.join(file))?;
        assert!(
            !text.contains("BuddyCatalog::global()"),
            "BuddyCatalog::global() must not be referenced in {file}; route through DisplayPackStore"
        );
    }

    Ok(())
}
