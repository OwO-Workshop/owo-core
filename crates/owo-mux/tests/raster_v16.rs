//! Integration and TDD tests for `owo-mux` Variant #16 rasterizer (`SceneRasterTarget`),
//! CoreText `0xProto` rendering, PNG-32 buddy decoding, sprite blitting, pixel chrome,
//! and exact Variant #16 palette tokens (`OwO-Workshop/owo-core-v2#60`).

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use owo_ctl::LayoutRect;
use owo_mux::atlas_cache::{decode_png_rgba, AtlasError, AtlasSpriteSheet};
use owo_mux::mux_skin::MuxSkin;
use owo_mux::palette::{PaletteKind, PaletteRegistry};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    ColorRgba, MuxRenderTarget, RenderScene, SceneQuad, SceneSprite, SceneText, TextAlign,
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use owo_mux::slot_canvas::{AmbientSlotDescriptor, SlotCanvas, SpriteDrawCall};
use owo_mux::DisplayMode;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn raster_coretext_renders_non_blank_clipped_0xproto_glyphs_and_alignment() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let bg = ColorRgba::rgb(12, 14, 19);
    let fg = ColorRgba::rgb(246, 238, 220);

    let mut scene = RenderScene::new(240, 80, 1.0, bg, "pixel-biome", DisplayMode::Fun);
    scene.push_text(SceneText {
        id: "left_title".into(),
        x: 10.0,
        y: 10.0,
        width: 120.0,
        height: 24.0,
        text: "OwO MUX".into(),
        font_size: 14.0,
        bold: true,
        color: fg,
        align: TextAlign::Left,
        z_layer: owo_mux::render_target::Z_PANEL,
    });
    scene.push_text(SceneText {
        id: "right_title".into(),
        x: 10.0,
        y: 44.0,
        width: 120.0,
        height: 24.0,
        text: "OK".into(),
        font_size: 12.0,
        bold: false,
        color: fg,
        align: TextAlign::Right,
        z_layer: owo_mux::render_target::Z_PANEL,
    });
    // Long text clipped inside a narrow 24px box must never spill right of x = 164.
    scene.push_text(SceneText {
        id: "clipped".into(),
        x: 140.0,
        y: 10.0,
        width: 24.0,
        height: 24.0,
        text: "WWWWWWWWWW".into(),
        font_size: 14.0,
        bold: false,
        color: ColorRgba::rgb(255, 159, 28),
        align: TextAlign::Left,
        z_layer: owo_mux::render_target::Z_PANEL,
    });

    let frame = target.render_frame(&scene)?;
    assert_eq!(frame.width, 240);
    assert_eq!(frame.height, 80);

    let mut non_bg_left = 0usize;
    for y in 10..34 {
        for x in 10..130 {
            if frame.pixel_at(x, y) != Some(bg) {
                non_bg_left += 1;
            }
        }
    }
    assert!(
        non_bg_left > 20,
        "CoreText 0xProto 'OwO MUX' must produce non-background glyph pixels, got {non_bg_left}"
    );

    // Right-aligned "OK" in [10..130, 44..68] must have glyph pixels in the right half, not left edge.
    let mut right_half = 0usize;
    let mut left_edge = 0usize;
    for y in 44..68 {
        for x in 10..30 {
            if frame.pixel_at(x, y) != Some(bg) {
                left_edge += 1;
            }
        }
        for x in 80..130 {
            if frame.pixel_at(x, y) != Some(bg) {
                right_half += 1;
            }
        }
    }
    assert_eq!(
        left_edge, 0,
        "right-aligned short text must not touch left edge"
    );
    assert!(
        right_half > 5,
        "right-aligned text must draw on the right side"
    );

    // Outside clipped box (x >= 165) must remain pure background.
    for y in 0..80 {
        for x in 165..240 {
            assert_eq!(
                frame.pixel_at(x, y),
                Some(bg),
                "clipped text overflowed at ({x}, {y})"
            );
        }
    }

    Ok(())
}

