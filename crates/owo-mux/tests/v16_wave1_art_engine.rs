//! Wave 1 Art & Renderer Foundation TDD integration suite (`OwO-Workshop/owo-core-v2#72`).

#[cfg(feature = "embedded-fun-assets")]
use std::collections::HashSet;
use std::error::Error;

#[cfg(feature = "embedded-fun-assets")]
use owo_mux::atlas_cache::{BuddyBadge, BuddyCatalog, BuddyPose, BuddyStyle, ALL_BUDDIES};
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::biome_art::{
    append_biome_backdrop, append_biome_frame_texture, append_dressing_room_scene,
    append_habitat_room_scene, append_helper_hallway_scene, append_modal_ornaments,
    append_primary_frame_ornaments, PrimaryFrameRects, ALL_BIOME_IDS,
};
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::palette::{PaletteKind, PaletteRegistry};
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::px_icon::{
    buddy_accessory_preview_sprite, buddy_accessory_sprite, buddy_hat_preview_sprite,
    buddy_hat_sprite, push_px_icon, px_icon_sprite, status_pip_sprite, BuddyAccessory, BuddyHat,
    PxIcon, StatusPipKind,
};
use owo_mux::raster::SceneRasterTarget;
#[cfg(feature = "embedded-fun-assets")]
use owo_mux::render_target::SceneSprite;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, Rect, RenderScene, SceneGlow, SceneQuad, SceneText, TextAlign,
    Z_BACKDROP, Z_CHROME_ORNAMENT, Z_MODAL, Z_MODAL_ORNAMENT, Z_MODAL_SCRIM, Z_PANEL, Z_POPOVER,
};
use owo_mux::DisplayMode;

#[cfg(feature = "embedded-fun-assets")]
fn count_distinct_colors(rgba: &[u8]) -> usize {
    let mut set = HashSet::new();
    for px in rgba.as_chunks::<4>().0 {
        set.insert([px[0], px[1], px[2]]);
    }
    set.len()
}

