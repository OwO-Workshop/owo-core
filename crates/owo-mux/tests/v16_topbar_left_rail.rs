//! TDD & visual rasterization tests for Variant `#16` Top Bar, Auth/Biome Popovers,
//! Habitat Diorama, Folders, Session Cards, and `4x2` Keybar (`OwO-Workshop/owo-core-v2#62`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use owo_ctl::LayoutRect;
use owo_mux::atlas_cache::{decode_png_rgba, AtlasSpriteSheet};
use owo_mux::headless::encode_rgba_png;
use owo_mux::left_rail::{
    LeftRailState, SessionLinkState, SessionStatus, KEYBAR_KEY_COUNT, KEYBAR_SPECS,
};
use owo_mux::palette::PaletteRegistry;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{ColorRgba, MuxRenderTarget, RenderScene, RenderedFrame, SceneSprite};
use owo_mux::top_bar::{AuthProviderStatus, AuthProviderSummary, TopBarState};
use owo_mux::DisplayMode;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn load_real_buddy_sprite(id: &str) -> Result<SceneSprite, Box<dyn std::error::Error>> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sheet_path = manifest_dir
        .join("..")
        .join("..")
        .join("spec")
        .join("buddies")
        .join("owo_bot")
        .join("sheet.png");
    let bytes = fs::read(sheet_path)?;
    let (w, h, rgba) = decode_png_rgba(&bytes)?;
    let sheet = AtlasSpriteSheet::new_grid("owo_bot", 1, w, h, 8, 4, rgba)?;
    let frame0 = sheet.extract_frame_rgba(0);
    Ok(SceneSprite {
        id: id.into(),
        x: 0.0,
        y: 0.0,
        width: 40.0,
        height: 40.0,
        tex_w: 64,
        tex_h: 64,
        flip_x: false,
        rgba_pixels: Arc::new(frame0),
        z_layer: owo_mux::render_target::Z_PANEL,
    })
}

fn find_hit<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
    rects.iter().find(|r| r.id == id)
}

fn count_matching_pixels<F>(
    frame: &RenderedFrame,
    lx: f64,
    ly: f64,
    lw: f64,
    lh: f64,
    scale: f64,
    pred: F,
) -> usize
where
    F: Fn(ColorRgba) -> bool,
{
    let x0 = ((lx * scale).floor().max(0.0) as u32).min(frame.width);
    let y0 = ((ly * scale).floor().max(0.0) as u32).min(frame.height);
    let x1 = (((lx + lw) * scale).ceil().max(0.0) as u32).min(frame.width);
    let y1 = (((ly + lh) * scale).ceil().max(0.0) as u32).min(frame.height);
    let mut hits = 0usize;
    for py in y0..y1 {
        for px in x0..x1 {
            if let Some(c) = frame.pixel_at(px, py) {
                if pred(c) {
                    hits += 1;
                }
            }
        }
    }
    hits
}

fn save_and_roundtrip_png(
    name: &str,
    frame: &RenderedFrame,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
    let (dec_w, dec_h, dec_rgba) = decode_png_rgba(&png)?;
    assert_eq!((dec_w, dec_h), (frame.width, frame.height));
    assert_eq!(dec_rgba.len(), frame.rgba_pixels.len());
    let out_path = std::env::temp_dir().join(format!("owo_v16_t62_{name}.png"));
    fs::write(&out_path, &png)?;
    Ok(out_path)
}