#[test]
fn raster_sprite_nearest_neighbor_and_flip_x() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let bg = ColorRgba::rgb(0, 0, 0);
    let red = ColorRgba::rgb(255, 0, 0);
    let green = ColorRgba::rgb(0, 255, 0);
    let blue = ColorRgba::rgb(0, 0, 255);
    let transparent = ColorRgba::rgba(255, 255, 255, 0);

    // 2x2 asymmetric sprite: [red, green; blue, transparent]
    let tex = Arc::new(vec![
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

    let mut scene = RenderScene::new(32, 16, 1.0, bg, "pixel-biome", DisplayMode::Fun);
    scene.push_sprite(SceneSprite {
        id: "normal".into(),
        x: 2.0,
        y: 2.0,
        width: 4.0,
        height: 4.0,
        tex_w: 2,
        tex_h: 2,
        src_rect: None,
        flip_x: false,
        rgba_pixels: Arc::clone(&tex),
        z_layer: owo_mux::render_target::Z_PANEL,
    });
    scene.push_sprite(SceneSprite {
        id: "flipped".into(),
        x: 10.0,
        y: 2.0,
        width: 4.0,
        height: 4.0,
        tex_w: 2,
        tex_h: 2,
        src_rect: None,
        flip_x: true,
        rgba_pixels: tex,
        z_layer: owo_mux::render_target::Z_PANEL,
    });

    let frame = target.render_frame(&scene)?;
    // Normal 2x2 scaled 2x -> 4x4 at (2, 2): top-left=red, top-right=green, bottom-left=blue, bottom-right=bg.
    assert_eq!(frame.pixel_at(2, 2), Some(red));
    assert_eq!(frame.pixel_at(3, 3), Some(red));
    assert_eq!(frame.pixel_at(4, 2), Some(green));
    assert_eq!(frame.pixel_at(2, 4), Some(blue));
    assert_eq!(frame.pixel_at(4, 4), Some(bg));

    // Flipped X at (10, 2): top-left=green, top-right=red, bottom-left=bg, bottom-right=blue.
    assert_eq!(frame.pixel_at(10, 2), Some(green));
    assert_eq!(frame.pixel_at(12, 2), Some(red));
    assert_eq!(frame.pixel_at(10, 4), Some(bg));
    assert_eq!(frame.pixel_at(12, 4), Some(blue));

    Ok(())
}

#[test]
fn raster_bordered_and_shadowed_quad_renders_exact_chrome() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let bg = ColorRgba::rgb(20, 20, 20);
    let fill = ColorRgba::rgb(40, 80, 120);
    let border = ColorRgba::rgb(255, 200, 0);

    let mut scene = RenderScene::new(64, 64, 1.0, bg, "pixel-biome", DisplayMode::Fun);
    scene.push_quad(
        SceneQuad::new("card", "panel", 10.0, 10.0, 20.0, 20.0, fill)
            .with_border(border, 2.0)
            .with_shadow(4.0, 4.0, 128),
    );

    let frame = target.render_frame(&scene)?;
    // Border pixels on all 4 edges (2px thick inside [10..30, 10..30]).
    assert_eq!(frame.pixel_at(10, 10), Some(border));
    assert_eq!(frame.pixel_at(11, 11), Some(border));
    assert_eq!(frame.pixel_at(29, 29), Some(border));
    assert_eq!(frame.pixel_at(10, 29), Some(border));
    assert_eq!(frame.pixel_at(29, 10), Some(border));
    // Interior fill at (12, 12) and (20, 20).
    assert_eq!(frame.pixel_at(12, 12), Some(fill));
    assert_eq!(frame.pixel_at(20, 20), Some(fill));
    // Hard offset shadow at (14..34, 14..34) outside card e.g. (31, 31): darkened bg.
    let shadow_px = frame.pixel_at(31, 31).ok_or("missing shadow px")?;
    assert!(shadow_px.r < bg.r && shadow_px.g < bg.g && shadow_px.b < bg.b);
    assert_eq!(shadow_px.a, 255);
    // Outside shadow (35, 35) remains bg.
    assert_eq!(frame.pixel_at(35, 35), Some(bg));

    let mut glow_scene = RenderScene::new(32, 32, 1.0, bg, "pixel-biome", DisplayMode::Fun);
    glow_scene.push_quad(
        SceneQuad::new(
            "glow",
            "glow",
            4.0,
            4.0,
            16.0,
            16.0,
            ColorRgba::rgba(255, 160, 0, 128),
        )
        .with_radius(4.0),
    );
    let glow_frame = target.render_frame(&glow_scene)?;
    assert_eq!(glow_frame.pixel_at(4, 4), Some(bg));
    let blended = glow_frame.pixel_at(8, 8).ok_or("missing blended px")?;
    assert!(blended.r > bg.r && blended.r < 255);
    assert!(blended.g > bg.g && blended.g < 160);

    // Extreme finite coordinates fail closed without integer or float overflow.
    let mut extreme_scene = RenderScene::new(32, 32, 2.0, bg, "pixel-biome", DisplayMode::Fun);
    extreme_scene.push_sprite(SceneSprite {
        id: "extreme_sprite".into(),
        x: -1e19,
        y: -1e19,
        width: 1e19 + 10.0,
        height: 1e19 + 10.0,
        tex_w: 1,
        tex_h: 1,
        src_rect: None,
        flip_x: false,
        rgba_pixels: Arc::new(vec![255, 0, 0, 255]),
        z_layer: owo_mux::render_target::Z_PANEL,
    });
    extreme_scene.push_text(SceneText {
        id: "extreme_text".into(),
        x: f64::MAX,
        y: 0.0,
        width: f64::MAX,
        height: 16.0,
        text: "overflow".into(),
        font_size: f64::MAX,
        bold: false,
        color: fill,
        align: TextAlign::Left,
        z_layer: owo_mux::render_target::Z_PANEL,
    });
    let _ = target.render_frame(&extreme_scene)?;

    // MuxSkin recolors semantic "glow" quads.
    let reg = PaletteRegistry::new();
    let skin = MuxSkin::from_registry(&reg, DisplayMode::Fun, "slate-dark", "cyber-arcade", true);
    let mut skin_scene = RenderScene::new(32, 32, 1.0, bg, "clean-studio", DisplayMode::Boring);
    skin_scene.push_quad(SceneQuad::new(
        "glow_strip",
        "glow",
        0.0,
        0.0,
        10.0,
        10.0,
        ColorRgba::rgb(0, 0, 0),
    ));
    skin.apply_to_scene(&mut skin_scene);
    assert_eq!(skin_scene.quads[0].color, skin.tokens().glow);

    Ok(())
}