#[cfg(feature = "embedded-fun-assets")]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[test]
fn z_layer_ordering_puts_scrim_over_chrome_ornament_and_modal_ornament_over_modal(
) -> Result<(), Box<dyn Error>> {
    const {
        assert!(Z_BACKDROP < Z_PANEL);
        assert!(Z_PANEL < Z_CHROME_ORNAMENT);
        assert!(Z_CHROME_ORNAMENT < Z_POPOVER);
        assert!(Z_POPOVER < Z_MODAL_SCRIM);
        assert!(Z_MODAL_SCRIM < Z_MODAL);
        assert!(Z_MODAL < Z_MODAL_ORNAMENT);
    }

    let mut scene = RenderScene::new(
        200,
        200,
        1.0,
        ColorRgba::rgb(10, 10, 10),
        "pixel-biome",
        DisplayMode::Fun,
    );

    // Intentionally push in scrambled order to verify z_layer sorting, not insertion order.
    // Modal ornament (bright yellow) at (100, 100) MUST win over modal (blue).
    scene.push_quad(
        SceneQuad::new(
            "modal_ornament",
            "ornament",
            95.0,
            95.0,
            10.0,
            10.0,
            ColorRgba::rgb(255, 220, 0),
        )
        .with_z_layer(Z_MODAL_ORNAMENT),
    );
    // Modal body (blue) covers (80..120, 80..120) at Z_MODAL.
    scene.push_quad(
        SceneQuad::new(
            "modal_body",
            "modal",
            80.0,
            80.0,
            40.0,
            40.0,
            ColorRgba::rgb(30, 80, 220),
        )
        .with_z_layer(Z_MODAL),
    );
    // Scrim (opaque dark charcoal for crisp occlusion test) covers (20..180, 20..180) at Z_MODAL_SCRIM.
    scene.push_quad(
        SceneQuad::new(
            "modal_scrim",
            "scrim",
            20.0,
            20.0,
            160.0,
            160.0,
            ColorRgba::rgb(40, 40, 40),
        )
        .with_z_layer(Z_MODAL_SCRIM),
    );
    // Primary chrome ornament (bright red) at (40..60, 40..60) MUST be occluded by scrim!
    scene.push_quad(
        SceneQuad::new(
            "chrome_ornament",
            "ornament",
            40.0,
            40.0,
            20.0,
            20.0,
            ColorRgba::rgb(255, 20, 20),
        )
        .with_z_layer(Z_CHROME_ORNAMENT),
    );
    // Panel at (0..200, 0..200) at Z_PANEL.
    scene.push_quad(
        SceneQuad::new(
            "panel",
            "panel",
            0.0,
            0.0,
            200.0,
            200.0,
            ColorRgba::rgb(20, 30, 20),
        )
        .with_z_layer(Z_PANEL),
    );

    // Also test glow + sprite + text z-layer compositing.
    scene.push_glow(SceneGlow::new(
        "backdrop_glow",
        10.0,
        10.0,
        30.0,
        [
            ColorRgba::rgba(255, 160, 40, 200),
            ColorRgba::rgba(255, 120, 0, 80),
            ColorRgba::rgba(255, 120, 0, 0),
        ],
        Z_BACKDROP,
    ));
    scene.push_text(
        SceneText::new(
            "modal_title",
            Rect::new(82.0, 82.0, 36.0, 12.0),
            "HI",
            10.0,
            true,
            ColorRgba::rgb(255, 255, 255),
            TextAlign::Left,
        )
        .with_z_layer(Z_MODAL),
    );

    let mut target = SceneRasterTarget::new()?;
    let frame = target.render_frame(&scene)?;

    // (50, 50) has chrome ornament (Z_CHROME_ORNAMENT=20) UNDER modal scrim (Z_MODAL_SCRIM=40).
    let scrim_px = frame.pixel_at(50, 50).ok_or("missing pixel (50,50)")?;
    assert_eq!(
        scrim_px,
        ColorRgba::rgb(40, 40, 40),
        "modal scrim must occlude primary chrome ornament"
    );

    // (100, 100) has modal ornament (Z_MODAL_ORNAMENT=60) ABOVE modal body (Z_MODAL=50).
    let orn_px = frame.pixel_at(100, 100).ok_or("missing pixel (100,100)")?;
    assert_eq!(
        orn_px,
        ColorRgba::rgb(255, 220, 0),
        "modal ornament must sit above modal body"
    );

    // (85, 110) has modal body (Z_MODAL=50) ABOVE scrim (Z_MODAL_SCRIM=40).
    let modal_px = frame.pixel_at(85, 110).ok_or("missing pixel (85,110)")?;
    assert_eq!(
        modal_px,
        ColorRgba::rgb(30, 80, 220),
        "modal body must sit above modal scrim"
    );

    Ok(())
}

#[test]
fn v16_frame_renders_outer_outline_border_bevels_and_radial_glow() -> Result<(), Box<dyn Error>> {
    let mut scene = RenderScene::new(
        200,
        160,
        1.0,
        ColorRgba::rgb(20, 16, 13),
        "pixel-biome",
        DisplayMode::Fun,
    );

    let frame_rect = Rect::new(40.0, 40.0, 100.0, 80.0);
    let frame_quad = SceneQuad::v16_frame(
        "test_frame",
        frame_rect,
        ColorRgba::rgb(0x1f, 0x19, 0x15),
        ColorRgba::rgb(0x63, 0x4d, 0x39),
        true,
    );
    assert_eq!(frame_quad.outer_outline_width, 2.0);
    assert!(frame_quad.outer_outline_color.is_some());
    assert!(frame_quad.bevel_top_left.is_some());
    assert!(frame_quad.bevel_bottom_right.is_some());
    assert!(frame_quad.soft_shadow_blur > 0.0);
    scene.push_quad(frame_quad);

    // Add a radial torchlight glow over the upper-left corner at Z_CHROME_ORNAMENT.
    scene.push_glow(SceneGlow::new(
        "torch_halo",
        40.0,
        40.0,
        26.0,
        [
            ColorRgba::rgba(255, 166, 43, 180),
            ColorRgba::rgba(255, 115, 0, 70),
            ColorRgba::rgba(255, 115, 0, 0),
        ],
        Z_CHROME_ORNAMENT,
    ));

    let mut target = SceneRasterTarget::new()?;
    let rendered = target.render_frame(&scene)?;

    // Center of glow (40, 40) should be visibly warmer/brighter than unlit interior (90, 80).
    let lit = rendered.pixel_at(40, 40).ok_or("missing lit pixel")?;
    let unlit = rendered.pixel_at(90, 80).ok_or("missing unlit pixel")?;
    assert!(
        lit.r > unlit.r + 30,
        "radial glow should brighten center pixel: lit={lit:?} vs unlit={unlit:?}"
    );

    // Outer outline pixel just outside top edge at (90, 39) should be darker than clear/border.
    let outline_px = rendered.pixel_at(90, 39).ok_or("missing outline pixel")?;
    assert!(
        outline_px.r <= 0x16 && outline_px.g <= 0x12,
        "outer outline should draw dark #120d0a rim outside frame: got {outline_px:?}"
    );

    // Boring frame helper should produce clean 1px border without fun outer outline.
    let boring_quad = SceneQuad::v16_frame(
        "boring_frame",
        frame_rect,
        ColorRgba::rgb(0x16, 0x19, 0x22),
        ColorRgba::rgb(0x2b, 0x32, 0x42),
        false,
    );
    assert_eq!(boring_quad.border_width, 1.0);
    assert!(boring_quad.outer_outline_color.is_none());

    Ok(())
}