#[test]
fn top_bar_scene_renders_fun_and_boring_with_0xproto_text_borders_and_shadows() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let mut top_bar = TopBarState::default_boring();

    // Test Fun mode (ancient-temple): 46px height, 2px border, 4x4 pixel shadow.
    let fun_theme = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);
    let mut fun_scene = RenderScene::new(
        1024,
        80,
        2.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut fun_hits = Vec::new();
    top_bar.append_top_bar_scene(
        0.0,
        0.0,
        1024.0,
        46.0,
        &fun_theme,
        &mut fun_scene,
        &mut fun_hits,
    );

    let bar_quad = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar")
        .ok_or("missing top_bar quad")?;
    assert!((bar_quad.height - 46.0).abs() < f64::EPSILON);
    assert!((bar_quad.border_width - 2.0).abs() < f64::EPSILON);
    assert!((bar_quad.shadow_dx - 4.0).abs() < f64::EPSILON);
    assert!((bar_quad.shadow_dy - 4.0).abs() < f64::EPSILON);
    assert!(bar_quad.shadow_alpha > 0);

    for hit_id in [
        "top_bar_brand",
        "top_bar_auth",
        "top_bar_palette_prev",
        "top_bar_palette_picker",
        "top_bar_palette_next",
    ] {
        let r = find_hit(&fun_hits, hit_id).ok_or_else(|| format!("missing hit rect {hit_id}"))?;
        assert!(
            (r.height - 26.0).abs() < f64::EPSILON,
            "{hit_id} must be 26px tall"
        );
    }
    let prev_rect = find_hit(&fun_hits, "top_bar_palette_prev").ok_or("missing prev")?;
    let next_rect = find_hit(&fun_hits, "top_bar_palette_next").ok_or("missing next")?;
    assert!((prev_rect.width - 24.0).abs() < f64::EPSILON);
    assert!((next_rect.width - 24.0).abs() < f64::EPSILON);

    assert!(fun_scene
        .texts
        .iter()
        .any(|t| t.text == "OwO MUX" && t.bold));
    assert!(fun_scene.texts.iter().any(|t| t.text == "Auth"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "5/5"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "✓"));
    assert!(fun_scene
        .texts
        .iter()
        .any(|t| t.text.contains("Ancient Temple") && t.text.contains("(1/10)")));

    let fun_frame = target.render_frame(&fun_scene)?;
    let _ = save_and_roundtrip_png("topbar_fun", &fun_frame)?;

    // Verify 0xProto glyph pixels inside the OwO MUX badge and pixel shadow below top_bar.
    let brand_hit = find_hit(&fun_hits, "top_bar_brand").ok_or("missing brand")?;
    let brand_glyph_px = count_matching_pixels(
        &fun_frame,
        brand_hit.x + 20.0,
        brand_hit.y + 3.0,
        brand_hit.width - 24.0,
        brand_hit.height - 6.0,
        2.0,
        |c| c != fun_theme.tokens.panel_2 && c != fun_theme.tokens.accent,
    );
    assert!(
        brand_glyph_px > 20,
        "expected rendered 0xProto OwO MUX pixels, got {brand_glyph_px}"
    );

    let shadow_px = count_matching_pixels(&fun_frame, 10.0, 47.0, 100.0, 3.0, 2.0, |c| {
        c.r < fun_theme.tokens.bg.r || c.g < fun_theme.tokens.bg.g || c.b < fun_theme.tokens.bg.b
    });
    assert!(
        shadow_px > 50,
        "expected Fun top bar 4px drop shadow, got {shadow_px}"
    );

    // Test Expiring & NeedsLogin shapes/readouts and Boring mode (1px border).
    if let Some(p) = top_bar.auth_providers.first_mut() {
        p.status = AuthProviderStatus::NeedsLogin;
    }
    let boring_theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", true);
    let mut boring_scene = RenderScene::new(
        1024,
        80,
        2.0,
        boring_theme.tokens.bg,
        "clean-studio",
        DisplayMode::Boring,
    );
    let mut boring_hits = Vec::new();
    top_bar.append_top_bar_scene(
        0.0,
        0.0,
        1024.0,
        46.0,
        &boring_theme,
        &mut boring_scene,
        &mut boring_hits,
    );
    let boring_bar = boring_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar")
        .ok_or("missing boring top_bar")?;
    assert!((boring_bar.border_width - 1.0).abs() < f64::EPSILON);
    assert!(boring_scene.texts.iter().any(|t| t.text == "×"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "4/5"));
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.text.contains("Slate Dark") && !t.text.contains("/10)")));

    let boring_frame = target.render_frame(&boring_scene)?;
    let _ = save_and_roundtrip_png("topbar_boring", &boring_frame)?;

    // Layout invariance: hit-target geometry must be identical across Fun and Boring modes!
    assert_eq!(fun_hits.len(), boring_hits.len());
    for (fh, bh) in fun_hits.iter().zip(boring_hits.iter()) {
        assert_eq!(fh.id, bh.id);
        assert!((fh.x - bh.x).abs() < f64::EPSILON, "{} x mismatch", fh.id);
        assert!((fh.y - bh.y).abs() < f64::EPSILON, "{} y mismatch", fh.id);
        assert!(
            (fh.width - bh.width).abs() < f64::EPSILON,
            "{} width mismatch",
            fh.id
        );
        assert!(
            (fh.height - bh.height).abs() < f64::EPSILON,
            "{} height mismatch",
            fh.id
        );
    }

    // Narrow/short top bar stays strictly within bounds.
    let mut narrow_scene = RenderScene::new(
        360,
        40,
        1.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut narrow_hits = Vec::new();
    top_bar.append_top_bar_scene(
        20.0,
        10.0,
        320.0,
        22.0,
        &fun_theme,
        &mut narrow_scene,
        &mut narrow_hits,
    );
    for hr in &narrow_hits {
        assert!(
            hr.x >= 20.0 && hr.x + hr.width <= 340.0 + f64::EPSILON,
            "{} x overflow: {:?}",
            hr.id,
            hr
        );
        assert!(
            hr.y >= 10.0 && hr.y + hr.height <= 32.0 + f64::EPSILON,
            "{} y overflow: {:?}",
            hr.id,
            hr
        );
    }

    // Backward-compatible build_quads preserves border & shadow enrichment.
    let legacy_quads = top_bar.build_quads(1024.0, &fun_theme);
    let legacy_bar = legacy_quads
        .iter()
        .find(|q| q.id == "top_bar")
        .ok_or("missing legacy top_bar")?;
    assert!(legacy_bar.border_color.is_some());
    assert!(legacy_bar.shadow_alpha > 0);

    Ok(())
}