#[test]
fn raster_full_1440x900_2x_frame_renders_under_50ms_debug() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = PaletteRegistry::new();
    let theme = reg.resolve(DisplayMode::Fun, "slate-dark", "cyber-arcade", true);
    let t = theme.tokens;

    let mut scene = RenderScene::new(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        2.0,
        t.bg,
        "pixel-biome",
        DisplayMode::Fun,
    );
    scene.push_quad(
        SceneQuad::new("top_bar", "chrome", 0.0, 0.0, 1440.0, 40.0, t.panel)
            .with_border(t.border, t.border_px),
    );
    scene.push_quad(
        SceneQuad::new("left_rail", "panel", 12.0, 52.0, 288.0, 836.0, t.panel)
            .with_border(t.border, t.border_px)
            .with_shadow(t.shadow_dx, t.shadow_dy, t.shadow_alpha),
    );
    scene.push_quad(
        SceneQuad::new("term_pane", "term_bg", 312.0, 52.0, 820.0, 836.0, t.term_bg)
            .with_border(t.border_hi, t.border_px)
            .with_shadow(t.shadow_dx, t.shadow_dy, t.shadow_alpha),
    );
    for i in 0..16 {
        scene.push_text(SceneText {
            id: format!("line_{i}"),
            x: 328.0,
            y: 70.0 + f64::from(i) * 20.0,
            width: 780.0,
            height: 18.0,
            text: format!("owo@v2 ~/workspace $ cargo test --workspace # line {i}"),
            font_size: 12.0,
            bold: i == 0,
            color: t.text,
            align: TextAlign::Left,
            z_layer: owo_mux::render_target::Z_PANEL,
        });
    }

    let sprite_px = Arc::new(vec![255u8; 64 * 64 * 4]);
    scene.push_sprite(SceneSprite {
        id: "buddy".into(),
        x: 24.0,
        y: 64.0,
        width: 96.0,
        height: 96.0,
        tex_w: 64,
        tex_h: 64,
        src_rect: None,
        flip_x: false,
        rgba_pixels: sprite_px,
        z_layer: owo_mux::render_target::Z_PANEL,
    });

    // Warm up once (font registration), then measure steady-state frame time.
    let _ = target.render_frame(&scene)?;
    let started = Instant::now();
    let frame = target.render_frame(&scene)?;
    let elapsed_ms = started.elapsed().as_millis();

    assert_eq!(frame.width, 2880);
    assert_eq!(frame.height, 1800);
    assert!(
        elapsed_ms < 50,
        "1440x900 @ 2x raster took {elapsed_ms} ms (budget < 50 ms)"
    );

    Ok(())
}