#[cfg(feature = "embedded-fun-assets")]
#[test]
fn all_px_icons_hats_accessories_and_status_pips_produce_crisp_non_empty_rgba() {
    assert!(
        PxIcon::ALL.len() >= 40,
        "expected >= 40 PxIcon variants (UI + 10 biomes), got {}",
        PxIcon::ALL.len()
    );

    let tint = ColorRgba::rgb(0xf6, 0xee, 0xdc);
    for &icon in PxIcon::ALL {
        let sprite = px_icon_sprite("ico", icon, 0.0, 0.0, 12.0, Some(tint), Z_PANEL);
        assert!(
            sprite.tex_w > 0 && sprite.tex_h > 0,
            "zero size for {icon:?}"
        );
        let expected = (sprite.tex_w as usize) * (sprite.tex_h as usize) * 4;
        assert_eq!(sprite.rgba_pixels.len(), expected, "bad len for {icon:?}");
        let opaque_pixels = sprite
            .rgba_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 0)
            .count();
        assert!(
            opaque_pixels > 0,
            "icon {icon:?} produced zero visible pixels"
        );
    }

    // Verify all 10 biome icons resolve distinctly.
    let mut biome_hashes = HashSet::new();
    for biome_id in ALL_BIOME_IDS {
        let icon = PxIcon::for_biome(biome_id);
        let sprite = px_icon_sprite(biome_id, icon, 0.0, 0.0, 12.0, None, Z_PANEL);
        biome_hashes.insert(fnv1a_64(&sprite.rgba_pixels));
    }
    assert_eq!(
        biome_hashes.len(),
        10,
        "all 10 biome icons must have distinct pixel art"
    );

    // Verify hats (non-None hats emit non-empty overlays; all hats emit previews).
    for &hat in BuddyHat::ALL {
        let preview =
            buddy_hat_preview_sprite("hat_prev", hat, "christmas", 0.0, 0.0, 32.0, Z_MODAL);
        assert!(
            preview
                .rgba_pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "hat preview {hat:?} empty"
        );
        if hat != BuddyHat::None {
            let overlay = buddy_hat_sprite(
                "hat_ov",
                hat,
                "christmas",
                Rect::new(0.0, 0.0, 40.0, 40.0),
                false,
                Z_PANEL,
            );
            assert!(overlay.is_some(), "expected sprite for hat {hat:?}");
        }
    }

    // Verify accessories.
    for &acc in BuddyAccessory::ALL {
        let preview = buddy_accessory_preview_sprite("acc_prev", acc, 0.0, 0.0, 32.0, Z_MODAL);
        assert!(
            preview
                .rgba_pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "accessory preview {acc:?} empty"
        );
        if acc != BuddyAccessory::None {
            let overlay = buddy_accessory_sprite(
                "acc_ov",
                acc,
                Rect::new(0.0, 0.0, 40.0, 40.0),
                false,
                Z_PANEL,
            );
            assert!(overlay.is_some(), "expected sprite for accessory {acc:?}");
        }
    }

    // Verify biome status pips across all biomes & statuses.
    for biome_id in ALL_BIOME_IDS {
        for kind in [
            StatusPipKind::Ok,
            StatusPipKind::Warn,
            StatusPipKind::Idle,
            StatusPipKind::Err,
        ] {
            let pip = status_pip_sprite(
                "pip",
                biome_id,
                kind,
                Rect::new(0.0, 0.0, 9.0, 9.0),
                ColorRgba::rgb(0x84, 0xcc, 0x16),
                Z_PANEL,
            );
            assert!(
                pip.rgba_pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 0),
                "status pip empty for {biome_id}/{kind:?}"
            );
        }
    }

    // Verify push_px_icon helper pushes onto RenderScene cleanly.
    let mut scene = RenderScene::new(
        64,
        64,
        1.0,
        ColorRgba::rgb(0, 0, 0),
        "pixel-biome",
        DisplayMode::Fun,
    );
    push_px_icon(
        &mut scene,
        "cmd_ico",
        PxIcon::Cmd,
        Rect::new(4.0, 4.0, 12.0, 12.0),
        Some(tint),
        Z_PANEL,
    );
    assert_eq!(scene.sprites.len(), 1);
}