#[test]
fn popovers_render_all_providers_handoff_preview_and_biomes_grid_to_png() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let fun_theme = reg.resolve(DisplayMode::Fun, "slate-dark", "cyber-arcade", true);

    let mut top_bar = TopBarState::default_boring();
    // Enable ALL 6 providers + add a 7th to prove >5 configured providers are NOT capped at 5!
    for p in &mut top_bar.auth_providers {
        p.enabled = true;
    }
    top_bar.auth_providers.push(AuthProviderSummary {
        id: "openai".into(),
        label: "OpenAI".into(),
        description: "OpenAI Platform".into(),
        tier: 2,
        profile: "prod".into(),
        profiles: vec!["prod".into(), "sandbox".into()],
        status: AuthProviderStatus::Expiring,
        ttl_label: "45m".into(),
        enabled: true,
    });
    top_bar.auth_popover_open = true;
    top_bar.select_auth_provider("claude");
    let _ = top_bar.request_profile_switch("claude", "team-pro", "mux-dev", true)?;

    let mut auth_scene = RenderScene::new(
        900,
        600,
        2.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut auth_hits = Vec::new();
    top_bar.append_popover_scene(
        0.0,
        46.0,
        900.0,
        600.0,
        &fun_theme,
        &mut auth_scene,
        &mut auth_hits,
    );

    let pop_quad = auth_scene
        .quads
        .iter()
        .find(|q| q.id == "auth_popover")
        .ok_or("missing auth_popover")?;
    assert!((pop_quad.width - 400.0).abs() < f64::EPSILON);
    assert!((pop_quad.border_width - 2.0).abs() < f64::EPSILON);
    assert!((pop_quad.shadow_dx - 6.0).abs() < f64::EPSILON);
    assert!((pop_quad.shadow_dy - 6.0).abs() < f64::EPSILON);

    let tab_hits: Vec<&LayoutRect> = auth_hits
        .iter()
        .filter(|r| r.id.starts_with("auth_tab_"))
        .collect();
    assert_eq!(
        tab_hits.len(),
        7,
        "all 7 configured providers must render, not capped at 5"
    );
    assert!(find_hit(&auth_hits, "auth_tab_tailscale").is_some());
    assert!(find_hit(&auth_hits, "auth_tab_openai").is_some());

    assert!(auth_scene
        .texts
        .iter()
        .any(|t| t.text.contains("FLEET AUTH · 6/7 FRESH")));
    assert!(auth_scene
        .texts
        .iter()
        .any(|t| t.text.contains("TIER 2 HANDOFF")));
    assert!(auth_scene.texts.iter().any(|t| t.text == "ACTIVE"));
    assert!(auth_scene.texts.iter().any(|t| t.text == "PREP HANDOFF"));
    assert!(auth_scene
        .texts
        .iter()
        .any(|t| t.text.contains("session: mux-dev")));
    assert!(auth_scene.texts.iter().any(|t| t.text.contains("tier: 2")));
    assert!(auth_scene
        .texts
        .iter()
        .any(|t| t.text.contains("x-owo-secret-ref://claude/team-pro")));
    assert!(find_hit(&auth_hits, "auth_handoff_cancel").is_some());
    assert!(find_hit(&auth_hits, "auth_handoff_confirm").is_some());
    assert!(find_hit(&auth_hits, "auth_action_relogin").is_some());
    assert!(find_hit(&auth_hits, "auth_action_expire").is_some());
    assert!(find_hit(&auth_hits, "auth_action_configure").is_some());

    let auth_frame = target.render_frame(&auth_scene)?;
    let _ = save_and_roundtrip_png("auth_popover", &auth_frame)?;
    let pop_text_px = count_matching_pixels(
        &auth_frame,
        pop_quad.x + 8.0,
        pop_quad.y + 8.0,
        pop_quad.width - 16.0,
        pop_quad.height - 16.0,
        2.0,
        |c| c == fun_theme.tokens.text || c == fun_theme.tokens.accent,
    );
    assert!(
        pop_text_px > 100,
        "auth popover must render crisp 0xProto text"
    );

    // Now test Biome popover (280px wide, 2-col grid, BIOMES (10)).
    top_bar.toggle_palette_popover();
    let mut biome_scene = RenderScene::new(
        900,
        600,
        2.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut biome_hits = Vec::new();
    top_bar.append_popover_scene(
        0.0,
        46.0,
        900.0,
        600.0,
        &fun_theme,
        &mut biome_scene,
        &mut biome_hits,
    );
    let pal_quad = biome_scene
        .quads
        .iter()
        .find(|q| q.id == "palette_popover")
        .ok_or("missing palette_popover")?;
    assert!((pal_quad.width - 280.0).abs() < f64::EPSILON);
    assert!((pal_quad.border_width - 2.0).abs() < f64::EPSILON);
    assert!((pal_quad.shadow_dx - 6.0).abs() < f64::EPSILON);
    assert!(biome_scene.texts.iter().any(|t| t.text == "BIOMES (10)"));
    let biome_opts: Vec<&LayoutRect> = biome_hits
        .iter()
        .filter(|r| r.id.starts_with("palette_opt_"))
        .collect();
    assert_eq!(biome_opts.len(), 10);
    // 2 columns: card 0 and card 1 share y, card 2 is on next row.
    assert!((biome_opts[0].y - biome_opts[1].y).abs() < f64::EPSILON);
    assert!(biome_opts[2].y > biome_opts[0].y);

    let biome_frame = target.render_frame(&biome_scene)?;
    let _ = save_and_roundtrip_png("biome_popover", &biome_frame)?;

    // Boring palette popover ("PALETTES", 4 cards).
    let boring_theme = reg.resolve(DisplayMode::Boring, "nord-clean", "cyber-arcade", true);
    let mut boring_pop_scene = RenderScene::new(
        900,
        600,
        2.0,
        boring_theme.tokens.bg,
        "clean-studio",
        DisplayMode::Boring,
    );
    let mut boring_pop_hits = Vec::new();
    top_bar.append_popover_scene(
        0.0,
        46.0,
        900.0,
        600.0,
        &boring_theme,
        &mut boring_pop_scene,
        &mut boring_pop_hits,
    );
    assert!(boring_pop_scene.texts.iter().any(|t| t.text == "PALETTES"));
    assert_eq!(
        boring_pop_hits
            .iter()
            .filter(|r| r.id.starts_with("palette_opt_"))
            .count(),
        4
    );

    // Offset & tight viewport clamping for popovers (non-zero x/y, short 180px height).
    top_bar.toggle_auth_popover();
    let mut tight_pop_scene = RenderScene::new(
        320,
        260,
        1.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut tight_pop_hits = Vec::new();
    top_bar.append_popover_scene(
        40.0,
        50.0,
        240.0,
        180.0,
        &fun_theme,
        &mut tight_pop_scene,
        &mut tight_pop_hits,
    );
    let tight_pop = tight_pop_scene
        .quads
        .iter()
        .find(|q| q.id == "auth_popover")
        .ok_or("missing tight auth_popover")?;
    assert!(tight_pop.x >= 40.0 && tight_pop.x + tight_pop.width <= 280.0 + f64::EPSILON);
    assert!(tight_pop.y >= 50.0 && tight_pop.y + tight_pop.height <= 230.0 + f64::EPSILON);
    for txt in &tight_pop_scene.texts {
        assert!(txt.width > 0.0, "non-positive text width on {}", txt.id);
    }
    let foot_btn = find_hit(&tight_pop_hits, "auth_action_relogin").ok_or("missing footer btn")?;
    for hr in &tight_pop_hits {
        if !hr.id.starts_with("auth_action_") {
            assert!(
                hr.y + hr.height <= foot_btn.y,
                "popover item {} overlaps footer",
                hr.id
            );
        }
    }

    Ok(())
}

#[test]
fn left_rail_renders_fun_habitat_sprites_keybar_and_boring_workspace_status_to_png() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let buddy_sprite = load_real_buddy_sprite("owo_bot")?;

    let mut rail = LeftRailState::default_seeded();
    // Put second session into Reconnecting and third into Error to verify link-state & LED rendering.
    let mut sessions = rail.sessions().to_vec();
    sessions[1].link_state = SessionLinkState::Reconnecting;
    sessions[2].status = SessionStatus::Error;
    rail.replace_sessions(rail.folders().to_vec(), sessions, Some("mux-dev"));

    // 1. Fun mode (ancient-temple, buddy_installed = true, cmd_held = true)
    let fun_theme = reg.resolve(DisplayMode::Fun, "slate-dark", "ancient-temple", true);
    let mut fun_scene = RenderScene::new(
        340,
        760,
        2.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut fun_hits = Vec::new();
    rail.append_left_rail_scene(
        10.0,
        10.0,
        288.0,
        720.0,
        &fun_theme,
        DisplayMode::Fun,
        true,
        7,
        Some(&buddy_sprite),
        true,
        &mut fun_scene,
        &mut fun_hits,
    );

    let rail_quad = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "left_rail")
        .ok_or("missing left_rail")?;
    assert!((rail_quad.width - 288.0).abs() < f64::EPSILON);
    assert!((rail_quad.border_width - 2.0).abs() < f64::EPSILON);
    assert!((rail_quad.shadow_dx - 4.0).abs() < f64::EPSILON);
    assert!((rail_quad.shadow_dy - 4.0).abs() < f64::EPSILON);

    // Habitat stage: 92px tall, sky bands, 20px ground, 32x40 props, 40x40 buddy sprite, 22x4 shadow, bubble.
    let hab_stage = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_stage")
        .ok_or("missing habitat_stage")?;
    assert!((hab_stage.height - 92.0).abs() < f64::EPSILON);
    let hab_ground = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_ground")
        .ok_or("missing habitat_ground")?;
    assert!((hab_ground.height - 20.0).abs() < f64::EPSILON);
    let hab_shadow = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_buddy_shadow")
        .ok_or("missing habitat_buddy_shadow")?;
    assert!((hab_shadow.width - 22.0).abs() < f64::EPSILON);
    assert!((hab_shadow.height - 4.0).abs() < f64::EPSILON);
    assert!(find_hit(&fun_hits, "habitat_bubble").is_some());

    // Real PNG-32 sprites: 1 in habitat (40x40) + 3 in session cards (32x32) = 4 sprites.
    assert_eq!(fun_scene.sprites.len(), 4);
    let hab_sprite = &fun_scene.sprites[0];
    assert!((hab_sprite.width - 40.0).abs() < f64::EPSILON);
    assert!((hab_sprite.height - 40.0).abs() < f64::EPSILON);
    for card_sprite in &fun_scene.sprites[1..] {
        assert!((card_sprite.width - 32.0).abs() < f64::EPSILON);
        assert!((card_sprite.height - 32.0).abs() < f64::EPSILON);
    }

    // Folders & session cards (62px tall, 3px active bar, 22x22 close button, folder_delete_<id>).
    assert!(find_hit(&fun_hits, "folder_delete_OwO").is_some());
    assert!(find_hit(&fun_hits, "folder_delete_Lab").is_some());
    assert!(find_hit(&fun_hits, "session_close_mux-dev").is_some());
    let close_rect = find_hit(&fun_hits, "session_close_mux-dev").ok_or("missing close")?;
    assert!((close_rect.width - 22.0).abs() < f64::EPSILON);
    assert!((close_rect.height - 22.0).abs() < f64::EPSILON);
    let active_tile = find_hit(&fun_hits, "session_tile_mux-dev").ok_or("missing active tile")?;
    assert!((active_tile.height - 62.0).abs() < f64::EPSILON);
    let active_bar = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "session_active_bar_mux-dev")
        .ok_or("missing active bar")?;
    assert!((active_bar.width - 3.0).abs() < f64::EPSILON);

    assert!(fun_scene
        .texts
        .iter()
        .any(|t| t.text == "mbp · owo-core-v2"));
    assert!(fun_scene.texts.iter().any(|t| t.text == "mini · owo-spec"));

    // 4x2 Keybar: 8 keycaps, 24px tall, 1.5px border, cmd_held accent border, twin 3x2 pips on K/N/M.
    let keycaps: Vec<_> = fun_scene
        .quads
        .iter()
        .filter(|q| q.kind == "keycap")
        .collect();
    assert_eq!(keycaps.len(), KEYBAR_KEY_COUNT);
    for kc in &keycaps {
        assert!((kc.height - 24.0).abs() < f64::EPSILON);
        assert!((kc.border_width - 1.5).abs() < f64::EPSILON);
        assert_eq!(kc.border_color, Some(fun_theme.tokens.accent));
    }
    for spec in KEYBAR_SPECS {
        assert!(fun_scene.texts.iter().any(|t| t.text == spec.label));
    }
    let pips: Vec<_> = fun_scene
        .quads
        .iter()
        .filter(|q| q.kind == "double_tap_pip")
        .collect();
    assert_eq!(pips.len(), 6, "3 double-tap keys x 2 twin pips each = 6");
    for pip in pips {
        assert!((pip.width - 3.0).abs() < f64::EPSILON);
        assert!((pip.height - 2.0).abs() < f64::EPSILON);
    }

    let fun_frame = target.render_frame(&fun_scene)?;
    let _ = save_and_roundtrip_png("left_rail_fun", &fun_frame)?;

    // Prove real sprite pixels rendered inside habitat buddy slot.
    let sprite_px = count_matching_pixels(
        &fun_frame,
        hab_sprite.x,
        hab_sprite.y,
        40.0,
        40.0,
        2.0,
        |c| {
            c != fun_theme.tokens.bg && c != fun_theme.tokens.panel && c != fun_theme.tokens.panel_2
        },
    );
    assert!(
        sprite_px > 100,
        "expected real PNG-32 buddy pixels in habitat, got {sprite_px}"
    );

    // 2. Boring mode (slate-dark, buddy_installed = false): zero sprites, WORKSPACE STATUS, monograms.
    let boring_theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);
    let mut boring_scene = RenderScene::new(
        340,
        760,
        2.0,
        boring_theme.tokens.bg,
        "clean-studio",
        DisplayMode::Boring,
    );
    let mut boring_hits = Vec::new();
    // Pass DisplayMode::Fun with buddy_installed=false + Some(buddy_sprite) to verify gate enforces Boring!
    rail.append_left_rail_scene(
        10.0,
        10.0,
        288.0,
        720.0,
        &boring_theme,
        DisplayMode::Fun,
        false,
        42,
        Some(&buddy_sprite),
        false,
        &mut boring_scene,
        &mut boring_hits,
    );

    assert!(
        boring_scene.sprites.is_empty(),
        "Boring / uninstalled buddy gate must emit zero SceneSprites"
    );
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.text == "WORKSPACE STATUS"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "Host: local"));
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.text == "Mode: slate-dark"));
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.text == "owod: 0.0% idle"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "buddyd: 0 MB"));
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.text == "owo-buddy: uninstalled"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "rev #42"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "CLA"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "AGY"));
    assert!(boring_scene.texts.iter().any(|t| t.text == "COD"));

    let boring_frame = target.render_frame(&boring_scene)?;
    let _ = save_and_roundtrip_png("left_rail_boring", &boring_frame)?;

    // Collapsing folder hides child session cards.
    assert!(rail.toggle_folder_collapsed("OwO"));
    let mut collapsed_scene = RenderScene::new(
        340,
        760,
        2.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut collapsed_hits = Vec::new();
    rail.append_left_rail_scene(
        10.0,
        10.0,
        288.0,
        720.0,
        &fun_theme,
        DisplayMode::Fun,
        true,
        7,
        Some(&buddy_sprite),
        false,
        &mut collapsed_scene,
        &mut collapsed_hits,
    );
    assert!(find_hit(&collapsed_hits, "session_tile_mux-dev").is_none());
    assert!(find_hit(&collapsed_hits, "session_tile_hw-lab").is_some());
    assert!(collapsed_scene.texts.iter().any(|t| t.text == "▸"));

    // All sessions clear -> thought bubble says "Ready to ship!"; non-finite bounds fail closed.
    let mut clear_sessions = rail.sessions().to_vec();
    for s in &mut clear_sessions {
        s.status = SessionStatus::Running;
    }
    rail.replace_sessions(rail.folders().to_vec(), clear_sessions, Some("mux-dev"));
    let mut clear_scene = RenderScene::new(
        340,
        760,
        2.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    let mut clear_hits = Vec::new();
    rail.append_left_rail_scene(
        10.0,
        10.0,
        288.0,
        720.0,
        &fun_theme,
        DisplayMode::Fun,
        true,
        8,
        None,
        false,
        &mut clear_scene,
        &mut clear_hits,
    );
    assert!(clear_scene.texts.iter().any(|t| t.text == "Ready to ship!"));
    assert!(clear_scene.sprites.is_empty());

    let mut invalid_hits = Vec::new();
    rail.append_left_rail_scene(
        f64::NAN,
        0.0,
        288.0,
        720.0,
        &fun_theme,
        DisplayMode::Fun,
        true,
        8,
        Some(&buddy_sprite),
        false,
        &mut clear_scene,
        &mut invalid_hits,
    );
    assert!(invalid_hits.is_empty());

    // Narrow/short left rail produces strictly positive widths and keeps keybar inside height.
    let mut tight_rail_scene = RenderScene::new(
        140,
        200,
        1.0,
        boring_theme.tokens.bg,
        "clean-studio",
        DisplayMode::Boring,
    );
    let mut tight_rail_hits = Vec::new();
    rail.append_left_rail_scene(
        0.0,
        0.0,
        100.0,
        160.0,
        &boring_theme,
        DisplayMode::Boring,
        false,
        1,
        None,
        false,
        &mut tight_rail_scene,
        &mut tight_rail_hits,
    );
    for txt in &tight_rail_scene.texts {
        assert!(txt.width > 0.0, "non-positive text width on {}", txt.id);
    }
    let tight_keybar = tight_rail_scene
        .quads
        .iter()
        .find(|q| q.id == "keybar")
        .ok_or("missing tight keybar")?;
    assert!(tight_keybar.y + tight_keybar.height <= 160.0 + f64::EPSILON);

    Ok(())
}