#[test]
fn palette_tokens_match_exact_variant_16_biomes_and_chrome() -> TestResult {
    let reg = common::registry_with_shipped_biomes();

    let fun_checks = [
        (
            "ancient-temple",
            ColorRgba::rgb(0x84, 0xcc, 0x16),
            ColorRgba::rgb(0xff, 0x9f, 0x1c),
            ColorRgba::rgb(0x9c, 0x8f, 0x80),
            2.0,
        ),
        (
            "space",
            ColorRgba::rgb(0x22, 0xd3, 0xee),
            ColorRgba::rgb(0xfb, 0xbf, 0x24),
            ColorRgba::rgb(0x64, 0x74, 0x8b),
            2.0,
        ),
        (
            "christmas",
            ColorRgba::rgb(0x4a, 0xde, 0x80),
            ColorRgba::rgb(0xfb, 0xbf, 0x24),
            ColorRgba::rgb(0x94, 0xa3, 0xb8),
            2.0,
        ),
        (
            "cozy-studio",
            ColorRgba::rgb(0x86, 0xef, 0xac),
            ColorRgba::rgb(0xf5, 0x9e, 0x0b),
            ColorRgba::rgb(0xa8, 0xa2, 0x9e),
            2.0,
        ),
        (
            "deep-ocean",
            ColorRgba::rgb(0x2d, 0xd4, 0xbf),
            ColorRgba::rgb(0xfb, 0x71, 0x85),
            ColorRgba::rgb(0x64, 0x87, 0x94),
            2.0,
        ),
        (
            "sakura-shrine",
            ColorRgba::rgb(0xf9, 0xa8, 0xd4),
            ColorRgba::rgb(0xfb, 0xbf, 0x24),
            ColorRgba::rgb(0x9e, 0x76, 0x84),
            2.0,
        ),
        (
            "cyber-arcade",
            ColorRgba::rgb(0xa3, 0xe6, 0x35),
            ColorRgba::rgb(0xfd, 0xe0, 0x47),
            ColorRgba::rgb(0x7c, 0x6c, 0xa6),
            3.0,
        ),
        (
            "enchanted-forest",
            ColorRgba::rgb(0x4a, 0xde, 0x80),
            ColorRgba::rgb(0xfd, 0xe0, 0x47),
            ColorRgba::rgb(0x76, 0x8c, 0x72),
            2.0,
        ),
        (
            "fourth-of-july",
            ColorRgba::rgb(0x60, 0xa5, 0xfa),
            ColorRgba::rgb(0xfb, 0xbf, 0x24),
            ColorRgba::rgb(0x6b, 0x7f, 0xa8),
            2.0,
        ),
        (
            "halloween",
            ColorRgba::rgb(0xa3, 0xe6, 0x35),
            ColorRgba::rgb(0xfb, 0x92, 0x3c),
            ColorRgba::rgb(0x87, 0x6f, 0x9e),
            2.0,
        ),
    ];

    for (id, ok, warn, idle, border_px) in fun_checks {
        let desc = reg
            .get(PaletteKind::Fun, id)
            .ok_or_else(|| format!("missing Fun biome {id}"))?;
        assert_eq!(desc.tokens.ok, ok, "{id}.ok");
        assert_eq!(desc.tokens.warn, warn, "{id}.warn");
        assert_eq!(desc.tokens.idle, idle, "{id}.idle");
        assert_eq!(desc.tokens.border_px, border_px, "{id}.border_px");
        assert_eq!(desc.tokens.shadow_dx, 4.0, "{id}.shadow_dx");
        assert_eq!(desc.tokens.shadow_dy, 4.0, "{id}.shadow_dy");
        assert_eq!(desc.tokens.shadow_alpha, 140, "{id}.shadow_alpha");
        assert!(desc.tokens.glow.a > 0, "{id}.glow alpha");
    }

    for id in ["slate-dark", "graphite", "paper-light", "nord-clean"] {
        let desc = reg
            .get(PaletteKind::Boring, id)
            .ok_or_else(|| format!("missing Boring palette {id}"))?;
        assert_eq!(desc.tokens.border_px, 1.0, "{id}.border_px");
        assert_eq!(desc.tokens.shadow_dx, 0.0, "{id}.shadow_dx");
        assert_eq!(desc.tokens.shadow_dy, 2.0, "{id}.shadow_dy");
        assert_eq!(desc.tokens.shadow_alpha, 60, "{id}.shadow_alpha");
        assert!(desc.tokens.glow.a > 0, "{id}.glow alpha");
    }

    Ok(())
}