#[cfg(feature = "embedded-fun-assets")]
#[test]
fn all_10_biomes_render_rich_backdrops_ornaments_dioramas_and_respect_reduce_motion(
) -> Result<(), Box<dyn Error>> {
    let reg = PaletteRegistry::new();
    let mut target = SceneRasterTarget::new()?;

    let top_bar = Rect::new(10.0, 10.0, 700.0, 46.0);
    let left_rail = Rect::new(10.0, 64.0, 288.0, 420.0);
    let main_term = Rect::new(306.0, 64.0, 260.0, 420.0);
    let right_panel = Rect::new(574.0, 64.0, 136.0, 420.0);
    let stage_rect = Rect::new(20.0, 74.0, 268.0, 92.0);
    let modal_rect = Rect::new(180.0, 120.0, 360.0, 260.0);
    let hallway_rect = Rect::new(190.0, 155.0, 340.0, 88.0);
    let dressing_rect = Rect::new(190.0, 155.0, 340.0, 82.0);

    let mut biome_frame_hashes = HashSet::new();

    for biome_id in ALL_BIOME_IDS {
        let theme = reg.resolve(DisplayMode::Fun, "slate-dark", biome_id, true);
        let t = theme.tokens;

        let build = |now_ms: u64, reduce_motion: bool| {
            let mut s = RenderScene::new(720, 500, 1.0, t.bg, "pixel-biome", DisplayMode::Fun);
            append_biome_backdrop(&mut s, biome_id, 720.0, 500.0, now_ms, reduce_motion);
            s.push_quad(SceneQuad::v16_frame(
                "top", top_bar, t.panel, t.border, true,
            ));
            s.push_quad(SceneQuad::v16_frame(
                "left", left_rail, t.panel, t.border, true,
            ));
            s.push_quad(SceneQuad::v16_frame(
                "main", main_term, t.term_bg, t.border, true,
            ));
            s.push_quad(SceneQuad::v16_frame(
                "right",
                right_panel,
                t.panel,
                t.border,
                true,
            ));
            append_habitat_room_scene(&mut s, biome_id, stage_rect, now_ms, reduce_motion);
            append_primary_frame_ornaments(
                &mut s,
                biome_id,
                PrimaryFrameRects::new(top_bar, left_rail, main_term, Some(right_panel)),
                now_ms,
                reduce_motion,
            );
            append_modal_ornaments(&mut s, biome_id, modal_rect, now_ms, reduce_motion);
            append_helper_hallway_scene(&mut s, biome_id, hallway_rect, now_ms, reduce_motion);
            append_dressing_room_scene(&mut s, biome_id, dressing_rect, Z_MODAL);
            s
        };

        let s_t0 = build(0, false);
        let s_t1 = build(1_450, false);
        let s_rm0 = build(0, true);
        let s_rm1 = build(1_450, true);

        // Reduce motion MUST freeze output identically across timestamps.
        assert_eq!(
            s_rm0, s_rm1,
            "biome '{biome_id}' did not freeze geometry/animation under reduce_motion=true"
        );

        let frame = target.render_frame(&s_t0)?;
        assert!(frame.has_non_empty_pixels(), "biome '{biome_id}' empty");
        let colors = count_distinct_colors(&frame.rgba_pixels);
        assert!(
            colors >= 20,
            "biome '{biome_id}' too flat: only {colors} distinct RGB colors"
        );
        biome_frame_hashes.insert(fnv1a_64(&frame.rgba_pixels));

        // Non-reduced motion should render cleanly at t1 as well.
        let frame_t1 = target.render_frame(&s_t1)?;
        assert!(frame_t1.has_non_empty_pixels());
    }

    assert_eq!(
        biome_frame_hashes.len(),
        10,
        "all 10 biomes must render visually distinct frames"
    );

    Ok(())
}

