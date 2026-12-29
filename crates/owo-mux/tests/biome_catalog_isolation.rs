//! Regression tests for `#589`: single source of truth for biomes/packs in `owo-packs` and
//! instance-local `DisplayPackStore` isolation in `owo-mux` (zero process-global `biome_art`
//! leakage, custom `rgb()`/`rgba()` biome pack headless capture, Strict Layout Invariant, and
//! cross-surface `display.biome` sync over isolated display-blind `owod`).

mod common;

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::CaptureRequest;
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::biome_art::{
    append_biome_frame_texture, append_modal_ornaments, biome_poof_duration_ms, biome_poof_style,
};
use owo_mux::clock::ManualClock;
use owo_mux::headless::HeadlessCaptureState;
use owo_mux::palette::{parse_color_rgba, PaletteRegistry, DEFAULT_BIOME};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{ColorRgba, Rect, RenderScene, Z_PANEL};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::BoringShell;
use owo_mux::ChromeStyle;
use owo_packs::HabitatPoofStyle;
use serde_json::{Map, Value};

type TestResult = Result<(), Box<dyn Error>>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> std::io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "owo-mux-589-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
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

fn write_custom_sunset_pack(owo_home: &Path, bg_css: &str, poof_ms: u64) -> TestResult {
    let dir = owo_home.join("packs").join("biomes").join("custom-sunset");
    fs::create_dir_all(dir.join("assets"))?;
    let manifest = serde_json::json!({
        "schema": "owo.biome-pack.v2",
        "id": "custom-sunset",
        "name": "Custom Sunset",
        "short_label": "Sunset",
        "tag": "CUSTOM SUNSET",
        "mode": "pixel",
        "chrome_style": "pixel",
        "show_habitat": true,
        "palette": {
            "bg": bg_css,
            "surface": "rgb(42, 24, 54)",
            "chrome": "rgb(56, 32, 72)",
            "border": "#a855f7",
            "accent": "#fb7185",
            "glow": "rgba(251, 113, 133, 0.5)",
            "text": "#fff1f2",
            "muted": "#f9a8d4"
        },
        "frame_style": {
            "border_width": 2,
            "border_radius": 0,
            "texture": {
                "kind": "h_lines",
                "id_prefix": "ftex_sunset",
                "color": "rgba(251, 113, 133, 0.25)",
                "step_x": 8.0,
                "step_y": 8.0,
                "width": 1.0,
                "height": 1.0,
                "offset_x": 0.0,
                "offset_y": 2.0
            }
        },
        "rooms": {
            "habitat_diorama": {
                "sky_stops": ["#1c1024", "#2a1836", "#382048"],
                "ground_asset": "assets/ground.png",
                "prop_left_frames": ["assets/la.png", "assets/lb.png"],
                "prop_right_frames": ["assets/ra.png", "assets/rb.png"],
                "accent_color": "#fb7185",
                "sub_color": "#a855f7",
                "poof": {
                    "style": "starlight",
                    "colors": ["#fb7185", "#fff1f2"],
                    "duration_ms": poof_ms
                }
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
    fs::write(
        dir.join("biome.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(())
}

#[test]
fn mux_palette_registry_matches_owo_packs_canonical_catalog_including_high_contrast() -> TestResult {
    let reg = PaletteRegistry::new();
    let expected_minimal = owo_packs::builtin_minimal_biomes();
    assert_eq!(expected_minimal.len(), 5);
    assert_eq!(reg.all_biomes().len(), 5);

    for desc in expected_minimal {
        let mux_desc = reg
            .get(&desc.id)
            .ok_or_else(|| format!("missing minimal biome '{}' in PaletteRegistry", desc.id))?;
        assert_eq!(mux_desc.chrome_style, ChromeStyle::Minimal);
        assert!(!mux_desc.show_habitat);
        assert_eq!(
            mux_desc.tokens.bg,
            ColorRgba::rgba(desc.palette.bg.r, desc.palette.bg.g, desc.palette.bg.b, desc.palette.bg.a)
        );
        assert_eq!(
            mux_desc.tokens.panel,
            ColorRgba::rgba(
                desc.palette.panel.r,
                desc.palette.panel.g,
                desc.palette.panel.b,
                desc.palette.panel.a
            )
        );
        assert_eq!(
            mux_desc.tokens.accent,
            ColorRgba::rgba(
                desc.palette.accent.r,
                desc.palette.accent.g,
                desc.palette.accent.b,
                desc.palette.accent.a
            )
        );
        assert_eq!(
            HeadlessCaptureState::validate_palette(&desc.id)?,
            desc.id,
            "HeadlessCaptureState::validate_palette must accept '{}'",
            desc.id
        );
    }

    assert!(reg.get("high-contrast").is_some());
    assert_eq!(
        parse_color_rgba("rgb(28, 16, 36)")?,
        ColorRgba::rgb(28, 16, 36)
    );
    Ok(())
}

#[test]
fn instance_local_display_pack_store_has_zero_cross_instance_leakage() -> TestResult {
    let home_a = TempDir::new("iso-a")?;
    let home_b = TempDir::new("iso-b")?;
    write_custom_sunset_pack(home_a.path(), "rgb(28, 16, 36)", 240)?;

    let mut shell_a = BoringShell::new();
    let report_a = shell_a.load_runtime_packs_from(home_a.path());
    assert!(report_a.notices.is_empty(), "notices: {:?}", report_a.notices);
    assert_eq!(report_a.fun_biomes_loaded, 1);

    // Instance B loads an empty `$OWO_HOME` and MUST NOT see Instance A's runtime pack or art!
    let mut shell_b = BoringShell::new();
    let report_b = shell_b.load_runtime_packs_from(home_b.path());
    assert!(report_b.notices.is_empty());
    assert_eq!(report_b.fun_biomes_loaded, 0);

    assert!(shell_a.pack_store().has_runtime_biome("custom-sunset"));
    assert!(
        !shell_b.pack_store().has_runtime_biome("custom-sunset"),
        "Instance B must NEVER observe Instance A's loaded biome artwork"
    );
    assert!(shell_a.select_biome("custom-sunset"));
    assert!(
        !shell_b.select_biome("custom-sunset"),
        "Instance B must fail closed when selecting a biome loaded only in Instance A"
    );
    assert_eq!(shell_b.active_biome_id(), DEFAULT_BIOME);

    // Art helpers observe distinct per-instance BiomeArtHandles (never a process-global map).
    let art_a = shell_a.biome_art("custom-sunset");
    let art_b = shell_b.biome_art("custom-sunset");
    assert!(art_a.is_some());
    assert!(art_b.is_none());
    assert_eq!(biome_poof_style(art_a), HabitatPoofStyle::Starlight);
    assert_eq!(biome_poof_duration_ms(art_a), 240);
    assert_eq!(biome_poof_style(art_b), HabitatPoofStyle::Puff);

    let mut scene_a = RenderScene::new(120, 120, 1.0, ColorRgba::rgb(0, 0, 0), "pixel-biome", ChromeStyle::Pixel);
    let mut scene_b = RenderScene::new(120, 120, 1.0, ColorRgba::rgb(0, 0, 0), "pixel-biome", ChromeStyle::Pixel);
    append_biome_frame_texture(&mut scene_a, art_a, Rect::new(0.0, 0.0, 100.0, 100.0), Z_PANEL);
    append_biome_frame_texture(&mut scene_b, art_b, Rect::new(0.0, 0.0, 100.0, 100.0), Z_PANEL);
    assert!(!scene_a.quads.is_empty(), "Instance A must render custom-sunset frame texture");
    assert!(scene_b.quads.is_empty(), "Instance B must render zero custom-sunset quads");
    append_modal_ornaments(&mut scene_b, art_b, Rect::new(10.0, 10.0, 80.0, 80.0), 0, true);
    assert!(scene_b.sprites.is_empty());

    // Two concurrent instances loading different definitions under the SAME slug stay isolated!
    write_custom_sunset_pack(home_b.path(), "rgb(12, 40, 28)", 420)?;
    let _ = shell_b.load_runtime_packs_from(home_b.path());
    assert_eq!(
        shell_a.palette_registry().resolve("custom-sunset").tokens.bg,
        ColorRgba::rgb(28, 16, 36)
    );
    assert_eq!(
        shell_b.palette_registry().resolve("custom-sunset").tokens.bg,
        ColorRgba::rgb(12, 40, 28)
    );
    assert_eq!(biome_poof_duration_ms(shell_a.biome_art("custom-sunset")), 240);
    assert_eq!(biome_poof_duration_ms(shell_b.biome_art("custom-sunset")), 420);
    Ok(())
}

#[test]
fn custom_rgb_biome_renders_non_fallback_headless_capture_and_preserves_layout_rects() -> TestResult {
    let tmp = TempDir::new("custom-capture")?;
    write_custom_sunset_pack(tmp.path(), "rgb(28, 16, 36)", 280)?;

    let mut rt = MuxRuntime::new(
        ManualClock::new(1_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
    )?
    .with_owo_home(tmp.path().to_path_buf());

    let captures_dir = tmp.path().join("global/captures");
    fs::create_dir_all(&captures_dir)?;
    let slate_png = captures_dir.join("slate.png");
    let sunset_png = captures_dir.join("sunset.png");
    let slate_cap = rt.capture(&CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(slate_png.to_string_lossy().into_owned()),
        width: Some(960),
        height: Some(600),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let slate_artifact = slate_cap.artifact.as_ref().ok_or("missing slate capture artifact")?;
    let slate_bytes = fs::read(&slate_artifact.path)?;

    let mut cfg = Map::new();
    cfg.insert("display.biome".into(), Value::String("custom-sunset".into()));
    let effective_chrome = rt.apply_config_map(&cfg)?;
    assert_eq!(effective_chrome, ChromeStyle::Pixel);
    assert_eq!(rt.active_biome_id(), "custom-sunset");

    let sunset_cap = rt.capture(&CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(sunset_png.to_string_lossy().into_owned()),
        width: Some(960),
        height: Some(600),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let sunset_artifact = sunset_cap.artifact.as_ref().ok_or("missing sunset capture artifact")?;
    let sunset_bytes = fs::read(&sunset_artifact.path)?;

    assert_ne!(
        slate_bytes, sunset_bytes,
        "custom-sunset headless capture must render distinct non-fallback pixels"
    );
    assert_eq!(
        slate_cap.layout_rects, sunset_cap.layout_rects,
        "switching to custom-sunset must preserve Strict Layout Invariant"
    );

    // Cross-surface parity: Buddy OLED palette resolver uses the same `owo-packs` single source
    // of truth for the custom user pack on disk (zero fallback to `slate-dark`).
    let loaded_custom = owo_packs::load_pack(&tmp.path().join("packs/biomes/custom-sunset"))?;
    let owo_packs::PackManifest::Biome(custom_pack) = loaded_custom.manifest else {
        return Err("expected Biome pack".into());
    };
    let oled = owo_buddyd::hw_push::resolve_oled_biome_palette_with_pack(
        "custom-sunset",
        Some(&custom_pack),
    );
    let mux_tokens = rt.shell().resolved_theme().tokens;
    assert_eq!(oled.label, "CUSTOM SUNSET");
    assert_eq!(oled.accent_rgb, (mux_tokens.accent.r, mux_tokens.accent.g, mux_tokens.accent.b));
    assert_eq!(oled.bg_rgb, (mux_tokens.bg.r, mux_tokens.bg.g, mux_tokens.bg.b));
    let _ = common::SHIPPED_BIOME_IDS;
    Ok(())
}

#[test]
fn isolated_owod_syncs_custom_biome_display_blind_and_pack_rev_hot_reloads_mux() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let tmp = TempDir::new("owod-hot-reload")?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let hub_root = tmp.path().join("hub");
    fs::create_dir_all(&hub_root)?;
    let owo_home = tmp.path().join("owo-home");
    write_custom_sunset_pack(&owo_home, "rgb(28, 16, 36)", 240)?;

    // 1. Launch isolated display-blind `owod` and set `display.biome = "custom-sunset"`.
    let socket_path = tmp.path().join("owod.sock");
    let hub = owod::hub::MicrokernelHub::open(owod::hub::HubConfig::in_dir(&hub_root))?;
    let mut server = owod::hub::HubServer::bind(&socket_path, hub)?;

    let mut client = owo_ctl::CtlClient::connect_with_policy(
        &socket_path,
        Duration::from_secs(2),
        &owo_ctl::PeerAuthPolicy::default(),
    )?;
    let pid = std::process::id().max(1);
    let _ = client.handshake(&owo_ctl::HelloParams {
        protocol: owo_ctl::PROTOCOL_NAME.to_owned(),
        protocol_version: owo_ctl::PROTOCOL_VERSION,
        min_protocol_version: owo_ctl::MIN_PROTOCOL_VERSION,
        spec_version: Some(owo_ctl::PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: owo_ctl::MAX_FRAME_BYTES as u32,
        role: owo_ctl::PeerRole::Client,
        client: owo_ctl::ClientIdentity {
            service_id: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("tier2-biome-sync-{pid}"),
        },
        capabilities: vec!["commands".into(), "state".into(), "config.set".into()],
        features: vec![owo_ctl::FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;

    let mut set_params = Map::new();
    set_params.insert(
        "entries".into(),
        serde_json::json!([{ "key": "display.biome", "value": "custom-sunset" }]),
    );
    let _ = client.call("config.set", set_params)?;

    let mut get_params = Map::new();
    get_params.insert("keys".into(), serde_json::json!(["display.biome"]));
    let got = client.call("config.get", get_params)?;
    let cfg_map = got
        .get("config")
        .and_then(Value::as_object)
        .ok_or("missing config object from owod config.get")?;
    assert_eq!(
        cfg_map.get("display.biome").and_then(Value::as_str),
        Some("custom-sunset"),
        "display-blind owod must persist custom display.biome slug verbatim in config_kv"
    );

    // 2. Hydrate MuxRuntime from isolated owod's config map and verify initial RGB.
    let mut rt = MuxRuntime::new(
        ManualClock::new(1_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
    )?
    .with_owo_home(owo_home.clone());
    assert_eq!(rt.apply_config_map(cfg_map)?, ChromeStyle::Pixel);
    assert_eq!(
        rt.shell().resolved_theme().tokens.bg,
        ColorRgba::rgb(28, 16, 36)
    );
    let art_rev1 = rt
        .shell()
        .biome_art("custom-sunset")
        .cloned()
        .ok_or("missing rev1 custom-sunset art")?;

    // 3. Edit custom-sunset/biome.json on disk and hot-reload via `notify_pack_rev(2)`.
    write_custom_sunset_pack(&owo_home, "rgb(14, 34, 48)", 380)?;
    rt.notify_pack_rev(2);
    assert_eq!(
        rt.shell().resolved_theme().tokens.bg,
        ColorRgba::rgb(14, 34, 48),
        "notify_pack_rev(2) must hot-reload updated palette tokens into instance DisplayPackStore"
    );
    let art_rev2 = rt
        .shell()
        .biome_art("custom-sunset")
        .cloned()
        .ok_or("missing rev2 custom-sunset art")?;
    assert_ne!(
        art_rev1, art_rev2,
        "BiomeArtHandle::eq must detect changed runtime artwork after hot-reload"
    );
    assert_eq!(biome_poof_duration_ms(Some(&art_rev2)), 380);

    server.stop();
    Ok(())
}