#[test]
fn png32_decoder_loads_real_buddy_sheets_and_extracts_8x4_frames() -> TestResult {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for buddy in ["owo_bot", "pincer"] {
        let sheet_path = manifest_dir
            .join("..")
            .join("..")
            .join("spec")
            .join("buddies")
            .join(buddy)
            .join("sheet.png");
        let bytes = fs::read(&sheet_path)?;
        let (w, h, rgba) = decode_png_rgba(&bytes)?;
        assert_eq!((w, h), (512, 256), "{buddy} sheet must be 512x256");
        assert_eq!(rgba.len(), 512 * 256 * 4);

        let sheet = AtlasSpriteSheet::new_grid(buddy, 1, w, h, 8, 4, rgba)?;
        assert_eq!((sheet.cols(), sheet.rows()), (8, 4));
        assert_eq!(sheet.frame_count(), 32);
        assert_eq!(sheet.frame_rect(0), (0, 0, 64, 64));
        assert_eq!(sheet.frame_rect(7), (448, 0, 64, 64));
        assert_eq!(sheet.frame_rect(8), (0, 64, 64, 64));
        assert_eq!(sheet.frame_rect(25), (64, 192, 64, 64));

        let frame0 = sheet.extract_frame_rgba(0);
        assert_eq!(frame0.len(), 64 * 64 * 4);
        assert!(
            frame0.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
            "{buddy} frame 0 must contain visible sprite pixels"
        );
        assert!(
            frame0.as_chunks::<4>().0.iter().any(|px| px[3] == 0),
            "{buddy} frame 0 must contain transparent background pixels"
        );
    }

    // Fail-closed negative checks on invalid PNG payloads.
    assert!(matches!(
        decode_png_rgba(b"not a png"),
        Err(AtlasError::InvalidPng(_))
    ));
    assert!(matches!(
        decode_png_rgba(&[]),
        Err(AtlasError::InvalidPng(_))
    ));

    // Verify color_type=2 (RGB) and all 5 PNG scanline filters (None, Sub, Up, Average, Paeth).
    // 4x5 image (height=5 so each row exercises one of filters 0..=4).
    let w = 4u32;
    let h = 5u32;
    let rgb_pixels: Vec<u8> = (0..(w * h))
        .flat_map(|idx| {
            let r = ((idx * 37 + 11) % 256) as u8;
            let g = ((idx * 73 + 53) % 256) as u8;
            let b = ((idx * 19 + 97) % 256) as u8;
            [r, g, b]
        })
        .collect();
    let encoded_rgb = encode_test_png_all_filters(w, h, 2, &rgb_pixels);
    let (dec_w, dec_h, dec_rgba) = decode_png_rgba(&encoded_rgb)?;
    assert_eq!((dec_w, dec_h), (w, h));
    for (idx, chunk) in dec_rgba.as_chunks::<4>().0.iter().enumerate() {
        let base = idx * 3;
        assert_eq!(
            chunk,
            &[
                rgb_pixels[base],
                rgb_pixels[base + 1],
                rgb_pixels[base + 2],
                255
            ],
            "RGB filter round-trip mismatch at pixel {idx}"
        );
    }

    // Corrupt CRC fails closed.
    let mut bad_crc = encoded_rgb;
    if let Some(last) = bad_crc.last_mut() {
        *last ^= 0xFF;
    }
    assert!(matches!(
        decode_png_rgba(&bad_crc),
        Err(AtlasError::InvalidPng(_))
    ));

    Ok(())
}