#[cfg(feature = "embedded-fun-assets")]
#[test]
fn palette_registry_matches_prototype_16_short_labels_tags_and_tokens() -> Result<(), Box<dyn Error>>
{
    let reg = PaletteRegistry::new();

    let expected_fun = [
        ("ancient-temple", "Temple", "Ancient Temple", "TORCH + MOSS"),
        ("space", "Space", "Space", "PCB + LEDS"),
        ("christmas", "Xmas", "Christmas", "SNOW + PINE"),
        ("cozy-studio", "Studio", "Cozy Studio", "PEGBOARD"),
        ("deep-ocean", "Ocean", "Deep Ocean", "KELP + SONAR"),
        (
            "sakura-shrine",
            "Sakura",
            "Sakura Shrine",
            "SHOJI + LANTERN",
        ),
        ("cyber-arcade", "Arcade", "Cyber Arcade", "CRT + NEON"),
        (
            "enchanted-forest",
            "Forest",
            "Enchanted Forest",
            "SHROOMS + SPORE",
        ),
        (
            "fourth-of-july",
            "July 4th",
            "4th of July",
            "FIREWORKS + BUNTING",
        ),
        ("halloween", "Spooky", "Halloween", "PUMPKINS + BATS"),
    ];

    for (id, short_label, full_label, tag) in expected_fun {
        let desc = reg
            .get(PaletteKind::Fun, id)
            .ok_or_else(|| format!("missing fun biome {id}"))?;
        assert_eq!(desc.short_label, short_label, "short_label for {id}");
        assert_eq!(desc.label, full_label, "label for {id}");
        assert_eq!(desc.tag, tag, "tag for {id}");

        let resolved = reg.resolve(DisplayMode::Fun, "slate-dark", id, true);
        assert_eq!(resolved.short_label, short_label);
    }

    let expected_boring = [
        ("slate-dark", "Slate Dark", "DEFAULT DARK"),
        ("graphite", "Graphite", "NEUTRAL MONO"),
        ("paper-light", "Paper Light", "HIGH-CONTRAST"),
        ("nord-clean", "Nord Clean", "ARCTIC SLATE"),
    ];

    for (id, label, tag) in expected_boring {
        let desc = reg
            .get(PaletteKind::Boring, id)
            .ok_or_else(|| format!("missing boring palette {id}"))?;
        assert_eq!(desc.label, label, "label for {id}");
        assert_eq!(desc.tag, tag, "tag for {id}");
    }

    let paper = reg
        .get(PaletteKind::Boring, "paper-light")
        .ok_or("missing paper-light")?;
    assert_eq!(paper.tokens.bg, ColorRgba::rgb(0xf3, 0xf4, 0xf6));
    assert_eq!(paper.tokens.panel, ColorRgba::rgb(0xff, 0xff, 0xff));
    assert_eq!(paper.tokens.accent, ColorRgba::rgb(0x25, 0x63, 0xeb));

    Ok(())
}

