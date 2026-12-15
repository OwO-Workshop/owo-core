//! Option A separation & runtime `$OWO_HOME/packs/` loader TDD suite
//! (`OwO-Workshop/owo-core-v2#135`, `CHARTER.md` §§4–5).

mod common;

use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::Clock;
use owo_mux::atlas_cache::{decode_png_rgba, BuddyCatalog, BuddyPose};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::biome_art::{
    append_biome_backdrop, append_dressing_room_scene, append_habitat_room_scene,
    append_helper_hallway_scene, append_modal_ornaments, append_primary_frame_ornaments,
    build_delete_fx_overlay, PrimaryFrameRects,
};
use owo_mux::clock::ManualClock;
use owo_mux::headless::encode_rgba_png;
use owo_mux::pack_loader::load_runtime_packs;
use owo_mux::palette::{PaletteKind, PaletteRegistry, DEFAULT_BORING_PALETTE};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, Rect, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
    Z_MODAL,
};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::{load_buddy_sprite_sheet, BoringShell};
use owo_mux::DisplayMode;
use serde_json::json;

type TestResult = Result<(), Box<dyn Error>>;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("owo-mux-135-{label}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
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

fn make_solid_sheet_png(
    width: u32,
    height: u32,
    color: [u8; 4],
) -> Result<Vec<u8>, Box<dyn Error>> {
    let pixel_count = (width as usize) * (height as usize);
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for _ in 0..pixel_count {
        rgba.extend_from_slice(&color);
    }
    Ok(encode_rgba_png(width, height, &rgba)?)
}

fn write_valid_biome_pack(
    dir: &Path,
    id: &str,
    name: &str,
    bg_hex: &str,
    accent_hex: &str,
) -> TestResult {
    fs::create_dir_all(dir)?;
    let manifest = json!({
        "schema": "owo.biome-pack.v1",
        "id": id,
        "name": name,
        "mode": "pixel",
        "palette": {
            "bg": bg_hex,
            "surface": "#161b22",
            "chrome": "#1f2630",
            "border": "#30363d",
            "accent": accent_hex,
            "glow": "rgba(56, 189, 248, 0.4)",
            "text": "#f0f6fc",
            "muted": "#8b949e"
        },
        "frame_style": {
            "border_width": 2,
            "border_radius": 0
        }
    });
    fs::write(
        dir.join("biome.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(())
}

fn write_valid_buddy_pack(dir: &Path, id: &str, label: &str, sheet_rgba: [u8; 4]) -> TestResult {
    fs::create_dir_all(dir)?;
    let png = make_solid_sheet_png(512, 256, sheet_rgba)?;
    fs::write(dir.join("sheet.png"), &png)?;
    let manifest = json!({
        "schema": "owo.buddy-personality.v1",
        "id": id,
        "label": label,
        "trait": "Forest Scout",
        "bio": "Custom runtime buddy loaded directly from disk packs.",
        "sprite": {
            "sheet_path": "sheet.png",
            "frame_w": 64,
            "frame_h": 64,
            "animations": {
                "idle": { "row": 0, "frames": 8, "fps": 8.0, "loop": true },
                "walk": { "row": 1, "frames": 8, "fps": 8.0, "loop": true },
                "work": { "row": 0, "frames": 8, "fps": 8.0, "loop": true },
                "sleep": { "row": 2, "frames": 8, "fps": 2.0, "loop": true },
                "react": { "row": 3, "frames": 8, "fps": 9.0, "loop": false }
            }
        },
        "pace": {
            "speed": 1.0,
            "nap_chance": 0.2
        },
        "quips": {
            "idle": ["Ready in the moss."],
            "work": ["Compiling cleanly."],
            "react": ["Found a pack!"]
        }
    });
    fs::write(
        dir.join("buddy.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(())
}

#[test]
fn base_boring_build_has_zero_embedded_pngs_and_empty_catalog() -> TestResult {
    let tmp = TempDir::new("empty-base")?;
    let shell = BoringShell::new();
    assert_eq!(shell.effective_display_mode(), DisplayMode::Boring);
    assert_eq!(shell.fun_assets_loaded(), 0);
    assert_eq!(shell.palette_registry().boring_palettes().len(), 4);

    assert!(
        shell.buddy_catalog().is_empty(),
        "base Boring build must boot with an empty BuddyCatalog"
    );
    assert!(
        shell.palette_registry().fun_biomes().is_empty(),
        "base Boring build must ship 0 hardcoded Fun biomes"
    );
    assert!(
        owo_mux::biome_art::ALL_BIOME_IDS.is_empty(),
        "base Boring build must compile 0 hardcoded Fun biome IDs"
    );
    assert!(
        !shell.has_fun_packs(),
        "base Boring build without disk packs must report has_fun_packs() == false"
    );
    assert!(
        load_buddy_sprite_sheet(Some(tmp.path()), "owo_bot", 1).is_err(),
        "base Boring build must NOT fall back to embedded buddy PNGs"
    );
    assert!(
        load_buddy_sprite_sheet(Some(tmp.path()), "pincer", 1).is_err(),
        "base Boring build must NOT fall back to embedded pincer PNG"
    );
    // Requesting Fun mode for a missing biome pack falls back cleanly to Boring mode (never panics).
    let resolved = shell.palette_registry().resolve(
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        "nonexistent-biome",
        true,
    );
    assert_eq!(resolved.mode, DisplayMode::Boring);
    assert_eq!(resolved.palette_id, DEFAULT_BORING_PALETTE);
    assert_eq!(resolved.fun_assets_loaded, 0);

    Ok(())
}

#[test]
fn all_10_shipped_biome_packs_load_from_disk_and_missing_falls_back_to_boring() -> TestResult {
    assert!(
        owo_mux::biome_art::ALL_BIOME_IDS.is_empty(),
        "release/default build must compile 0 biome IDs"
    );

    let tmp = TempDir::new("shipped-10-biomes")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;

    let mut shell = BoringShell::new();
    shell.set_buddy_installed(true);
    let report = shell.load_runtime_packs_from(tmp.path());
    assert!(
        report.notices.is_empty(),
        "all 10 shipped biome packs + 16 buddy packs must load with 0 notices, got: {:?}",
        report.notices
    );
    assert_eq!(report.fun_biomes_loaded, 10);
    assert_eq!(shell.palette_registry().fun_biomes().len(), 10);

    let mut target = SceneRasterTarget::new()?;
    let mut hashes = HashSet::new();
    for biome_id in common::SHIPPED_BIOME_IDS {
        assert!(
            shell
                .palette_registry()
                .get(PaletteKind::Fun, biome_id)
                .is_some(),
            "missing loaded biome '{biome_id}' in PaletteRegistry"
        );
        assert!(
            owo_mux::biome_art::has_runtime_biome(biome_id),
            "missing loaded biome '{biome_id}' in biome_art"
        );
        let theme = shell.palette_registry().resolve(
            DisplayMode::Fun,
            DEFAULT_BORING_PALETTE,
            biome_id,
            true,
        );
        assert_eq!(theme.mode, DisplayMode::Fun);
        assert_eq!(theme.palette_id, biome_id);

        let mut scene = RenderScene::new(
            400,
            300,
            1.0,
            theme.tokens.bg,
            "pixel-biome",
            DisplayMode::Fun,
        );
        append_biome_backdrop(&mut scene, biome_id, 400.0, 300.0, 500, false);
        append_habitat_room_scene(&mut scene, biome_id, Rect::new(10.0, 60.0, 268.0, 92.0), 500, false);
        append_primary_frame_ornaments(
            &mut scene,
            biome_id,
            PrimaryFrameRects::new(
                Rect::new(8.0, 8.0, 384.0, 44.0),
                Rect::new(8.0, 58.0, 120.0, 230.0),
                Rect::new(134.0, 58.0, 140.0, 230.0),
                Some(Rect::new(280.0, 58.0, 112.0, 230.0)),
            ),
            500,
            false,
        );
        append_modal_ornaments(&mut scene, biome_id, Rect::new(60.0, 60.0, 280.0, 180.0), 500, false);
        append_helper_hallway_scene(&mut scene, biome_id, Rect::new(50.0, 160.0, 300.0, 44.0), 500, false);
        append_dressing_room_scene(&mut scene, biome_id, Rect::new(80.0, 210.0, 220.0, 40.0), Z_MODAL);
        let fx = build_delete_fx_overlay(
            "sess",
            biome_id,
            DisplayMode::Fun,
            false,
            900,
            Rect::new(10.0, 10.0, 140.0, 31.0),
            42,
        );
        assert!(fx.sprite.rgba_pixels.iter().any(|&b| b != 0));
        let frame = target.render_frame(&scene)?;
        hashes.insert(frame.rgba_pixels);
    }
    assert_eq!(
        hashes.len(),
        10,
        "all 10 runtime biome packs must render distinct frames"
    );

    // Missing biome falls back cleanly to Boring mode without panicking.
    let missing = shell.palette_registry().resolve(
        DisplayMode::Fun,
        DEFAULT_BORING_PALETTE,
        "does-not-exist",
        true,
    );
    assert_eq!(missing.mode, DisplayMode::Boring);
    assert_eq!(missing.palette_id, DEFAULT_BORING_PALETTE);
    assert_eq!(missing.fun_assets_loaded, 0);
    Ok(())
}

#[test]
fn runtime_packs_discover_validate_and_render_custom_biome_and_buddy() -> TestResult {
    let tmp = TempDir::new("runtime-packs")?;
    let packs_dir = tmp.path().join("packs");
    write_valid_biome_pack(
        &packs_dir.join("neon-oasis"),
        "neon-oasis",
        "Neon Oasis",
        "#0a0f18",
        "#38bdf8",
    )?;
    write_valid_buddy_pack(
        &packs_dir.join("moss_fox"),
        "moss_fox",
        "Moss Fox",
        [0x34, 0xd3, 0x99, 0xff],
    )?;

    let target = SceneRasterTarget::new()?;
    let mut rt = MuxRuntime::new(
        ManualClock::new(1_000),
        target,
        MockAudioBackend::new(),
        true,
    )?
    .with_owo_home(tmp.path().to_path_buf());

    assert!(
        rt.shell().pack_load_notices().is_empty(),
        "valid packs should produce zero notices: {:?}",
        rt.shell().pack_load_notices()
    );
    let biome_desc = rt
        .shell()
        .palette_registry()
        .get(PaletteKind::Fun, "neon-oasis")
        .ok_or("expected custom biome 'neon-oasis' in PaletteRegistry")?;
    assert_eq!(biome_desc.tokens.bg, ColorRgba::rgb(0x0a, 0x0f, 0x18));
    assert_eq!(biome_desc.tokens.accent, ColorRgba::rgb(0x38, 0xbd, 0xf8));

    assert!(
        rt.shell().buddy_catalog().has_buddy("moss_fox"),
        "expected custom buddy 'moss_fox' in BuddyCatalog"
    );
    let frame = rt
        .shell()
        .buddy_catalog()
        .frame_rgba("moss_fox", BuddyPose::Typing, 0)
        .ok_or("expected decoded 64x64 frame for moss_fox")?;
    assert_eq!(frame.len(), 64 * 64 * 4);
    assert_eq!(&frame[0..4], &[0x34, 0xd3, 0x99, 0xff]);

    // Select custom biome & custom buddy in Fun mode and verify Boring/Fun layout invariance.
    let (_, boring_rects) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(rt.shell_mut().select_fun_biome("neon-oasis"));
    assert!(rt.shell_mut().select_helper_buddy("moss_fox"));
    let _ = rt.apply_config_map(
        json!({ "display.mode": "fun", "display.biome": "neon-oasis" })
            .as_object()
            .ok_or("config object")?,
    )?;
    assert_eq!(rt.display_mode(), DisplayMode::Fun);

    let (fun_scene, fun_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert_eq!(boring_rects, fun_rects, "§3.4 layout invariance must hold");
    assert_eq!(fun_scene.clear_color, ColorRgba::rgb(0x0a, 0x0f, 0x18));
    let hab_sprite = fun_scene
        .sprites
        .iter()
        .find(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite")
        .ok_or("expected rendered custom buddy sprite in Fun scene")?;
    assert_eq!(hab_sprite.tex_w, 64);
    assert_eq!(hab_sprite.tex_h, 64);
    assert_eq!(&hab_sprite.rgba_pixels[0..4], &[0x34, 0xd3, 0x99, 0xff]);

    Ok(())
}

#[test]
fn custom_boring_palette_loads_from_global_palettes_with_zero_fun_assets() -> TestResult {
    let tmp = TempDir::new("boring-palettes")?;
    let palettes_dir = tmp.path().join("global").join("palettes");
    fs::create_dir_all(&palettes_dir)?;
    let custom_json = json!({
        "id": "midnight-slate",
        "label": "Midnight Slate",
        "tag": "CUSTOM BORING",
        "tokens": {
            "bg": "#0b101a",
            "panel": "#131b2b",
            "accent": "#60a5fa",
            "text": "#f1f5f9",
            "muted": "#94a3b8"
        }
    });
    fs::write(
        palettes_dir.join("midnight-slate.json"),
        serde_json::to_vec_pretty(&custom_json)?,
    )?;

    // Also drop a Fun biome in packs/ to prove Boring mode (buddy_installed=false) ignores Fun packs.
    write_valid_biome_pack(
        &tmp.path().join("packs").join("ignored-fun"),
        "ignored-fun",
        "Ignored Fun",
        "#0c0a14",
        "#f472b6",
    )?;

    let mut shell = BoringShell::new();
    let report = shell.load_runtime_packs_from(tmp.path());
    assert_eq!(report.boring_palettes_loaded, 1);
    assert_eq!(report.fun_packs_loaded(), 0);
    assert!(report.notices.is_empty());
    assert!(shell.select_boring_palette("midnight-slate"));
    assert_eq!(shell.palette_id(), "midnight-slate");
    assert_eq!(shell.fun_assets_loaded(), 0);
    assert!(
        shell
            .palette_registry()
            .get(PaletteKind::Fun, "ignored-fun")
            .is_none(),
        "Fun packs must not load while buddy_installed == false"
    );
    let theme = shell.resolved_theme();
    assert_eq!(theme.mode, DisplayMode::Boring);
    assert_eq!(theme.tokens.bg, ColorRgba::rgb(0x0b, 0x10, 0x1a));
    assert_eq!(theme.fun_assets_loaded, 0);

    Ok(())
}

#[test]
fn malformed_symlinks_traversal_and_invalid_pngs_fail_closed_preserving_lkg() -> TestResult {
    let tmp = TempDir::new("fail-closed")?;
    let packs_dir = tmp.path().join("packs");
    let palettes_dir = tmp.path().join("global").join("palettes");
    let outside_dir = tmp.path().join("outside");
    fs::create_dir_all(&packs_dir)?;
    fs::create_dir_all(&palettes_dir)?;
    fs::create_dir_all(&outside_dir)?;

    // 1. Seed valid LKG custom Boring palette, Fun biome, and Fun buddy.
    fs::write(
        palettes_dir.join("good-boring.json"),
        r##"{"id":"good-boring","label":"Good Boring","tokens":{"bg":"#10141c","panel":"#182030","accent":"#5b8def"}}"##,
    )?;
    write_valid_biome_pack(
        &packs_dir.join("lkg-biome"),
        "lkg-biome",
        "LKG Biome",
        "#0d1117",
        "#2dd4bf",
    )?;
    write_valid_buddy_pack(
        &packs_dir.join("lkg_buddy"),
        "lkg_buddy",
        "LKG Buddy",
        [0xff, 0x9f, 0x1c, 0xff],
    )?;

    // 2. Seed hostile / malformed entries alongside valid LKG packs:
    // (a) Symlinked Boring palette JSON
    let outside_pal = outside_dir.join("secret.json");
    fs::write(
        &outside_pal,
        r##"{"id":"evil-symlink-pal","tokens":{"bg":"#000000","panel":"#111111","accent":"#ffffff"}}"##,
    )?;
    symlink(&outside_pal, palettes_dir.join("evil-symlink.json"))?;

    // (b) Malformed JSON pack
    let bad_json_dir = packs_dir.join("malformed-biome");
    fs::create_dir_all(&bad_json_dir)?;
    fs::write(bad_json_dir.join("biome.json"), "{ not valid json")?;

    // (c) Symlinked asset inside a buddy pack
    let outside_png = outside_dir.join("escape.png");
    fs::write(
        &outside_png,
        make_solid_sheet_png(512, 256, [1, 2, 3, 255])?,
    )?;
    let sym_buddy_dir = packs_dir.join("symlink_buddy");
    write_valid_buddy_pack(&sym_buddy_dir, "symlink_buddy", "Sym", [9, 9, 9, 255])?;
    fs::remove_file(sym_buddy_dir.join("sheet.png"))?;
    symlink(&outside_png, sym_buddy_dir.join("sheet.png"))?;

    // (d) Path traversal in buddy manifest
    let trav_dir = packs_dir.join("traversal_buddy");
    fs::create_dir_all(&trav_dir)?;
    let trav_manifest = json!({
        "schema": "owo.buddy-personality.v1",
        "id": "traversal_buddy",
        "label": "Traversal",
        "trait": "Bad Path",
        "bio": "Attempts parent directory traversal in sheet_path.",
        "sprite": {
            "sheet_path": "../../outside/escape.png",
            "frame_w": 64,
            "frame_h": 64,
            "animations": {
                "idle": { "row": 0, "frames": 8, "fps": 8.0, "loop": true },
                "walk": { "row": 1, "frames": 8, "fps": 8.0, "loop": true },
                "work": { "row": 0, "frames": 8, "fps": 8.0, "loop": true },
                "sleep": { "row": 2, "frames": 8, "fps": 2.0, "loop": true },
                "react": { "row": 3, "frames": 8, "fps": 9.0, "loop": false }
            }
        },
        "pace": { "speed": 1.0, "nap_chance": 0.1 },
        "quips": { "idle": ["x"], "work": ["x"], "react": ["x"] }
    });
    fs::write(
        trav_dir.join("buddy.json"),
        serde_json::to_vec_pretty(&trav_manifest)?,
    )?;

    // (e) Corrupt PNG bytes in buddy pack
    let bad_png_dir = packs_dir.join("corrupt_png_buddy");
    write_valid_buddy_pack(&bad_png_dir, "corrupt_png_buddy", "BadPng", [5, 5, 5, 255])?;
    fs::write(bad_png_dir.join("sheet.png"), b"not-a-png-header")?;

    // (f) Symlinked pack directory
    let outside_pack = outside_dir.join("outside-biome");
    write_valid_biome_pack(
        &outside_pack,
        "outside-biome",
        "Outside Biome",
        "#0b0f16",
        "#38bdf8",
    )?;
    symlink(&outside_pack, packs_dir.join("linked-outside-biome"))?;

    // (g) Remote URL inside pack manifest (Zone B1 zero-network violation)
    let url_dir = packs_dir.join("remote-url-biome");
    fs::create_dir_all(&url_dir)?;
    let url_manifest = json!({
        "schema": "owo.biome-pack.v1",
        "id": "remote-url-biome",
        "name": "https://evil.invalid/biome",
        "mode": "pixel",
        "palette": {
            "bg": "#0b0f16",
            "surface": "#161b22",
            "chrome": "#1f2630",
            "border": "#30363d",
            "accent": "#38bdf8",
            "glow": "rgba(56, 189, 248, 0.4)",
            "text": "#f0f6fc",
            "muted": "#8b949e"
        }
    });
    fs::write(
        url_dir.join("biome.json"),
        serde_json::to_vec_pretty(&url_manifest)?,
    )?;

    let mut reg = PaletteRegistry::new();
    let mut catalog = BuddyCatalog::new_empty();
    let report = load_runtime_packs(tmp.path(), true, 1, &mut reg, &mut catalog);

    // All valid LKG entries loaded cleanly:
    assert_eq!(report.boring_palettes_loaded, 1);
    assert_eq!(report.fun_biomes_loaded, 1);
    assert_eq!(report.buddies_loaded, 1);
    assert!(reg.get(PaletteKind::Boring, "good-boring").is_some());
    assert!(reg.get(PaletteKind::Fun, "lkg-biome").is_some());
    assert!(catalog.has_buddy("lkg_buddy"));

    // All 7 hostile/invalid entries rejected fail-closed into notices:
    assert!(
        report.notices.len() >= 7,
        "expected >= 7 fail-closed notices, got {}: {:?}",
        report.notices.len(),
        report.notices
    );
    assert!(reg.get(PaletteKind::Boring, "evil-symlink-pal").is_none());
    assert!(reg.get(PaletteKind::Fun, "outside-biome").is_none());
    assert!(reg.get(PaletteKind::Fun, "remote-url-biome").is_none());
    assert!(!catalog.has_buddy("symlink_buddy"));
    assert!(!catalog.has_buddy("traversal_buddy"));
    assert!(!catalog.has_buddy("corrupt_png_buddy"));

    // Overwriting lkg-biome with broken JSON on reload must preserve LKG entry in registry!
    fs::write(packs_dir.join("lkg-biome").join("biome.json"), "{broken")?;
    let report2 = load_runtime_packs(tmp.path(), true, 2, &mut reg, &mut catalog);
    assert!(
        reg.get(PaletteKind::Fun, "lkg-biome").is_some(),
        "corrupted reload must preserve existing LKG Fun biome"
    );
    assert!(
        catalog.has_buddy("lkg_buddy"),
        "corrupted reload must preserve existing LKG buddy"
    );
    assert!(
        report2.notices.iter().any(|n| n.contains("lkg-biome")),
        "expected notice for corrupted lkg-biome"
    );

    Ok(())
}

#[test]
fn notify_pack_rev_hot_reloads_new_and_updated_runtime_packs() -> TestResult {
    let tmp = TempDir::new("hot-reload")?;
    let packs_dir = tmp.path().join("packs");
    write_valid_biome_pack(
        &packs_dir.join("alpha-biome"),
        "alpha-biome",
        "Alpha Biome",
        "#0c1018",
        "#38bdf8",
    )?;
    write_valid_buddy_pack(
        &packs_dir.join("dyn_fox"),
        "dyn_fox",
        "Dyn Fox",
        [0x11, 0x22, 0x33, 0xff],
    )?;

    let clock = ManualClock::new(2_000);
    let _now = clock.now_ms();
    let target = SceneRasterTarget::new()?;
    let mut rt = MuxRuntime::new(clock, target, MockAudioBackend::new(), true)?
        .with_owo_home(tmp.path().to_path_buf());

    assert!(rt
        .shell()
        .palette_registry()
        .get(PaletteKind::Fun, "alpha-biome")
        .is_some());
    assert!(rt
        .shell()
        .palette_registry()
        .get(PaletteKind::Fun, "beta-biome")
        .is_none());
    let v1_frame = rt
        .shell()
        .buddy_catalog()
        .frame_rgba("dyn_fox", BuddyPose::Typing, 0)
        .ok_or("expected dyn_fox v1 frame")?;
    assert_eq!(&v1_frame[0..4], &[0x11, 0x22, 0x33, 0xff]);

    // Add a brand-new Fun biome AND update dyn_fox's sheet PNG on disk, then bump pack_rev!
    write_valid_biome_pack(
        &packs_dir.join("beta-biome"),
        "beta-biome",
        "Beta Biome",
        "#160c1a",
        "#e879f9",
    )?;
    let v2_png = make_solid_sheet_png(512, 256, [0xaa, 0xbb, 0xcc, 0xff])?;
    let (w, h, _) = decode_png_rgba(&v2_png)?;
    assert_eq!((w, h), (512, 256));
    fs::write(packs_dir.join("dyn_fox").join("sheet.png"), &v2_png)?;

    rt.notify_pack_rev(2);

    assert!(
        rt.shell()
            .palette_registry()
            .get(PaletteKind::Fun, "beta-biome")
            .is_some(),
        "notify_pack_rev must dynamically load newly added Fun biome pack"
    );
    let v2_frame = rt
        .shell()
        .buddy_catalog()
        .frame_rgba("dyn_fox", BuddyPose::Typing, 0)
        .ok_or("expected dyn_fox v2 frame")?;
    assert_eq!(
        &v2_frame[0..4],
        &[0xaa, 0xbb, 0xcc, 0xff],
        "notify_pack_rev must invalidate cached frames and reload updated buddy sheet pixels"
    );

    Ok(())
}