fn encode_test_png_all_filters(width: u32, height: u32, color_type: u8, pixels: &[u8]) -> Vec<u8> {
    let bpp = if color_type == 6 { 4usize } else { 3usize };
    let row_bytes = (width as usize) * bpp;
    let mut scanlines = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for y in 0..(height as usize) {
        let filter = (y % 5) as u8;
        scanlines.push(filter);
        let cur = &pixels[y * row_bytes..(y + 1) * row_bytes];
        let prev = if y > 0 {
            Some(&pixels[(y - 1) * row_bytes..y * row_bytes])
        } else {
            None
        };
        for i in 0..row_bytes {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev.map_or(0, |p| p[i]);
            let c = if i >= bpp {
                prev.map_or(0, |p| p[i - bpp])
            } else {
                0
            };
            let pred = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) >> 1) as u8,
                _ => {
                    let (ai, bi, ci) = (i32::from(a), i32::from(b), i32::from(c));
                    let p = ai + bi - ci;
                    let (pa, pb, pc) = ((p - ai).abs(), (p - bi).abs(), (p - ci).abs());
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
            };
            scanlines.push(cur[i].wrapping_sub(pred));
        }
    }

    let mut zlib_stream = vec![0x78u8, 0x01, 0x01];
    let len_u16 = scanlines.len() as u16;
    zlib_stream.extend_from_slice(&len_u16.to_le_bytes());
    zlib_stream.extend_from_slice(&(!len_u16).to_le_bytes());
    zlib_stream.extend_from_slice(&scanlines);
    let (mut s1, mut s2) = (1u32, 0u32);
    for &byte in &scanlines {
        s1 = (s1 + u32::from(byte)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    zlib_stream.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
    push_png_chunk(&mut out, *b"IHDR", &ihdr);
    push_png_chunk(&mut out, *b"IDAT", &zlib_stream);
    push_png_chunk(&mut out, *b"IEND", &[]);
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

#[test]
fn slot_canvas_emits_scene_sprite_when_atlas_exists_and_fallback_when_missing() -> TestResult {
    let bounds = LayoutRect {
        id: "habitat".into(),
        x: 0.0,
        y: 40.0,
        width: 288.0,
        height: 92.0,
        kind: Some("slot".into()),
        extra: serde_json::Map::new(),
    };
    let mut canvas = SlotCanvas::new("habitat", bounds);
    let _ = canvas.sync_pack_rev(1, None);

    let mut rgba = vec![0u8; 128 * 128 * 4];
    // Fill frame 2 (col 0, row 1 in 2x2 64x64 grid) with distinct green pixels.
    for y in 64..128usize {
        for x in 0..64usize {
            let idx = (y * 128 + x) * 4;
            rgba[idx..idx + 4].copy_from_slice(&[20, 220, 80, 255]);
        }
    }
    let sheet = AtlasSpriteSheet::new_grid("buddy_grid", 1, 128, 128, 2, 2, rgba)?;
    canvas.atlas_mut().insert(sheet)?;

    canvas.apply_ambient(AmbientSlotDescriptor {
        pack_rev: 1,
        frame_seq: 1,
        sprites: vec![
            SpriteDrawCall {
                id: "present".into(),
                atlas_key: "buddy_grid".into(),
                frame_index: 2,
                x: 8.0,
                y: 8.0,
                width: 64.0,
                height: 64.0,
                fallback_color: [255, 0, 0, 255],
            },
            SpriteDrawCall {
                id: "missing".into(),
                atlas_key: "absent_key".into(),
                frame_index: 0,
                x: 80.0,
                y: 8.0,
                width: 32.0,
                height: 32.0,
                fallback_color: [255, 0, 0, 255],
            },
        ],
        quads: Vec::new(),
    })?;

    let desc = canvas
        .render(100, DisplayMode::Fun)?
        .ok_or("expected Fun SlotDescriptor")?;
    assert_eq!(desc.sprites.len(), 1);
    assert_eq!(desc.sprites[0].id, "present");
    assert_eq!((desc.sprites[0].tex_w, desc.sprites[0].tex_h), (64, 64));
    assert_eq!(&desc.sprites[0].rgba_pixels[0..4], &[20, 220, 80, 255]);

    assert_eq!(desc.quads.len(), 1);
    assert_eq!(desc.quads[0].id, "missing");
    assert_eq!(desc.quads[0].color, ColorRgba::rgba(255, 0, 0, 255));

    Ok(())
}

fn build_fun_ancient_temple_2880x1800_scene(
    now_ms: u64,
) -> Result<RenderScene, Box<dyn std::error::Error>> {
    let mut shell = owo_mux::shell::BoringShell::new();
    common::load_shipped_packs_into_shell(&mut shell);
    shell.set_buddy_installed(true);
    shell.set_display_mode(DisplayMode::Fun);
    let cap_state = owo_mux::headless::HeadlessCaptureState {
        biome: Some("ancient-temple".into()),
        ..Default::default()
    };
    shell.apply_capture_state(&cap_state, now_ms);
    let mut term_bytes = Vec::new();
    for i in 0..24u32 {
        let line = format!(
            "\x1b[1;32mowo@mac\x1b[0m \x1b[38;2;245;158;11m~/owo-core-v2\x1b[0m $ cargo test -p owo-mux -- frame_row_{i:02} [ok 1.2ms]\r\n"
        );
        term_bytes.extend_from_slice(line.as_bytes());
    }
    shell.terminal_mut().screen_mut().feed_bytes(&term_bytes);
    let (scene, _rects) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, now_ms)?;
    Ok(scene)
}

#[test]
fn raster_cached_warm_frames_are_pixel_identical_to_fresh_target() -> TestResult {
    let scene = build_fun_ancient_temple_2880x1800_scene(1_000)?;
    let mut cached_target = SceneRasterTarget::new()?;
    let cold = cached_target.render_frame(&scene)?;
    let warm = cached_target.render_frame(&scene)?;

    let mut fresh_target = SceneRasterTarget::new()?;
    let fresh = fresh_target.render_frame(&scene)?;

    assert_eq!(cold.width, 2880);
    assert_eq!(cold.height, 1800);
    assert_eq!(
        cold.rgba_pixels, warm.rgba_pixels,
        "warm cached frame MUST be bit-for-bit pixel-identical to cold frame"
    );
    assert_eq!(
        warm.rgba_pixels, fresh.rgba_pixels,
        "warm cached frame MUST be bit-for-bit pixel-identical to fresh SceneRasterTarget"
    );

    // Zero-allocation `render_frame_into` path must match `render_frame` bit-for-bit.
    let mut reused_buf = Vec::new();
    let timings1 = cached_target.render_frame_into(&scene, &mut reused_buf)?;
    let timings2 = cached_target.render_frame_into(&scene, &mut reused_buf)?;
    assert_eq!((timings1.width, timings1.height), (2880, 1800));
    assert_eq!((timings2.width, timings2.height), (2880, 1800));
    assert_eq!(
        reused_buf, fresh.rgba_pixels,
        "reused-buffer render_frame_into MUST be bit-for-bit identical to render_frame"
    );

    let stats = cached_target.cache_stats();
    assert!(
        stats.backdrop_cached,
        "Fun Ancient Temple static Z_BACKDROP must be cached"
    );
    assert!(
        stats.text_entries > 0,
        "CoreText run cache must populate on warm frames"
    );
    assert!(
        stats.glow_entries > 0,
        "Glow stamp cache must populate on warm frames"
    );
    Ok(())
}

#[test]
fn raster_caches_enforce_hard_lru_entry_and_byte_bounds() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let bg = ColorRgba::rgb(12, 14, 19);
    let fg = ColorRgba::rgb(240, 230, 210);

    // Push > 1024 distinct text strings to prove LRU eviction enforces hard caps.
    let mut scene = RenderScene::new(320, 64, 1.0, bg, "pixel-biome", DisplayMode::Fun);
    for i in 0..1_100u32 {
        scene.texts.clear();
        scene.push_text(SceneText {
            id: format!("t_{i}"),
            x: 4.0,
            y: 4.0,
            width: 200.0,
            height: 20.0,
            text: format!("lru_entry_{i:04}"),
            font_size: 12.0,
            bold: false,
            color: fg,
            align: TextAlign::Left,
            z_layer: owo_mux::render_target::Z_PANEL,
        });
        let _ = target.render_frame_in_place(&scene)?;
    }

    // Push > 64 distinct glow radii/colors to prove glow LRU cap.
    scene.texts.clear();
    for i in 0..80u32 {
        scene.glows.clear();
        scene.push_glow(owo_mux::render_target::SceneGlow::new(
            format!("g_{i}"),
            64.0,
            32.0,
            8.0 + f64::from(i % 24),
            [
                ColorRgba::rgba(255, (i * 3) as u8, 40, 140),
                ColorRgba::rgba(255, (i * 3) as u8, 20, 60),
                ColorRgba::rgba(255, (i * 3) as u8, 0, 0),
            ],
            owo_mux::render_target::Z_CHROME_ORNAMENT,
        ));
        let _ = target.render_frame_in_place(&scene)?;
    }

    let stats = target.cache_stats();
    assert!(
        stats.text_entries <= 1024,
        "text cache exceeded 1024 entries: {}",
        stats.text_entries
    );
    assert!(
        stats.text_bytes <= 16 * 1024 * 1024,
        "text cache exceeded 16 MiB: {}",
        stats.text_bytes
    );
    assert!(
        stats.glow_entries <= 64,
        "glow cache exceeded 64 entries: {}",
        stats.glow_entries
    );
    assert!(
        stats.glow_bytes <= 16 * 1024 * 1024,
        "glow cache exceeded 16 MiB: {}",
        stats.glow_bytes
    );
    Ok(())
}