#[cfg(feature = "embedded-fun-assets")]
#[test]
fn buddy_catalog_loads_all_16_species_with_distinct_frames_and_composite_overlays(
) -> Result<(), Box<dyn Error>> {
    assert_eq!(ALL_BUDDIES.len(), 16);
    assert_eq!(ALL_BUDDIES[0].id, "pincer");
    assert_eq!(ALL_BUDDIES[1].id, "owo_bot");
    assert_eq!(ALL_BUDDIES[2].id, "neko");
    assert_eq!(ALL_BUDDIES[2].title, "Cozy Napper");
    assert_eq!(
        ALL_BUDDIES[2].tagline,
        "Claims the warmest keycap, ships anyway."
    );
    assert_eq!(ALL_BUDDIES[15].id, "cloud");

    let catalog = BuddyCatalog::load_from_dir(None);
    let mut species_hashes = HashSet::new();

    for (idx, spec) in ALL_BUDDIES.iter().enumerate() {
        assert_eq!(spec.index, idx);
        let frame0 = catalog
            .frame_rgba(spec.id, BuddyPose::Typing, 0)
            .ok_or_else(|| format!("missing frame for buddy {}", spec.id))?;
        assert_eq!(
            frame0.len(),
            64 * 64 * 4,
            "expected 64x64 RGBA8 frame for {}",
            spec.id
        );
        let visible = frame0
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 0)
            .count();
        assert!(visible > 20, "buddy {} frame looks blank", spec.id);
        species_hashes.insert(fnv1a_64(&frame0));

        // Every pose (Typing, Waving, Snoozing, Alarmed) must decode cleanly.
        for pose in [
            BuddyPose::Typing,
            BuddyPose::Waving,
            BuddyPose::Snoozing,
            BuddyPose::Alarmed,
        ] {
            let f = catalog
                .frame_rgba(spec.id, pose, 3)
                .ok_or_else(|| format!("missing {pose:?} frame for {}", spec.id))?;
            assert_eq!(f.len(), 64 * 64 * 4);
        }
    }

    assert_eq!(
        species_hashes.len(),
        16,
        "all 16 OwO Buddies must have distinct pixel art"
    );

    // Verify composite helper pushes buddy + hat + accessory + badge cleanly and renders.
    let mut scene = RenderScene::new(
        120,
        120,
        1.0,
        ColorRgba::rgb(20, 16, 13),
        "pixel-biome",
        DisplayMode::Fun,
    );
    catalog.push_buddy_composite(
        &mut scene,
        "neko_preview",
        "neko",
        (BuddyPose::Snoozing, 0),
        Rect::new(40.0, 40.0, 40.0, 40.0),
        BuddyStyle {
            flip_x: true,
            hat: BuddyHat::Crown,
            accessory: BuddyAccessory::Scarf,
            badge: BuddyBadge::SleepZz,
            biome_id: "ancient-temple",
            z_layer: Z_PANEL,
        },
    );
    // Expect 2px shadow + buddy sprite + accessory sprite + hat sprite + zZ badge sprite,
    // plus biome rim glow.
    assert_eq!(scene.sprites.len(), 5);
    assert_eq!(scene.sprites[0].id, "neko_preview_shadow");
    assert!((scene.sprites[0].y - 42.0).abs() < f64::EPSILON);
    assert_eq!(scene.sprites[1].id, "neko_preview");
    assert!(scene.sprites[1].flip_x);
    assert!(scene.glows.iter().any(|g| g.id == "neko_preview_rim_glow"));

    // Ensure SceneSprite::new works with flip_x and z_layer.
    let raw_sprite = SceneSprite::new(
        "test",
        Rect::new(0.0, 0.0, 16.0, 16.0),
        64,
        64,
        catalog
            .frame_rgba("pincer", BuddyPose::Waving, 1)
            .ok_or("missing pincer")?,
    )
    .with_flip_x(true)
    .with_z_layer(Z_MODAL);
    assert!(raw_sprite.flip_x);
    assert_eq!(raw_sprite.z_layer, Z_MODAL);

    let mut target = SceneRasterTarget::new()?;
    let frame = target.render_frame(&scene)?;
    assert!(frame.has_non_empty_pixels());
    assert!(count_distinct_colors(&frame.rgba_pixels) >= 5);

    // Corrupt on-disk override and wrong-dimension valid PNG must fail closed to embedded sheet.
    let tmp = std::env::temp_dir().join(format!(
        "owo_wave1_corrupt_buddy_test_{}",
        std::process::id()
    ));
    let neko_dir = tmp
        .join("buddy")
        .join("global")
        .join("buddies")
        .join("neko");
    std::fs::create_dir_all(&neko_dir)?;
    std::fs::write(neko_dir.join("sheet.png"), b"not-a-valid-png")?;
    // Also write a valid 16x8 PNG (wrong dimensions for 512x256 buddy sheet) for pincer.
    let pincer_dir = tmp
        .join("buddy")
        .join("global")
        .join("buddies")
        .join("pincer");
    std::fs::create_dir_all(&pincer_dir)?;
    let tiny_png = owo_mux::headless::encode_rgba_png(16, 8, &vec![255u8; 16 * 8 * 4])?;
    std::fs::write(pincer_dir.join("sheet.png"), tiny_png)?;

    let fallback_catalog = BuddyCatalog::load_from_dir(Some(&tmp));
    let fallback_frame = fallback_catalog
        .frame_rgba("neko", BuddyPose::Typing, 0)
        .ok_or("expected fallback embedded frame for corrupt on-disk sheet")?;
    assert_eq!(fallback_frame.len(), 64 * 64 * 4);
    let pincer_frame = fallback_catalog
        .frame_rgba("pincer", BuddyPose::Typing, 0)
        .ok_or("expected fallback embedded frame for wrong-size on-disk sheet")?;
    assert_eq!(pincer_frame.len(), 64 * 64 * 4);
    let _ = std::fs::remove_dir_all(&tmp);

    Ok(())
}