#[test]
fn raster_fun_ancient_temple_2880x1800_warm_frame_latency_budget() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let scenes: Vec<RenderScene> = (0..22u64)
        .map(|i| build_fun_ancient_temple_2880x1800_scene(1_000 + i * 166))
        .collect::<Result<Vec<_>, _>>()?;

    // Warm up font/text/glow/backdrop caches across 2 frames.
    let mut reused = Vec::new();
    let _ = target.render_frame_into(&scenes[0], &mut reused)?;
    let _ = target.render_frame_into(&scenes[1], &mut reused)?;

    // Measure 20 consecutive warm frames on the live-window reused-buffer path (`render_frame_into`).
    let mut reused_us = Vec::with_capacity(20);
    for scene in &scenes[2..] {
        let started = Instant::now();
        let timings = target.render_frame_into(scene, &mut reused)?;
        let elapsed_us = started.elapsed().as_micros() as u64;
        assert_eq!((timings.width, timings.height), (2880, 1800));
        reused_us.push(elapsed_us);
    }
    reused_us.sort_unstable();
    let r_min_ms = (reused_us[0] as f64) / 1000.0;
    let r_med_us = reused_us[reused_us.len() / 2];
    let r_med_ms = (r_med_us as f64) / 1000.0;
    let r_p95_us = reused_us[(reused_us.len() * 95) / 100];
    let r_p95_ms = (r_p95_us as f64) / 1000.0;
    let r_fps = 1_000_000.0 / (r_med_us.max(1) as f64);

    // Measure 20 consecutive warm frames on the allocating `MuxRenderTarget::render_frame` path.
    let mut samples_us = Vec::with_capacity(20);
    for scene in &scenes[2..] {
        let started = Instant::now();
        let frame = target.render_frame(scene)?;
        let elapsed_us = started.elapsed().as_micros() as u64;
        assert_eq!((frame.width, frame.height), (2880, 1800));
        samples_us.push(elapsed_us);
    }
    samples_us.sort_unstable();
    let min_us = samples_us[0];
    let median_us = samples_us[samples_us.len() / 2];
    let p95_us = samples_us[(samples_us.len() * 95) / 100];
    let median_ms = (median_us as f64) / 1000.0;
    let p95_ms = (p95_us as f64) / 1000.0;
    let min_ms = (min_us as f64) / 1000.0;
    let eff_fps = 1_000_000.0 / (median_us.max(1) as f64);

    eprintln!(
        "[bench 2880x1800 Fun Ancient Temple 20-frame render_frame_into (reused)] min={r_min_ms:.2}ms median={r_med_ms:.2}ms p95={r_p95_ms:.2}ms (~{r_fps:.0} FPS)"
    );
    eprintln!(
        "[bench 2880x1800 Fun Ancient Temple 20-frame render_frame (owned)]      min={min_ms:.2}ms median={median_ms:.2}ms p95={p95_ms:.2}ms (~{eff_fps:.0} FPS) texts={} quads={} glows={} sprites={}",
        scenes[2].texts.len(),
        scenes[2].quads.len(),
        scenes[2].glows.len(),
        scenes[2].sprites.len(),
    );

    if cfg!(not(debug_assertions)) {
        assert!(
            r_med_us < 5_000,
            "release warm 2880x1800 reused-buffer median {r_med_ms:.2}ms exceeded 5.0ms budget (p95={r_p95_ms:.2}ms)"
        );
        assert!(
            median_us < 6_000,
            "release warm 2880x1800 Fun Ancient Temple median {median_ms:.2}ms exceeded 6.0ms budget (p95={p95_ms:.2}ms)"
        );
        assert!(
            p95_us < 8_000,
            "release warm 2880x1800 Fun Ancient Temple p95 {p95_ms:.2}ms exceeded 8.0ms budget"
        );
    } else {
        assert!(
            r_med_us < 120_000,
            "debug warm 2880x1800 reused-buffer median {r_med_ms:.2}ms exceeded 120.0ms CI budget"
        );
    }
    Ok(())
}