#[cfg(feature = "embedded-fun-assets")]
#[test]
fn ratchet_review_guards_intra_layer_lights_extreme_border_nonfinite_and_frame_textures(
) -> Result<(), Box<dyn Error>> {
    let mut target = SceneRasterTarget::new()?;

    // 1. Helper hallway sconce glows sit ABOVE the hallway backdrop sprite (not occluded!).
    let mut hallway_scene = RenderScene::new(
        320,
        80,
        1.0,
        ColorRgba::rgb(10, 10, 10),
        "pixel-biome",
        DisplayMode::Fun,
    );
    let hallway_rect = Rect::new(10.0, 10.0, 300.0, 44.0);
    append_helper_hallway_scene(&mut hallway_scene, "ancient-temple", hallway_rect, 0, true);
    let rendered = target.render_frame(&hallway_scene)?;
    // Pixel right next to sconce #0 at x=10+45=55, y=10+11=21 should be brightened by the glow
    // vs unlit far-left wall at x=10+10=20, y=10+11=21.
    let lit = rendered
        .pixel_at(55, 21)
        .ok_or("missing lit sconce pixel")?;
    let dark = rendered.pixel_at(20, 21).ok_or("missing dark wall pixel")?;
    assert!(
        lit.r > dark.r + 15,
        "helper hallway sconce glow must sit above hallway_bg: lit={lit:?}, dark={dark:?}"
    );

    // 2. Extreme finite border_width + bevel must never overflow in debug builds.
    let mut extreme = RenderScene::new(
        100,
        100,
        1.0,
        ColorRgba::rgb(0, 0, 0),
        "pixel-biome",
        DisplayMode::Fun,
    );
    extreme.push_quad(
        SceneQuad::new(
            "huge_border",
            "panel",
            10.0,
            10.0,
            40.0,
            40.0,
            ColorRgba::rgb(20, 20, 20),
        )
        .with_border(ColorRgba::rgb(200, 100, 50), 1e12)
        .with_bevel(
            Some(ColorRgba::rgba(255, 255, 255, 50)),
            Some(ColorRgba::rgba(0, 0, 0, 120)),
        ),
    );
    let _ = target.render_frame(&extreme)?;

    // 3. Non-finite dimensions must safely early-return instead of looping forever.
    append_biome_backdrop(
        &mut extreme,
        "ancient-temple",
        f64::INFINITY,
        500.0,
        0,
        false,
    );
    append_biome_backdrop(&mut extreme, "space", f64::NAN, 500.0, 0, false);
    append_biome_frame_texture(
        &mut extreme,
        "cozy-studio",
        Rect::new(0.0, 0.0, f64::INFINITY, 100.0),
        Z_PANEL,
    );

    // 4. All 4 textured biomes emit interior texture geometry in append_biome_frame_texture.
    for biome_id in [
        "christmas",
        "cozy-studio",
        "sakura-shrine",
        "enchanted-forest",
    ] {
        let mut s = RenderScene::new(
            120,
            120,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        append_biome_frame_texture(&mut s, biome_id, Rect::new(0.0, 0.0, 100.0, 100.0), Z_PANEL);
        assert!(
            !s.quads.is_empty(),
            "expected interior frame texture quads for biome '{biome_id}'"
        );
    }

    Ok(())
}
