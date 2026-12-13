//! All 10 living pixel biomes for Variant `#16` (`OwO-Workshop/owo-core-v2#72`,
//! ported verbatim from `prototype-16.html`):
//! - Ambient backdrops (`Z_BACKDROP = 0`)
//! - Primary frame ornaments (`Z_CHROME_ORNAMENT = 20`) & modal ornaments (`Z_MODAL_ORNAMENT = 60`)
//! - 10 living `268x92` habitat room dioramas (sky, `130x10` pixel floor, `16x20` animated props)
//! - Master OwO Helper hallway (`300x44`) & Buddy Customizer dressing room (`220x40`)
//! - Biome-specific `.v16-frame` interior textures (wood planks, pegboard dots, shoji lattice)

use std::f64::consts::TAU;
use std::sync::{Arc, OnceLock};

use crate::px_icon::{px_icon_sprite, PixelCanvas, PxIcon};
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneGlow, SceneQuad, SceneSprite, SceneText, TextAlign,
    Z_BACKDROP, Z_CHROME_ORNAMENT, Z_MODAL_ORNAMENT, Z_PANEL,
};

/// Canonical Variant `#16` Fun biome IDs in exact picker order (`1/10..10/10`).
pub const ALL_BIOME_IDS: [&str; 10] = [
    "ancient-temple",
    "space",
    "christmas",
    "cozy-studio",
    "deep-ocean",
    "sakura-shrine",
    "cyber-arcade",
    "enchanted-forest",
    "fourth-of-july",
    "halloween",
];

/// Primary chrome panel rectangles passed to [`append_primary_frame_ornaments`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrimaryFrameRects {
    pub top_bar: Rect,
    pub left_rail: Rect,
    pub main_term: Rect,
    pub right_panel: Option<Rect>,
}

impl PrimaryFrameRects {
    #[must_use]
    pub const fn new(
        top_bar: Rect,
        left_rail: Rect,
        main_term: Rect,
        right_panel: Option<Rect>,
    ) -> Self {
        Self {
            top_bar,
            left_rail,
            main_term,
            right_panel,
        }
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> ColorRgba {
    ColorRgba::rgb(r, g, b)
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> ColorRgba {
    ColorRgba::rgba(r, g, b, a)
}

fn lerp_color(a: ColorRgba, b: ColorRgba, t: f64) -> ColorRgba {
    let t = t.clamp(0.0, 1.0);
    ColorRgba::rgba(
        (f64::from(a.r) + (f64::from(b.r) - f64::from(a.r)) * t).round() as u8,
        (f64::from(a.g) + (f64::from(b.g) - f64::from(a.g)) * t).round() as u8,
        (f64::from(a.b) + (f64::from(b.b) - f64::from(a.b)) * t).round() as u8,
        (f64::from(a.a) + (f64::from(b.a) - f64::from(a.a)) * t).round() as u8,
    )
}

fn step_phase(t_ms: u64, period_ms: u64, delay_ms: u64, steps: u64) -> f64 {
    if period_ms == 0 || steps == 0 {
        return 0.0;
    }
    let elapsed = t_ms.wrapping_add(delay_ms) % period_ms;
    let bucket = (elapsed * steps) / period_ms;
    (bucket as f64) / (steps as f64)
}

fn linear_phase(t_ms: u64, period_ms: u64, delay_ms: u64) -> f64 {
    if period_ms == 0 {
        return 0.0;
    }
    ((t_ms.wrapping_add(delay_ms) % period_ms) as f64) / (period_ms as f64)
}

fn flame_is_b(t_ms: u64, period_ms: u64) -> bool {
    if period_ms == 0 {
        return false;
    }
    ((t_ms / (period_ms / 2).max(1)) & 1) == 1
}

// =========================================================================
// 1. AMBIENT BACKDROPS (Layer Z_BACKDROP = 0, All 10 Biomes)
// =========================================================================

/// Appends the full-window living pixel backdrop for `biome_id` at `Z_BACKDROP = 0`.
/// Respects `reduce_motion` by freezing time-based particle/glow animations at `t = 0`.
pub fn append_biome_backdrop(
    scene: &mut RenderScene,
    biome_id: &str,
    width: f64,
    height: f64,
    now_ms: u64,
    reduce_motion: bool,
) {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return;
    }
    let t_ms = if reduce_motion { 0 } else { now_ms };
    let max_dim = width.max(height);

    match biome_id {
        "ancient-temple" => {
            scene.push_glow(SceneGlow::new(
                "bg_temple_glow_l",
                width * 0.08,
                height * 0.12,
                max_dim * 0.36,
                [
                    rgba(255, 145, 36, 41),
                    rgba(255, 145, 36, 16),
                    rgba(255, 145, 36, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_temple_glow_r",
                width * 0.92,
                height * 0.12,
                max_dim * 0.36,
                [
                    rgba(255, 145, 36, 36),
                    rgba(255, 145, 36, 14),
                    rgba(255, 145, 36, 0),
                ],
                Z_BACKDROP,
            ));
            // 16px horizontal stone courses every 32px.
            let mut y = 0.0;
            let mut idx = 0usize;
            while y < height {
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_temple_course_{idx}"),
                        "backdrop",
                        0.0,
                        y,
                        width,
                        16.0,
                        rgba(255, 255, 255, 4),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                y += 32.0;
                idx += 1;
            }
            // 8 floating 4x4 #fbbf24 glowing embers (4600ms steps(12)).
            let embers: [(f64, f64, u64); 8] = [
                (0.07, 0.22, 0),
                (0.19, 0.68, 1100),
                (0.31, 0.40, 2300),
                (0.46, 0.78, 600),
                (0.62, 0.26, 1800),
                (0.75, 0.62, 2900),
                (0.88, 0.30, 300),
                (0.93, 0.74, 2000),
            ];
            for (i, (xp, yp, del)) in embers.iter().enumerate() {
                let p = step_phase(t_ms, 4_600, *del, 12);
                let ex = width * xp + 12.0 * p;
                let ey = height * yp - 36.0 * p;
                let alpha = if p < 0.15 {
                    ((p / 0.15) * 240.0) as u8
                } else if p > 0.85 {
                    (((1.0 - p) / 0.15) * 240.0) as u8
                } else {
                    240
                };
                if alpha > 0 {
                    scene.push_glow(SceneGlow::new(
                        format!("bg_temple_ember_glow_{i}"),
                        ex + 2.0,
                        ey + 2.0,
                        10.0,
                        [
                            rgba(0xf5, 0x9e, 0x0b, alpha / 2),
                            rgba(0xf5, 0x9e, 0x0b, alpha / 5),
                            rgba(0xf5, 0x9e, 0x0b, 0),
                        ],
                        Z_BACKDROP,
                    ));
                    scene.push_quad(
                        SceneQuad::new(
                            format!("bg_temple_ember_{i}"),
                            "backdrop",
                            ex,
                            ey,
                            4.0,
                            4.0,
                            rgba(0xfb, 0xbf, 0x24, alpha),
                        )
                        .with_z_layer(Z_BACKDROP),
                    );
                }
            }
        }
        "space" => {
            scene.push_glow(SceneGlow::new(
                "bg_space_glow_1",
                width * 0.75,
                height * 0.22,
                max_dim * 0.44,
                [
                    rgba(56, 189, 248, 36),
                    rgba(56, 189, 248, 14),
                    rgba(56, 189, 248, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_space_glow_2",
                width * 0.20,
                height * 0.85,
                max_dim * 0.42,
                [
                    rgba(14, 165, 233, 26),
                    rgba(168, 85, 247, 12),
                    rgba(14, 165, 233, 0),
                ],
                Z_BACKDROP,
            ));
            append_grid_lines(
                scene,
                "bg_space",
                width,
                height,
                24.0,
                rgba(56, 189, 248, 8),
                rgba(56, 189, 248, 8),
            );
            let stars: [(f64, f64, f64, u64); 15] = [
                (0.05, 0.10, 2.0, 0),
                (0.13, 0.26, 4.0, 800),
                (0.21, 0.14, 2.0, 1500),
                (0.30, 0.44, 2.0, 300),
                (0.38, 0.18, 4.0, 2100),
                (0.47, 0.68, 2.0, 1100),
                (0.54, 0.12, 2.0, 2600),
                (0.63, 0.34, 4.0, 500),
                (0.71, 0.16, 2.0, 1900),
                (0.79, 0.52, 2.0, 200),
                (0.87, 0.22, 4.0, 1300),
                (0.94, 0.66, 2.0, 2200),
                (0.12, 0.78, 2.0, 1400),
                (0.28, 0.86, 4.0, 600),
                (0.68, 0.82, 2.0, 1700),
            ];
            for (i, (xp, yp, sz, del)) in stars.iter().enumerate() {
                let p = step_phase(t_ms, 2_800, *del, 3);
                let alpha = if p < 0.34 {
                    255
                } else if p < 0.67 {
                    150
                } else {
                    85
                };
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_space_star_{i}"),
                        "backdrop",
                        width * xp,
                        height * yp,
                        *sz,
                        *sz,
                        rgba(0xe0, 0xf2, 0xfe, alpha),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        "christmas" => {
            scene.push_glow(SceneGlow::new(
                "bg_xmas_hearth",
                width * 0.50,
                height,
                max_dim * 0.54,
                [
                    rgba(251, 146, 60, 46),
                    rgba(251, 146, 60, 18),
                    rgba(251, 146, 60, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_xmas_pine",
                width * 0.20,
                height * 0.10,
                max_dim * 0.40,
                [
                    rgba(74, 222, 128, 20),
                    rgba(74, 222, 128, 8),
                    rgba(74, 222, 128, 0),
                ],
                Z_BACKDROP,
            ));
            // Cabin wood plank seams.
            let mut y = 0.0;
            let mut idx = 0usize;
            while y < height {
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_xmas_plank_{idx}"),
                        "backdrop",
                        0.0,
                        y + 20.0,
                        width,
                        2.0,
                        rgba(0, 0, 0, 18),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                y += 22.0;
                idx += 1;
            }
            let cols = [4, 12, 20, 29, 37, 46, 55, 64, 73, 82, 90, 16, 42, 68, 86];
            for (i, col) in cols.iter().enumerate() {
                let sz = if i % 3 == 0 { 4.0 } else { 2.0 };
                let dur = 5_800 + ((i % 5) as u64) * 1_300;
                let del = ((i as u64) * 700) % 5_500;
                let p = linear_phase(t_ms, dur, del);
                let fx = width * (f64::from(*col) / 100.0) + (p * 12.0).sin() * 6.0;
                let fy = -8.0 + p * (height + 16.0);
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_xmas_flake_{i}"),
                        "backdrop",
                        fx,
                        fy,
                        sz,
                        sz,
                        rgba(0xf8, 0xfa, 0xfc, 209),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        "cozy-studio" => {
            scene.push_glow(SceneGlow::new(
                "bg_studio_lamp",
                width * 0.86,
                height * 0.06,
                max_dim * 0.46,
                [
                    rgba(251, 191, 36, 56),
                    rgba(251, 191, 36, 20),
                    rgba(251, 191, 36, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_studio_cone",
                width * 0.82,
                80.0,
                260.0,
                [
                    rgba(253, 224, 71, 41),
                    rgba(253, 224, 71, 14),
                    rgba(253, 224, 71, 0),
                ],
                Z_BACKDROP,
            ));
            // 16x16 pegboard dot matrix (tile as cached 16x16 sprite across viewport in 16x16 steps or bands).
            let dot_sprite = studio_pegboard_tile();
            let tile_w = 128.0;
            let tile_h = 128.0;
            let mut ty = 0.0;
            let mut row = 0usize;
            while ty < height {
                let mut tx = 0.0;
                let mut col = 0usize;
                while tx < width {
                    scene.push_sprite(
                        SceneSprite::new(
                            format!("bg_studio_peg_{row}_{col}"),
                            Rect::new(tx, ty, tile_w, tile_h),
                            128,
                            128,
                            Arc::clone(dot_sprite),
                        )
                        .with_z_layer(Z_BACKDROP),
                    );
                    tx += tile_w;
                    col += 1;
                }
                ty += tile_h;
                row += 1;
            }
        }
        "deep-ocean" => {
            scene.push_glow(SceneGlow::new(
                "bg_ocean_top",
                width * 0.50,
                0.0,
                max_dim * 0.55,
                [
                    rgba(45, 212, 191, 41),
                    rgba(45, 212, 191, 15),
                    rgba(45, 212, 191, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_ocean_bot",
                width * 0.18,
                height * 0.92,
                max_dim * 0.46,
                [
                    rgba(56, 189, 248, 36),
                    rgba(56, 189, 248, 12),
                    rgba(56, 189, 248, 0),
                ],
                Z_BACKDROP,
            ));
            // Subtle caustic bands every 28px.
            let mut y = 0.0;
            let mut idx = 0usize;
            while y < height {
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_ocean_caustic_{idx}"),
                        "backdrop",
                        0.0,
                        y,
                        width,
                        12.0,
                        rgba(45, 212, 191, 6),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                y += 28.0;
                idx += 1;
            }
            let cols = [6, 15, 24, 34, 48, 60, 72, 83, 92, 18, 54, 78];
            for (i, col) in cols.iter().enumerate() {
                let sz = if i % 3 == 0 { 6.0 } else { 4.0 };
                let dur = 5_200 + ((i % 4) as u64) * 1_400;
                let del = ((i as u64) * 650) % 4_800;
                let p = linear_phase(t_ms, dur, del);
                let bx = width * (f64::from(*col) / 100.0) + p * 10.0;
                let by = height + 10.0 - p * (height + 24.0);
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_ocean_bubble_{i}"),
                        "backdrop",
                        bx,
                        by,
                        sz,
                        sz,
                        rgba(45, 212, 191, 46),
                    )
                    .with_border(rgba(153, 246, 228, 184), 1.5)
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        "sakura-shrine" => {
            scene.push_glow(SceneGlow::new(
                "bg_sakura_l",
                width * 0.12,
                height * 0.10,
                max_dim * 0.42,
                [
                    rgba(244, 114, 182, 46),
                    rgba(244, 114, 182, 18),
                    rgba(244, 114, 182, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_sakura_r",
                width * 0.88,
                height * 0.14,
                max_dim * 0.42,
                [
                    rgba(251, 113, 133, 41),
                    rgba(251, 113, 133, 15),
                    rgba(251, 113, 133, 0),
                ],
                Z_BACKDROP,
            ));
            append_grid_lines(
                scene,
                "bg_sakura",
                width,
                height,
                32.0,
                rgba(255, 200, 218, 8),
                rgba(255, 200, 218, 8),
            );
            let cols = [5, 14, 23, 33, 44, 56, 66, 76, 86, 94, 28, 61];
            for (i, col) in cols.iter().enumerate() {
                let dur = 6_000 + ((i % 4) as u64) * 1_200;
                let del = ((i as u64) * 800) % 5_500;
                let p = linear_phase(t_ms, dur, del);
                let px = width * (f64::from(*col) / 100.0) + (p * TAU).sin() * 18.0;
                let py = -10.0 + p * (height + 20.0);
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_sakura_petal_sh_{i}"),
                        "backdrop",
                        px + 2.0,
                        py + 2.0,
                        6.0,
                        4.0,
                        rgba(0xfb, 0xcf, 0xe8, 170),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_sakura_petal_{i}"),
                        "backdrop",
                        px,
                        py,
                        6.0,
                        4.0,
                        rgba(0xf9, 0xa8, 0xd4, 217),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        "cyber-arcade" => {
            scene.push_glow(SceneGlow::new(
                "bg_arcade_tl",
                width * 0.18,
                height * 0.12,
                max_dim * 0.44,
                [
                    rgba(232, 121, 249, 46),
                    rgba(232, 121, 249, 18),
                    rgba(232, 121, 249, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_arcade_br",
                width * 0.84,
                height * 0.88,
                max_dim * 0.46,
                [
                    rgba(34, 211, 238, 41),
                    rgba(34, 211, 238, 16),
                    rgba(34, 211, 238, 0),
                ],
                Z_BACKDROP,
            ));
            append_grid_lines(
                scene,
                "bg_arcade",
                width,
                height,
                20.0,
                rgba(232, 121, 249, 10),
                rgba(34, 211, 238, 10),
            );
            // Retro CRT scanlines (2px dark band every 4px, shimmer opacity).
            let shimmer = 0.45 + 0.35 * ((linear_phase(t_ms, 4_000, 0) * TAU).sin() * 0.5 + 0.5);
            let scan_alpha = (41.0 * shimmer).round() as u8;
            let mut y = 0.0;
            let mut idx = 0usize;
            while y < height {
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_arcade_scan_{idx}"),
                        "backdrop",
                        0.0,
                        y,
                        width,
                        2.0,
                        rgba(0, 0, 0, scan_alpha),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                y += 4.0;
                idx += 1;
            }
        }
        "enchanted-forest" => {
            scene.push_glow(SceneGlow::new(
                "bg_forest_bl",
                width * 0.16,
                height * 0.84,
                max_dim * 0.46,
                [
                    rgba(163, 230, 53, 36),
                    rgba(163, 230, 53, 14),
                    rgba(163, 230, 53, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_forest_tr",
                width * 0.86,
                height * 0.18,
                max_dim * 0.44,
                [
                    rgba(192, 132, 252, 36),
                    rgba(192, 132, 252, 14),
                    rgba(192, 132, 252, 0),
                ],
                Z_BACKDROP,
            ));
            let mut x = 0.0;
            let mut idx = 0usize;
            while x < width {
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_forest_canopy_{idx}"),
                        "backdrop",
                        x,
                        0.0,
                        18.0,
                        height,
                        rgba(255, 255, 255, 3),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                x += 36.0;
                idx += 1;
            }
            let spores: [(f64, f64, u64); 10] = [
                (0.08, 0.20, 0),
                (0.17, 0.72, 1400),
                (0.28, 0.36, 700),
                (0.41, 0.82, 2200),
                (0.53, 0.28, 1100),
                (0.66, 0.64, 2800),
                (0.77, 0.22, 400),
                (0.89, 0.58, 1900),
                (0.94, 0.80, 2500),
                (0.22, 0.54, 1600),
            ];
            for (i, (xp, yp, del)) in spores.iter().enumerate() {
                let p = step_phase(t_ms, 5_200, *del, 12);
                let sx = width * xp + 12.0 * p;
                let sy = height * yp - 36.0 * p;
                let (core, halo) = if i % 2 == 0 {
                    (rgb(0xfd, 0xe0, 0x47), rgb(0xa3, 0xe6, 0x35))
                } else {
                    (rgb(0xe9, 0xd5, 0xff), rgb(0xc0, 0x84, 0xfc))
                };
                scene.push_glow(SceneGlow::new(
                    format!("bg_forest_spore_glow_{i}"),
                    sx + 2.0,
                    sy + 2.0,
                    10.0,
                    [
                        rgba(halo.r, halo.g, halo.b, 120),
                        rgba(halo.r, halo.g, halo.b, 40),
                        rgba(halo.r, halo.g, halo.b, 0),
                    ],
                    Z_BACKDROP,
                ));
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_forest_spore_{i}"),
                        "backdrop",
                        sx,
                        sy,
                        4.0,
                        4.0,
                        core,
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        "fourth-of-july" => {
            scene.push_glow(SceneGlow::new(
                "bg_july_red",
                width * 0.20,
                height * 0.16,
                max_dim * 0.42,
                [
                    rgba(244, 63, 94, 41),
                    rgba(244, 63, 94, 15),
                    rgba(244, 63, 94, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_july_blue",
                width * 0.80,
                height * 0.18,
                max_dim * 0.44,
                [
                    rgba(96, 165, 250, 41),
                    rgba(96, 165, 250, 15),
                    rgba(96, 165, 250, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_july_gold",
                width * 0.50,
                height * 0.90,
                max_dim * 0.46,
                [
                    rgba(251, 191, 36, 26),
                    rgba(251, 191, 36, 10),
                    rgba(251, 191, 36, 0),
                ],
                Z_BACKDROP,
            ));
            let bursts: [(f64, f64, u64, ColorRgba, ColorRgba); 5] = [
                (0.14, 0.18, 0, rgb(0xf4, 0x3f, 0x5e), rgb(0xfb, 0xbf, 0x24)),
                (
                    0.36,
                    0.26,
                    1100,
                    rgb(0x60, 0xa5, 0xfa),
                    rgb(0xf8, 0xfa, 0xfc),
                ),
                (
                    0.64,
                    0.16,
                    2200,
                    rgb(0xfb, 0xbf, 0x24),
                    rgb(0xf4, 0x3f, 0x5e),
                ),
                (
                    0.84,
                    0.28,
                    600,
                    rgb(0xf8, 0xfa, 0xfc),
                    rgb(0x60, 0xa5, 0xfa),
                ),
                (
                    0.50,
                    0.66,
                    1700,
                    rgb(0xf4, 0x3f, 0x5e),
                    rgb(0x60, 0xa5, 0xfa),
                ),
            ];
            let dirs: [(f64, f64); 8] = [
                (0.0, -28.0),
                (20.0, -20.0),
                (28.0, 0.0),
                (20.0, 20.0),
                (0.0, 28.0),
                (-20.0, 20.0),
                (-28.0, 0.0),
                (-20.0, -20.0),
            ];
            for (bi, (bxp, byp, del, c1, c2)) in bursts.iter().enumerate() {
                let p = step_phase(t_ms, 3_200, *del, 10);
                let spread = if reduce_motion { 0.55 } else { p };
                let alpha = ((1.0 - spread * 0.75) * 240.0).clamp(40.0, 240.0) as u8;
                let cx = width * bxp;
                let cy = height * byp;
                for (di, (dx, dy)) in dirs.iter().enumerate() {
                    let col = if di % 2 == 0 { *c1 } else { *c2 };
                    let sx = cx + dx * spread;
                    let sy = cy + dy * spread;
                    scene.push_quad(
                        SceneQuad::new(
                            format!("bg_july_fw_{bi}_{di}"),
                            "backdrop",
                            sx,
                            sy,
                            4.0,
                            4.0,
                            rgba(col.r, col.g, col.b, alpha),
                        )
                        .with_z_layer(Z_BACKDROP),
                    );
                }
            }
        }
        "halloween" => {
            scene.push_glow(SceneGlow::new(
                "bg_hw_orange",
                width * 0.14,
                height * 0.12,
                max_dim * 0.42,
                [
                    rgba(251, 146, 60, 41),
                    rgba(251, 146, 60, 14),
                    rgba(251, 146, 60, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_hw_lime",
                width * 0.86,
                height * 0.84,
                max_dim * 0.44,
                [
                    rgba(163, 230, 53, 26),
                    rgba(163, 230, 53, 10),
                    rgba(163, 230, 53, 0),
                ],
                Z_BACKDROP,
            ));
            scene.push_glow(SceneGlow::new(
                "bg_hw_purple_moon",
                width * 0.52,
                height * 0.24,
                max_dim * 0.48,
                [
                    rgba(168, 85, 247, 36),
                    rgba(168, 85, 247, 14),
                    rgba(168, 85, 247, 0),
                ],
                Z_BACKDROP,
            ));
            let bat = halloween_bat_sprite();
            let bats: [(f64, u64, u64); 5] = [
                (0.14, 11_000, 0),
                (0.28, 14_000, 3_200),
                (0.46, 12_500, 6_100),
                (0.68, 15_000, 1_800),
                (0.22, 13_000, 8_400),
            ];
            for (i, (yp, dur, del)) in bats.iter().enumerate() {
                let p = linear_phase(t_ms, *dur, *del);
                let bx = -32.0 + p * (width + 64.0);
                let by = height * yp + (p * 2.0 * TAU).sin() * 8.0;
                scene.push_sprite(
                    SceneSprite::new(
                        format!("bg_hw_bat_{i}"),
                        Rect::new(bx, by, 22.0, 11.0),
                        12,
                        6,
                        Arc::clone(bat),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
            let wisps: [(f64, f64, u64); 5] = [
                (0.14, 0.78, 0),
                (0.34, 0.64, 1500),
                (0.58, 0.82, 2700),
                (0.82, 0.70, 900),
                (0.90, 0.42, 2100),
            ];
            for (i, (xp, yp, del)) in wisps.iter().enumerate() {
                let p = step_phase(t_ms, 5_600, *del, 12);
                let wx = width * xp + 12.0 * p;
                let wy = height * yp - 36.0 * p;
                scene.push_glow(SceneGlow::new(
                    format!("bg_hw_wisp_glow_{i}"),
                    wx + 3.0,
                    wy + 3.0,
                    12.0,
                    [
                        rgba(163, 230, 53, 140),
                        rgba(163, 230, 53, 50),
                        rgba(163, 230, 53, 0),
                    ],
                    Z_BACKDROP,
                ));
                scene.push_quad(
                    SceneQuad::new(
                        format!("bg_hw_wisp_{i}"),
                        "backdrop",
                        wx,
                        wy,
                        6.0,
                        6.0,
                        rgba(163, 230, 53, 166),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        _ => {
            append_biome_backdrop(
                scene,
                "ancient-temple",
                width,
                height,
                now_ms,
                reduce_motion,
            );
        }
    }
}

fn append_grid_lines(
    scene: &mut RenderScene,
    prefix: &str,
    width: f64,
    height: f64,
    step: f64,
    h_color: ColorRgba,
    v_color: ColorRgba,
) {
    if !width.is_finite()
        || !height.is_finite()
        || !step.is_finite()
        || width <= 0.0
        || height <= 0.0
        || step <= 0.0
    {
        return;
    }
    let mut y = 0.0;
    let mut yi = 0usize;
    while y < height {
        scene.push_quad(
            SceneQuad::new(
                format!("{prefix}_h_{yi}"),
                "backdrop",
                0.0,
                y,
                width,
                1.0,
                h_color,
            )
            .with_z_layer(Z_BACKDROP),
        );
        y += step;
        yi += 1;
    }
    let mut x = 0.0;
    let mut xi = 0usize;
    while x < width {
        scene.push_quad(
            SceneQuad::new(
                format!("{prefix}_v_{xi}"),
                "backdrop",
                x,
                0.0,
                1.0,
                height,
                v_color,
            )
            .with_z_layer(Z_BACKDROP),
        );
        x += step;
        xi += 1;
    }
}

/// Optional interior frame texture overlay for biomes with textured `.v16-frame` panels
/// (Christmas wood planks, Cozy Studio pegboard dots, Sakura shoji grid, Forest woodgrain).
pub fn append_biome_frame_texture(
    scene: &mut RenderScene,
    biome_id: &str,
    frame_rect: Rect,
    z_layer: u8,
) {
    if !frame_rect.x.is_finite()
        || !frame_rect.y.is_finite()
        || !frame_rect.width.is_finite()
        || !frame_rect.height.is_finite()
    {
        return;
    }
    let inner = Rect::new(
        frame_rect.x + 2.0,
        frame_rect.y + 2.0,
        (frame_rect.width - 4.0).max(0.0),
        (frame_rect.height - 4.0).max(0.0),
    );
    if inner.width <= 0.0 || inner.height <= 0.0 {
        return;
    }
    match biome_id {
        "cozy-studio" => {
            // 12x12px repeating radial pegboard holes (3x3 rgba(0,0,0,87)) inside the panel.
            let mut y = inner.y + 6.0;
            let mut row = 0usize;
            while y + 3.0 <= inner.bottom() {
                let mut x = inner.x + 6.0;
                let mut col = 0usize;
                while x + 3.0 <= inner.right() {
                    scene.push_quad(
                        SceneQuad::new(
                            format!("ftex_studio_{row}_{col}"),
                            "decoration",
                            x,
                            y,
                            3.0,
                            3.0,
                            rgba(0, 0, 0, 87),
                        )
                        .with_z_layer(z_layer),
                    );
                    x += 12.0;
                    col += 1;
                }
                y += 12.0;
                row += 1;
            }
        }
        "christmas" => {
            let mut y = inner.y + 10.0;
            let mut idx = 0usize;
            while y < inner.bottom() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("ftex_xmas_{idx}"),
                        "decoration",
                        inner.x,
                        y,
                        inner.width,
                        2.0,
                        rgba(0, 0, 0, 15),
                    )
                    .with_z_layer(z_layer),
                );
                y += 12.0;
                idx += 1;
            }
        }
        "sakura-shrine" => {
            let mut y = inner.y + 32.0;
            let mut yi = 0usize;
            while y < inner.bottom() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("ftex_sakura_h_{yi}"),
                        "decoration",
                        inner.x,
                        y,
                        inner.width,
                        1.0,
                        rgba(255, 218, 230, 14),
                    )
                    .with_z_layer(z_layer),
                );
                y += 32.0;
                yi += 1;
            }
            let mut x = inner.x + 32.0;
            let mut xi = 0usize;
            while x < inner.right() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("ftex_sakura_v_{xi}"),
                        "decoration",
                        x,
                        inner.y,
                        1.0,
                        inner.height,
                        rgba(255, 218, 230, 14),
                    )
                    .with_z_layer(z_layer),
                );
                x += 32.0;
                xi += 1;
            }
        }
        "enchanted-forest" => {
            let mut x = inner.x + 8.0;
            let mut idx = 0usize;
            while x < inner.right() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("ftex_forest_{idx}"),
                        "decoration",
                        x,
                        inner.y,
                        2.0,
                        inner.height,
                        rgba(0, 0, 0, 20),
                    )
                    .with_z_layer(z_layer),
                );
                x += 10.0;
                idx += 1;
            }
        }
        _ => {}
    }
}

// =========================================================================
// 2. PRIMARY FRAME ORNAMENTS (Z_CHROME_ORNAMENT = 20) & MODAL ORNAMENTS (Z_MODAL_ORNAMENT = 60)
// =========================================================================

/// Appends per-biome mounted frame ornaments across the primary chrome panels at `Z_CHROME_ORNAMENT = 20`.
pub fn append_primary_frame_ornaments(
    scene: &mut RenderScene,
    biome_id: &str,
    frames: PrimaryFrameRects,
    now_ms: u64,
    reduce_motion: bool,
) {
    let t_ms = if reduce_motion { 0 } else { now_ms };
    let z = Z_CHROME_ORNAMENT;
    let top = frames.top_bar;
    let left = frames.left_rail;
    let main = frames.main_term;
    let right = frames.right_panel;

    match biome_id {
        "ancient-temple" => {
            push_torch(scene, "orn_torch_top_l", top.x - 8.0, top.y - 10.0, t_ms, z);
            push_torch(
                scene,
                "orn_torch_top_r",
                top.right() - 16.0,
                top.y - 10.0,
                t_ms,
                z,
            );
            push_torch(
                scene,
                "orn_torch_left_tr",
                left.right() - 30.0,
                left.y - 4.0,
                t_ms,
                z,
            );
            push_vine_corner(
                scene,
                "orn_vine_left_tl",
                left.x - 2.0,
                left.y - 2.0,
                false,
                z,
            );
            push_side_vine(
                scene,
                "orn_vine_left_side",
                left.x - 4.0,
                left.y + 56.0,
                false,
                z,
            );
            push_vine_corner(
                scene,
                "orn_vine_main_tl",
                main.x - 2.0,
                main.y - 2.0,
                false,
                z,
            );
            push_vine_corner(
                scene,
                "orn_vine_main_tr",
                main.right() - 42.0,
                main.y - 2.0,
                true,
                z,
            );
            if let Some(rp) = right {
                push_vine_corner(
                    scene,
                    "orn_vine_right_tr",
                    rp.right() - 42.0,
                    rp.y - 2.0,
                    true,
                    z,
                );
                push_side_vine(
                    scene,
                    "orn_vine_right_side",
                    rp.right() - 12.0,
                    rp.bottom() - 128.0,
                    true,
                    z,
                );
            }
        }
        "space" => {
            push_pcb_corner(scene, "orn_pcb_left_tl", left.x, left.y, false, z);
            push_led_bank(
                scene,
                "orn_led_main",
                main.right() - 57.0,
                main.y + 6.0,
                t_ms,
                z,
            );
            if let Some(rp) = right {
                push_led_bank(
                    scene,
                    "orn_led_right",
                    rp.right() - 57.0,
                    rp.y + 6.0,
                    t_ms,
                    z,
                );
            }
        }
        "christmas" => {
            push_pine_garland(
                scene,
                "orn_xmas_garland",
                top.x,
                top.bottom() - 9.0,
                top.width,
                t_ms,
                z,
            );
            push_snow_cap(scene, "orn_xmas_snow_left", left, z);
            push_snow_cap(scene, "orn_xmas_snow_main", main, z);
            if let Some(rp) = right {
                push_snow_cap(scene, "orn_xmas_snow_right", rp, z);
            }
        }
        "cozy-studio" => {
            push_brass_screws(scene, "orn_screw_top", top, z);
            push_keycap_charms(
                scene,
                "orn_charms_top",
                top.right() - 320.0,
                top.bottom() - 7.0,
                t_ms,
                z,
            );
            push_brass_screws(scene, "orn_screw_left", left, z);
            push_brass_screws(scene, "orn_screw_main", main, z);
            if let Some(rp) = right {
                push_brass_screws(scene, "orn_screw_right", rp, z);
            }
        }
        "deep-ocean" => {
            push_sonar_beacon(
                scene,
                "orn_sonar_top",
                top.right() - 26.0,
                top.y + 7.0,
                t_ms,
                z,
            );
            push_kelp(
                scene,
                "orn_kelp_left",
                left.x - 10.0,
                left.bottom() - 82.0,
                false,
                z,
            );
            push_coral_cluster(
                scene,
                "orn_coral_left",
                left.right() - 58.0,
                left.bottom() - 34.0,
                true,
                z,
            );
            push_sonar_beacon(
                scene,
                "orn_sonar_main",
                main.right() - 26.0,
                main.y + 7.0,
                t_ms,
                z,
            );
            push_coral_cluster(
                scene,
                "orn_coral_main",
                main.x + 10.0,
                main.bottom() - 34.0,
                false,
                z,
            );
            if let Some(rp) = right {
                push_kelp(
                    scene,
                    "orn_kelp_right",
                    rp.right() - 18.0,
                    rp.bottom() - 82.0,
                    true,
                    z,
                );
            }
        }
        "sakura-shrine" => {
            push_lantern(
                scene,
                "orn_lantern_top_l",
                top.x - 8.0,
                top.y - 4.0,
                t_ms,
                z,
            );
            push_lantern(
                scene,
                "orn_lantern_top_r",
                top.right() - 18.0,
                top.y - 4.0,
                t_ms,
                z,
            );
            push_shoji_corner(
                scene,
                "orn_shoji_left",
                left.x - 1.0,
                left.y - 1.0,
                false,
                z,
            );
            push_shoji_corner(
                scene,
                "orn_shoji_main_tl",
                main.x - 1.0,
                main.y - 1.0,
                false,
                z,
            );
            push_shoji_corner(
                scene,
                "orn_shoji_main_tr",
                main.right() - 37.0,
                main.y - 1.0,
                true,
                z,
            );
            if let Some(rp) = right {
                push_shoji_corner(
                    scene,
                    "orn_shoji_right",
                    rp.right() - 37.0,
                    rp.y - 1.0,
                    true,
                    z,
                );
            }
            push_sakura_gutter_petals(scene, frames, t_ms, z);
        }
        "cyber-arcade" => {
            push_arcade_strip(scene, "orn_arcade_top", top.x, top.y - 3.0, top.width, z);
            push_arcade_strip(
                scene,
                "orn_arcade_left",
                left.x,
                left.y - 3.0,
                left.width,
                z,
            );
            push_arcade_strip(
                scene,
                "orn_arcade_main",
                main.x,
                main.y - 3.0,
                main.width,
                z,
            );
            push_arcade_hud(
                scene,
                "orn_arcade_hud_main",
                main.right() - 62.0,
                main.y + 7.0,
                t_ms,
                z,
            );
            if let Some(rp) = right {
                push_arcade_strip(scene, "orn_arcade_right", rp.x, rp.y - 3.0, rp.width, z);
            }
        }
        "enchanted-forest" => {
            push_mushroom_cluster(
                scene,
                "orn_shroom_top_l",
                top.x + 6.0,
                top.y - 18.0,
                false,
                t_ms,
                z,
            );
            push_mushroom_cluster(
                scene,
                "orn_shroom_top_r",
                top.right() - 52.0,
                top.y - 18.0,
                true,
                t_ms,
                z,
            );
            push_mushroom_cluster(
                scene,
                "orn_shroom_left_tr",
                left.right() - 50.0,
                left.y - 18.0,
                true,
                t_ms,
                z,
            );
            push_forest_roots(
                scene,
                "orn_roots_left",
                left.x - 4.0,
                left.y + 56.0,
                false,
                z,
            );
            push_mushroom_cluster(
                scene,
                "orn_shroom_main_tl",
                main.x + 6.0,
                main.y - 18.0,
                false,
                t_ms,
                z,
            );
            if let Some(rp) = right {
                push_mushroom_cluster(
                    scene,
                    "orn_shroom_right_tr",
                    rp.right() - 52.0,
                    rp.y - 18.0,
                    true,
                    t_ms,
                    z,
                );
                push_forest_roots(
                    scene,
                    "orn_roots_right",
                    rp.right() - 14.0,
                    rp.bottom() - 122.0,
                    true,
                    z,
                );
            }
        }
        "fourth-of-july" => {
            push_bunting_banner(
                scene,
                "orn_july_bunting",
                top.x,
                top.bottom() - 9.0,
                top.width,
                t_ms,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_top_l",
                top.x - 6.0,
                top.y - 10.0,
                t_ms,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_top_r",
                top.right() - 20.0,
                top.y - 10.0,
                t_ms,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_left",
                left.right() - 32.0,
                left.y - 14.0,
                t_ms,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_main_l",
                main.x - 6.0,
                main.y - 12.0,
                t_ms,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_main_r",
                main.right() - 20.0,
                main.y - 12.0,
                t_ms,
                z,
            );
            if let Some(rp) = right {
                push_sparkler(
                    scene,
                    "orn_sparkler_right",
                    rp.right() - 20.0,
                    rp.y - 12.0,
                    t_ms,
                    z,
                );
            }
        }
        "halloween" => {
            push_jack_o_lantern(
                scene,
                "orn_pumpkin_top_l",
                top.x - 8.0,
                top.y - 10.0,
                t_ms,
                z,
            );
            push_jack_o_lantern(
                scene,
                "orn_pumpkin_top_r",
                top.right() - 22.0,
                top.y - 10.0,
                t_ms,
                z,
            );
            push_spiderweb_corner(
                scene,
                "orn_web_left_tl",
                left.x - 2.0,
                left.y - 2.0,
                false,
                z,
            );
            push_jack_o_lantern(
                scene,
                "orn_pumpkin_left",
                left.right() - 36.0,
                left.y - 12.0,
                t_ms,
                z,
            );
            push_spiderweb_corner(
                scene,
                "orn_web_main_tl",
                main.x - 2.0,
                main.y - 2.0,
                false,
                z,
            );
            push_spiderweb_corner(
                scene,
                "orn_web_main_tr",
                main.right() - 42.0,
                main.y - 2.0,
                true,
                z,
            );
            if let Some(rp) = right {
                push_spiderweb_corner(
                    scene,
                    "orn_web_right_tr",
                    rp.right() - 42.0,
                    rp.y - 2.0,
                    true,
                    z,
                );
            }
        }
        _ => {
            append_primary_frame_ornaments(scene, "ancient-temple", frames, now_ms, reduce_motion);
        }
    }
}

/// Appends per-biome overgrowth ornaments around a centered modal at `Z_MODAL_ORNAMENT = 60`
/// (`htmlPaletteOrnaments` in `prototype-16.html:6214-6288`).
pub fn append_modal_ornaments(
    scene: &mut RenderScene,
    biome_id: &str,
    modal_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
) {
    let t_ms = if reduce_motion { 0 } else { now_ms };
    let z = Z_MODAL_ORNAMENT;
    let m = modal_rect;

    match biome_id {
        "ancient-temple" => {
            push_torch(scene, "morn_torch_l", m.x - 8.0, m.y - 10.0, t_ms, z);
            push_torch(scene, "morn_torch_r", m.right() - 16.0, m.y - 10.0, t_ms, z);
            push_vine_corner(scene, "morn_vine_tl", m.x - 2.0, m.y - 2.0, false, z);
            push_vine_corner(scene, "morn_vine_tr", m.right() - 42.0, m.y - 2.0, true, z);
            push_side_vine(scene, "morn_vine_side_l", m.x - 4.0, m.y + 56.0, false, z);
            push_side_vine(
                scene,
                "morn_vine_side_r",
                m.right() - 12.0,
                m.bottom() - 128.0,
                true,
                z,
            );
        }
        "space" => {
            push_pcb_corner(scene, "morn_pcb_tl", m.x, m.y, false, z);
            push_pcb_corner(scene, "morn_pcb_tr", m.right() - 56.0, m.y, true, z);
            push_led_bank(scene, "morn_led", m.right() - 93.0, m.y - 11.0, t_ms, z);
        }
        "christmas" => {
            push_snow_cap(scene, "morn_snow", m, z);
            push_pine_garland(
                scene,
                "morn_garland",
                m.x,
                m.bottom() - 8.0,
                m.width,
                t_ms,
                z,
            );
        }
        "cozy-studio" => {
            push_brass_screws(scene, "morn_screws", m, z);
            push_keycap_charms(
                scene,
                "morn_charms",
                m.right() - 122.0,
                m.bottom() - 2.0,
                t_ms,
                z,
            );
        }
        "deep-ocean" => {
            push_kelp(
                scene,
                "morn_kelp_bl",
                m.x - 10.0,
                m.bottom() - 82.0,
                false,
                z,
            );
            push_kelp(
                scene,
                "morn_kelp_br",
                m.right() - 18.0,
                m.bottom() - 82.0,
                true,
                z,
            );
            push_coral_cluster(
                scene,
                "morn_coral_bl",
                m.x + 10.0,
                m.bottom() - 34.0,
                false,
                z,
            );
            push_sonar_beacon(scene, "morn_sonar", m.right() - 42.0, m.y - 10.0, t_ms, z);
        }
        "sakura-shrine" => {
            push_lantern(scene, "morn_lantern_l", m.x - 8.0, m.y - 4.0, t_ms, z);
            push_lantern(
                scene,
                "morn_lantern_r",
                m.right() - 18.0,
                m.y - 4.0,
                t_ms,
                z,
            );
            push_shoji_corner(scene, "morn_shoji_tl", m.x - 1.0, m.y - 1.0, false, z);
            push_shoji_corner(scene, "morn_shoji_tr", m.right() - 37.0, m.y - 1.0, true, z);
            for (i, (xp, del)) in [(0.16, 0u64), (0.48, 1100), (0.78, 2000)]
                .iter()
                .enumerate()
            {
                let p = linear_phase(t_ms, 3_400, *del);
                let px = m.x + m.width * xp;
                let py = m.y + p * (m.height * 0.6);
                scene.push_quad(
                    SceneQuad::new(
                        format!("morn_petal_{i}"),
                        "ornament",
                        px,
                        py,
                        6.0,
                        4.0,
                        rgba(0xf9, 0xa8, 0xd4, 210),
                    )
                    .with_z_layer(z),
                );
            }
        }
        "cyber-arcade" => {
            push_arcade_strip(scene, "morn_arcade_top", m.x, m.y - 3.0, m.width, z);
            push_arcade_strip(scene, "morn_arcade_bot", m.x, m.bottom() - 3.0, m.width, z);
            push_arcade_hud(
                scene,
                "morn_arcade_hud",
                m.right() - 88.0,
                m.y - 13.0,
                t_ms,
                z,
            );
        }
        "enchanted-forest" => {
            push_mushroom_cluster(
                scene,
                "morn_shroom_tl",
                m.x + 6.0,
                m.y - 18.0,
                false,
                t_ms,
                z,
            );
            push_mushroom_cluster(
                scene,
                "morn_shroom_tr",
                m.right() - 52.0,
                m.y - 18.0,
                true,
                t_ms,
                z,
            );
            push_forest_roots(scene, "morn_roots_l", m.x - 4.0, m.y + 56.0, false, z);
            push_forest_roots(
                scene,
                "morn_roots_r",
                m.right() - 14.0,
                m.bottom() - 122.0,
                true,
                z,
            );
        }
        "fourth-of-july" => {
            push_bunting_banner(
                scene,
                "morn_bunting",
                m.x,
                m.bottom() - 8.0,
                m.width,
                t_ms,
                z,
            );
            push_sparkler(scene, "morn_sparkler_l", m.x - 6.0, m.y - 10.0, t_ms, z);
            push_sparkler(
                scene,
                "morn_sparkler_r",
                m.right() - 20.0,
                m.y - 10.0,
                t_ms,
                z,
            );
        }
        "halloween" => {
            push_jack_o_lantern(scene, "morn_pumpkin_l", m.x - 8.0, m.y - 10.0, t_ms, z);
            push_jack_o_lantern(
                scene,
                "morn_pumpkin_r",
                m.right() - 22.0,
                m.y - 10.0,
                t_ms,
                z,
            );
            push_spiderweb_corner(scene, "morn_web_tl", m.x - 2.0, m.y - 2.0, false, z);
            push_spiderweb_corner(scene, "morn_web_tr", m.right() - 42.0, m.y - 2.0, true, z);
        }
        _ => {
            append_modal_ornaments(scene, "ancient-temple", modal_rect, now_ms, reduce_motion);
        }
    }
}

// ---- Individual Ornament Emitters ----

fn push_torch(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    let pulse_p = step_phase(t_ms, 450, 0, 3);
    let glow_scale = 0.92 + 0.16 * pulse_p;
    let alpha_scale = 0.72 + 0.28 * pulse_p;
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + 12.0,
        y + 16.0,
        26.0 * glow_scale,
        [
            rgba(255, 166, 43, (140.0 * alpha_scale) as u8),
            rgba(255, 115, 0, (46.0 * alpha_scale) as u8),
            rgba(255, 115, 0, 0),
        ],
        z,
    ));
    let pixels = if flame_is_b(t_ms, 360) {
        torch_b_sprite()
    } else {
        torch_a_sprite()
    };
    scene.push_sprite(
        SceneSprite::new(id, Rect::new(x, y, 24.0, 40.0), 12, 20, Arc::clone(pixels))
            .with_z_layer(z),
    );
}

fn push_vine_corner(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 44.0, 44.0),
            24,
            24,
            Arc::clone(vine_corner_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

fn push_side_vine(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 16.0, 96.0),
            8,
            48,
            Arc::clone(side_vine_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

/// Appends Space biome corner PCB traces inside the top bar behind interactive controls.
pub fn append_space_top_bar_pcb_corners(scene: &mut RenderScene, top: Rect, z: u8) {
    push_pcb_corner(scene, "orn_pcb_top_l", top.x, top.y, false, z);
    push_pcb_corner(scene, "orn_pcb_top_r", top.right() - 56.0, top.y, true, z);
}

/// Appends the Space biome `49x14px` 4-LED bank (`#060b14` box, `#1e3a5f` border, 4 colored LEDs).
pub fn append_space_led_bank(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let t_ms = if reduce_motion { 0 } else { now_ms };
    push_led_bank(scene, id, x, y, t_ms, z);
}

fn push_pcb_corner(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 56.0, 32.0),
            28,
            16,
            Arc::clone(pcb_corner_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

fn push_led_bank(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    scene.push_quad(
        SceneQuad::new(id, "ornament", x, y, 49.0, 14.0, rgb(0x06, 0x0b, 0x14))
            .with_border(rgb(0x1e, 0x3a, 0x5f), 1.0)
            .with_z_layer(z),
    );
    let leds: [(ColorRgba, u64, u64); 4] = [
        (rgb(0xef, 0x44, 0x44), 1_400, 0),
        (rgb(0x22, 0xd3, 0xee), 900, 200),
        (rgb(0xf5, 0x9e, 0x0b), 1_800, 500),
        (rgb(0x4a, 0xde, 0x80), 1_200, 700),
    ];
    let led_z = z.saturating_add(1);
    for (i, (col, period, del)) in leds.iter().enumerate() {
        let on = step_phase(t_ms, *period, *del, 2) < 0.5;
        let alpha = if on { 255 } else { 64 };
        let lx = x + 6.0 + (i as f64) * 11.0;
        let ly = y + 4.0;
        if on {
            scene.push_glow(SceneGlow::new(
                format!("{id}_lg_{i}"),
                lx + 3.0,
                ly + 3.0,
                7.0,
                [
                    rgba(col.r, col.g, col.b, 140),
                    rgba(col.r, col.g, col.b, 40),
                    rgba(col.r, col.g, col.b, 0),
                ],
                led_z,
            ));
        }
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_l_{i}"),
                "ornament",
                lx,
                ly,
                6.0,
                6.0,
                rgba(col.r, col.g, col.b, alpha),
            )
            .with_z_layer(led_z),
        );
    }
}

fn push_snow_cap(scene: &mut RenderScene, id: &str, rect: Rect, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(rect.x - 2.0, rect.y - 4.0, rect.width + 4.0, 14.0),
            120,
            12,
            Arc::clone(snow_cap_sprite()),
        )
        .with_z_layer(z),
    );
}

fn push_pine_garland(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    width: f64,
    t_ms: u64,
    z: u8,
) {
    let bulb_colors = [
        rgb(0xf8, 0x71, 0x71),
        rgb(0xfb, 0xbf, 0x24),
        rgb(0x4a, 0xde, 0x80),
        rgb(0x60, 0xa5, 0xfa),
        rgb(0xf4, 0x72, 0xb6),
    ];
    let swag_w: f64 = 64.0;
    let count = ((width / 136.0).round() as usize).clamp(1, 10);
    let step = width / (count as f64);
    let draw_w = swag_w.min(step);
    let swag = pine_garland_swag_sprite();
    let bulb_z = z.saturating_add(1);
    for i in 0..count {
        let sx = x + (i as f64) * step + (step - draw_w) * 0.5;
        scene.push_sprite(
            SceneSprite::new(
                format!("{id}_sw_{i}"),
                Rect::new(sx, y, draw_w, 24.0),
                32,
                12,
                Arc::clone(swag),
            )
            .with_z_layer(z),
        );
        let c1 = bulb_colors[i % bulb_colors.len()];
        let c2 = bulb_colors[(i + 2) % bulb_colors.len()];
        let b1_on = step_phase(t_ms, 1_300, (i as u64) * 270, 2) < 0.5;
        let b2_on = step_phase(t_ms, 1_300, ((i + 3) as u64) * 310, 2) < 0.5;
        let a1 = if b1_on { 255 } else { 110 };
        let a2 = if b2_on { 255 } else { 110 };
        let b1x = sx + draw_w * 0.22;
        let b1y = y + 11.0;
        if b1_on {
            scene.push_glow(SceneGlow::new(
                format!("{id}_b1g_{i}"),
                b1x + 3.0,
                b1y + 3.0,
                10.0,
                [
                    rgba(c1.r, c1.g, c1.b, 92),
                    rgba(c1.r, c1.g, c1.b, 28),
                    rgba(c1.r, c1.g, c1.b, 0),
                ],
                bulb_z,
            ));
        }
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_b1_{i}"),
                "ornament",
                b1x,
                b1y,
                6.0,
                6.0,
                rgba(c1.r, c1.g, c1.b, a1),
            )
            .with_z_layer(bulb_z),
        );
        let b2x = sx + draw_w * 0.66;
        let b2y = y + 13.0;
        if b2x + 6.0 <= x + width {
            if b2_on {
                scene.push_glow(SceneGlow::new(
                    format!("{id}_b2g_{i}"),
                    b2x + 3.0,
                    b2y + 3.0,
                    10.0,
                    [
                        rgba(c2.r, c2.g, c2.b, 92),
                        rgba(c2.r, c2.g, c2.b, 28),
                        rgba(c2.r, c2.g, c2.b, 0),
                    ],
                    bulb_z,
                ));
            }
            scene.push_quad(
                SceneQuad::new(
                    format!("{id}_b2_{i}"),
                    "ornament",
                    b2x,
                    b2y,
                    6.0,
                    6.0,
                    rgba(c2.r, c2.g, c2.b, a2),
                )
                .with_z_layer(bulb_z),
            );
        }
    }
}

fn push_brass_screws(scene: &mut RenderScene, id: &str, rect: Rect, z: u8) {
    let corners = [
        ("tl", rect.x + 4.0, rect.y + 4.0),
        ("tr", rect.right() - 12.0, rect.y + 4.0),
        ("bl", rect.x + 4.0, rect.bottom() - 12.0),
        ("br", rect.right() - 12.0, rect.bottom() - 12.0),
    ];
    let screw = brass_screw_sprite();
    for (suffix, sx, sy) in corners {
        scene.push_sprite(
            SceneSprite::new(
                format!("{id}_{suffix}"),
                Rect::new(sx, sy, 8.0, 8.0),
                8,
                8,
                Arc::clone(screw),
            )
            .with_z_layer(z),
        );
    }
}

fn push_keycap_charms(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    let charms: [(Option<&str>, ColorRgba, ColorRgba, u64); 4] = [
        (None, rgb(0xf5, 0x9e, 0x0b), rgb(0x1c, 0x19, 0x17), 0),
        (Some("O"), rgb(0xfe, 0xf3, 0xc7), rgb(0x29, 0x25, 0x24), 400),
        (Some("w"), rgb(0xfd, 0xba, 0x74), rgb(0x29, 0x25, 0x24), 800),
        (
            Some("O"),
            rgb(0xfe, 0xf3, 0xc7),
            rgb(0x29, 0x25, 0x24),
            1200,
        ),
    ];
    for (i, (label, bg, fg, del)) in charms.iter().enumerate() {
        let sway = (linear_phase(t_ms, 3_200, *del) * TAU).sin() * 1.5;
        let cx = x + (i as f64) * 26.0 + sway;
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_pin_{i}"),
                "ornament",
                cx + 8.0,
                y,
                2.0,
                6.0,
                rgb(0xd9, 0xa0, 0x5b),
            )
            .with_z_layer(z),
        );
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_cap_{i}"),
                "ornament",
                cx,
                y + 6.0,
                18.0,
                18.0,
                *bg,
            )
            .with_border(rgb(0x29, 0x25, 0x24), 2.0)
            .with_shadow(2.0, 2.0, 115)
            .with_z_layer(z),
        );
        if let Some(ch) = label {
            scene.push_text(
                SceneText::new(
                    format!("{id}_txt_{i}"),
                    Rect::new(cx, y + 6.0, 18.0, 18.0),
                    *ch,
                    10.0,
                    true,
                    *fg,
                    TextAlign::Center,
                )
                .with_z_layer(z),
            );
        } else {
            scene.push_sprite(px_icon_sprite(
                &format!("{id}_cmd_{i}"),
                PxIcon::Cmd,
                cx + 4.0,
                y + 10.0,
                10.0,
                Some(*fg),
                z,
            ));
        }
    }
}

fn push_kelp(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 28.0, 84.0),
            16,
            48,
            Arc::clone(kelp_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

fn push_coral_cluster(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 48.0, 36.0),
            24,
            18,
            Arc::clone(coral_cluster_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

fn push_sonar_beacon(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    let p = step_phase(t_ms, 2_000, 0, 6);
    let ring_size = 8.0 + p * 14.0;
    let ring_alpha = ((1.0 - p) * 230.0) as u8;
    let cx = x + 8.0;
    let cy = y + 8.0;
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        cx,
        cy,
        10.0,
        [
            rgba(0x2d, 0xd4, 0xbf, 150),
            rgba(0x2d, 0xd4, 0xbf, 50),
            rgba(0x2d, 0xd4, 0xbf, 0),
        ],
        z,
    ));
    if ring_alpha > 10 {
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_ring"),
                "ornament",
                cx - ring_size * 0.5,
                cy - ring_size * 0.5,
                ring_size,
                ring_size,
                rgba(0, 0, 0, 0),
            )
            .with_border(rgba(0x2d, 0xd4, 0xbf, ring_alpha), 2.0)
            .with_z_layer(z),
        );
    }
    scene.push_quad(
        SceneQuad::new(
            format!("{id}_core"),
            "ornament",
            cx - 3.0,
            cy - 3.0,
            6.0,
            6.0,
            rgb(0x2d, 0xd4, 0xbf),
        )
        .with_z_layer(z),
    );
}

fn push_lantern(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    let sway = (linear_phase(t_ms, 3_400, 0) * TAU).sin() * 2.0;
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + 13.0 + sway,
        y + 24.0,
        23.0,
        [
            rgba(251, 113, 133, 128),
            rgba(225, 29, 72, 36),
            rgba(225, 29, 72, 0),
        ],
        z,
    ));
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x + sway, y, 26.0, 42.0),
            14,
            22,
            Arc::clone(lantern_sprite()),
        )
        .with_z_layer(z),
    );
}

fn push_sakura_gutter_petals(scene: &mut RenderScene, frames: PrimaryFrameRects, t_ms: u64, z: u8) {
    let top = frames.top_bar;
    let left = frames.left_rail;
    let main = frames.main_term;
    let p0 = (linear_phase(t_ms, 5_600, 0) * TAU).sin() * 2.5;
    let p1 = (linear_phase(t_ms, 6_400, 1_100) * TAU).sin() * 2.5;
    let p2 = (linear_phase(t_ms, 5_200, 2_300) * TAU).sin() * 2.0;

    let mut spots = vec![
        // Top-left gutter between top bar and left rail (matches 10-biome-sakura-shrine.png)
        (left.x + 56.0 + p0, top.bottom() + 2.0),
        // Inter-panel gutter between left rail and center terminal
        (left.right() + 2.0, left.y + 168.0 + p1 * 4.0),
        // Outer left margin gutter
        ((left.x - 9.0).max(2.0), left.y + 320.0 + p2 * 4.0),
    ];
    if let Some(rp) = frames.right_panel {
        spots.push((main.right() + 2.0, rp.y + 210.0 + p0 * 4.0));
        spots.push((rp.x + 72.0 + p2, top.bottom() + 2.0));
    }

    for (i, (px, py)) in spots.into_iter().enumerate() {
        scene.push_quad(
            SceneQuad::new(
                format!("orn_sakura_petal_sh_{i}"),
                "ornament",
                px + 2.0,
                py + 2.0,
                6.0,
                4.0,
                rgba(0xfb, 0xcf, 0xe8, 160),
            )
            .with_z_layer(z),
        );
        scene.push_quad(
            SceneQuad::new(
                format!("orn_sakura_petal_{i}"),
                "ornament",
                px,
                py,
                6.0,
                4.0,
                rgba(0xf9, 0xa8, 0xd4, 224),
            )
            .with_z_layer(z),
        );
    }
}

fn push_shoji_corner(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 38.0, 38.0),
            20,
            20,
            Arc::clone(shoji_corner_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

fn push_arcade_strip(scene: &mut RenderScene, id: &str, x: f64, y: f64, width: f64, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, width, 6.0),
            120,
            6,
            Arc::clone(arcade_strip_sprite()),
        )
        .with_z_layer(z),
    );
}

fn push_arcade_hud(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    scene.push_quad(
        SceneQuad::new(id, "ornament", x, y, 52.0, 18.0, rgb(0x08, 0x04, 0x10))
            .with_border(rgb(0xe8, 0x79, 0xf9), 1.0)
            .with_z_layer(z),
    );
    scene.push_sprite(
        SceneSprite::new(
            format!("{id}_heart"),
            Rect::new(x + 6.0, y + 3.0, 14.0, 12.0),
            9,
            8,
            Arc::clone(arcade_heart_sprite()),
        )
        .with_z_layer(z),
    );
    scene.push_sprite(
        SceneSprite::new(
            format!("{id}_coin"),
            Rect::new(x + 25.0, y + 3.0, 12.0, 12.0),
            8,
            8,
            Arc::clone(arcade_coin_sprite()),
        )
        .with_z_layer(z),
    );
    let led_on = step_phase(t_ms, 1_200, 0, 2) < 0.5;
    scene.push_quad(
        SceneQuad::new(
            format!("{id}_led"),
            "ornament",
            x + 42.0,
            y + 6.0,
            6.0,
            6.0,
            rgba(0x4a, 0xde, 0x80, if led_on { 255 } else { 80 }),
        )
        .with_z_layer(z),
    );
}

fn push_mushroom_cluster(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    flip_x: bool,
    t_ms: u64,
    z: u8,
) {
    let pulse = 0.78 + 0.22 * ((linear_phase(t_ms, 1_800, 0) * TAU).sin() * 0.5 + 0.5);
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + 22.0,
        y + 14.0,
        24.0,
        [
            rgba(163, 230, 53, (107.0 * pulse) as u8),
            rgba(192, 132, 252, (41.0 * pulse) as u8),
            rgba(192, 132, 252, 0),
        ],
        z,
    ));
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 44.0, 36.0),
            24,
            20,
            Arc::clone(mushroom_cluster_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

fn push_forest_roots(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 18.0, 90.0),
            10,
            48,
            Arc::clone(forest_roots_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

fn push_bunting_banner(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    width: f64,
    t_ms: u64,
    z: u8,
) {
    let swag_w: f64 = 64.0;
    let count = ((width / 136.0).round() as usize).clamp(1, 10);
    let step = width / (count as f64);
    let draw_w = swag_w.min(step);
    let swag = bunting_swag_sprite();
    for i in 0..count {
        let sx = x + (i as f64) * step + (step - draw_w) * 0.5;
        scene.push_sprite(
            SceneSprite::new(
                format!("{id}_sw_{i}"),
                Rect::new(sx, y, draw_w, 24.0),
                32,
                12,
                Arc::clone(swag),
            )
            .with_z_layer(z),
        );
        let on = step_phase(t_ms, 1_200, (i as u64) * 230, 2) < 0.5;
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_star_{i}"),
                "ornament",
                sx + draw_w * 0.5 - 3.0,
                y + 17.0,
                6.0,
                6.0,
                rgba(0xfb, 0xbf, 0x24, if on { 255 } else { 110 }),
            )
            .with_z_layer(z.saturating_add(1)),
        );
    }
}

fn push_sparkler(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    let pulse = 0.78 + 0.22 * step_phase(t_ms, 380, 0, 3);
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + 13.0,
        y + 12.0,
        22.0,
        [
            rgba(251, 191, 36, (133.0 * pulse) as u8),
            rgba(244, 63, 94, (46.0 * pulse) as u8),
            rgba(244, 63, 94, 0),
        ],
        z,
    ));
    let pixels = if flame_is_b(t_ms, 360) {
        sparkler_b_sprite()
    } else {
        sparkler_a_sprite()
    };
    scene.push_sprite(
        SceneSprite::new(id, Rect::new(x, y, 26.0, 38.0), 14, 20, Arc::clone(pixels))
            .with_z_layer(z),
    );
}

fn push_jack_o_lantern(scene: &mut RenderScene, id: &str, x: f64, y: f64, t_ms: u64, z: u8) {
    let pulse = 0.75 + 0.25 * step_phase(t_ms, 520, 0, 3);
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + 15.0,
        y + 16.0,
        23.0,
        [
            rgba(251, 146, 60, (140.0 * pulse) as u8),
            rgba(234, 88, 12, (46.0 * pulse) as u8),
            rgba(234, 88, 12, 0),
        ],
        z,
    ));
    let pixels = if flame_is_b(t_ms, 360) {
        jack_o_lantern_b_sprite()
    } else {
        jack_o_lantern_a_sprite()
    };
    scene.push_sprite(
        SceneSprite::new(id, Rect::new(x, y, 30.0, 30.0), 16, 16, Arc::clone(pixels))
            .with_z_layer(z),
    );
}

fn push_spiderweb_corner(scene: &mut RenderScene, id: &str, x: f64, y: f64, flip_x: bool, z: u8) {
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(x, y, 44.0, 44.0),
            24,
            24,
            Arc::clone(spiderweb_corner_sprite()),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

// =========================================================================
// 3. HABITAT ROOM DIORAMAS (All 10 Biomes — prototype-16.html:6293-6789)
// =========================================================================

/// Renders the full biome-specific pixel diorama inside the `268x92` habitat stage
/// (smooth sky bands, `130x10 -> Wx20` pixel floor, and animated `16x20 -> 32x40` left/right props).
pub fn append_habitat_room_scene(
    scene: &mut RenderScene,
    biome_id: &str,
    stage_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
) {
    let t_ms = if reduce_motion { 0 } else { now_ms };
    let z = Z_PANEL;
    let alt_frame = flame_is_b(t_ms, 360);

    let (sky_top, sky_mid, sky_bot) = habitat_sky_stops(biome_id);
    let sky_h = (stage_rect.height - 20.0).max(1.0);
    let bands = 12usize;
    let band_h = sky_h / (bands as f64);
    for i in 0..bands {
        let frac = (i as f64) / ((bands - 1) as f64);
        let col = if frac < 0.65 {
            lerp_color(sky_top, sky_mid, frac / 0.65)
        } else {
            lerp_color(sky_mid, sky_bot, (frac - 0.65) / 0.35)
        };
        scene.push_quad(
            SceneQuad::new(
                format!("hab_sky_{i}"),
                "decoration",
                stage_rect.x,
                stage_rect.y + (i as f64) * band_h,
                stage_rect.width,
                band_h + 1.0,
                col,
            )
            .with_z_layer(z),
        );
    }

    // 130x10 pixel-art ground scaled cleanly to (stage_rect.width x 20).
    let ground = habitat_ground_sprite(biome_id);
    scene.push_sprite(
        SceneSprite::new(
            "hab_ground",
            Rect::new(
                stage_rect.x,
                stage_rect.bottom() - 20.0,
                stage_rect.width,
                20.0,
            ),
            130,
            10,
            ground,
        )
        .with_z_layer(z),
    );

    // Left & right 32x40 pixel-art props (`left: 8, bottom: 16` and `right: 8, bottom: 16`).
    let prop_y = stage_rect.bottom() - 56.0;
    let left_x = stage_rect.x + 8.0;
    let right_x = stage_rect.right() - 40.0;
    let (left_px, right_px) = habitat_prop_sprites(biome_id, alt_frame);

    scene.push_sprite(
        SceneSprite::new(
            "hab_prop_left",
            Rect::new(left_x, prop_y, 32.0, 40.0),
            16,
            20,
            left_px,
        )
        .with_z_layer(z),
    );
    scene.push_sprite(
        SceneSprite::new(
            "hab_prop_right",
            Rect::new(right_x, prop_y, 32.0, 40.0),
            16,
            20,
            right_px,
        )
        .with_z_layer(z),
    );
}

fn habitat_sky_stops(biome_id: &str) -> (ColorRgba, ColorRgba, ColorRgba) {
    match biome_id {
        "space" => (
            rgb(0x06, 0x0a, 0x14),
            rgb(0x0b, 0x13, 0x26),
            rgb(0x11, 0x1d, 0x36),
        ),
        "christmas" => (
            rgb(0x0d, 0x16, 0x24),
            rgb(0x15, 0x22, 0x36),
            rgb(0x1d, 0x2d, 0x44),
        ),
        "cozy-studio" => (
            rgb(0x1b, 0x15, 0x12),
            rgb(0x26, 0x1d, 0x17),
            rgb(0x31, 0x25, 0x1d),
        ),
        "deep-ocean" => (
            rgb(0x05, 0x16, 0x22),
            rgb(0x08, 0x23, 0x34),
            rgb(0x0c, 0x31, 0x47),
        ),
        "sakura-shrine" => (
            rgb(0x1b, 0x11, 0x1c),
            rgb(0x29, 0x18, 0x29),
            rgb(0x37, 0x20, 0x34),
        ),
        "cyber-arcade" => (
            rgb(0x0b, 0x06, 0x18),
            rgb(0x15, 0x0a, 0x2c),
            rgb(0x20, 0x0e, 0x40),
        ),
        "enchanted-forest" => (
            rgb(0x0b, 0x16, 0x10),
            rgb(0x12, 0x24, 0x19),
            rgb(0x19, 0x31, 0x22),
        ),
        "fourth-of-july" => (
            rgb(0x07, 0x0b, 0x1a),
            rgb(0x0f, 0x17, 0x34),
            rgb(0x19, 0x25, 0x4d),
        ),
        "halloween" => (
            rgb(0x0c, 0x07, 0x14),
            rgb(0x17, 0x0e, 0x26),
            rgb(0x23, 0x14, 0x38),
        ),
        _ => (
            rgb(0x17, 0x11, 0x0d),
            rgb(0x24, 0x19, 0x11),
            rgb(0x2f, 0x20, 0x14),
        ),
    }
}

// =========================================================================
// 4. HELPER HALLWAY & BUDDY DRESSING ROOM (prototype-16.html:6791-6843)
// =========================================================================

struct RoomPalette {
    bg: ColorRgba,
    floor: ColorRgba,
    hi: ColorRgba,
    acc: ColorRgba,
    sub: ColorRgba,
}

fn room_palette(biome_id: &str) -> RoomPalette {
    match biome_id {
        "space" => RoomPalette {
            bg: rgb(0x09, 0x0e, 0x1c),
            floor: rgb(0x1e, 0x29, 0x3b),
            hi: rgb(0x33, 0x41, 0x55),
            acc: rgb(0x38, 0xbd, 0xf8),
            sub: rgb(0xa8, 0x55, 0xf7),
        },
        "christmas" => RoomPalette {
            bg: rgb(0x0c, 0x16, 0x22),
            floor: rgb(0x3b, 0x24, 0x16),
            hi: rgb(0x5c, 0x38, 0x22),
            acc: rgb(0xef, 0x44, 0x44),
            sub: rgb(0xe0, 0xf2, 0xfe),
        },
        "cozy-studio" => RoomPalette {
            bg: rgb(0x1a, 0x16, 0x14),
            floor: rgb(0x3f, 0x32, 0x28),
            hi: rgb(0x61, 0x4d, 0x3d),
            acc: rgb(0xf5, 0x9e, 0x0b),
            sub: rgb(0xfd, 0xe6, 0x8a),
        },
        "deep-ocean" => RoomPalette {
            bg: rgb(0x06, 0x18, 0x26),
            floor: rgb(0x0c, 0x3b, 0x52),
            hi: rgb(0x15, 0x5e, 0x75),
            acc: rgb(0x22, 0xd3, 0xee),
            sub: rgb(0x67, 0xe8, 0xf9),
        },
        "sakura-shrine" => RoomPalette {
            bg: rgb(0x1b, 0x11, 0x18),
            floor: rgb(0x3d, 0x24, 0x31),
            hi: rgb(0x5e, 0x38, 0x4b),
            acc: rgb(0xf4, 0x72, 0xb6),
            sub: rgb(0xfb, 0xcf, 0xe8),
        },
        "cyber-arcade" => RoomPalette {
            bg: rgb(0x11, 0x08, 0x1c),
            floor: rgb(0x27, 0x12, 0x42),
            hi: rgb(0x4c, 0x1d, 0x95),
            acc: rgb(0xe8, 0x79, 0xf9),
            sub: rgb(0x22, 0xd3, 0xee),
        },
        "enchanted-forest" => RoomPalette {
            bg: rgb(0x0b, 0x18, 0x12),
            floor: rgb(0x1e, 0x3a, 0x28),
            hi: rgb(0x2f, 0x57, 0x3d),
            acc: rgb(0x4a, 0xde, 0x80),
            sub: rgb(0xc0, 0x84, 0xfc),
        },
        "fourth-of-july" => RoomPalette {
            bg: rgb(0x0b, 0x11, 0x24),
            floor: rgb(0x28, 0x1e, 0x1a),
            hi: rgb(0x45, 0x34, 0x2c),
            acc: rgb(0xf4, 0x3f, 0x5e),
            sub: rgb(0xfb, 0xbf, 0x24),
        },
        "halloween" => RoomPalette {
            bg: rgb(0x12, 0x0c, 0x1a),
            floor: rgb(0x26, 0x1a, 0x36),
            hi: rgb(0x3d, 0x29, 0x57),
            acc: rgb(0xfb, 0x92, 0x3c),
            sub: rgb(0xa3, 0xe6, 0x35),
        },
        _ => RoomPalette {
            bg: rgb(0x16, 0x11, 0x0d),
            floor: rgb(0x38, 0x2a, 0x1e),
            hi: rgb(0x5a, 0x44, 0x31),
            acc: rgb(0xf5, 0x9e, 0x0b),
            sub: rgb(0x4a, 0xde, 0x80),
        },
    }
}

/// Renders the Master OwO Helper Hallway (`18-modal-helper-hallway.png`: pillars, glowing wall
/// sconces, architectural center doorway, baseboard, and accented stone floor) inside `hallway_rect`.
pub fn append_helper_hallway_scene(
    scene: &mut RenderScene,
    biome_id: &str,
    hallway_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
) {
    let t_ms = if reduce_motion { 0 } else { now_ms };
    let p = room_palette(biome_id);
    let bg_pixels = helper_hallway_sprite(biome_id);

    let z = crate::render_target::Z_MODAL;
    scene.push_sprite(
        SceneSprite::new("helper_hallway_bg", hallway_rect, 300, 44, bg_pixels).with_z_layer(z),
    );

    // Soft sconce glow halos above the hallway backdrop sprite (`z + 1`).
    let glow_z = z.saturating_add(1);
    let pulse = 0.85 + 0.15 * step_phase(t_ms, 600, 0, 3);
    for (i, cx) in [39.5f64, 111.5, 211.5, 283.5].iter().enumerate() {
        let gx = hallway_rect.x + (*cx / 300.0) * hallway_rect.width;
        let gy = hallway_rect.y + (11.0 / 44.0) * hallway_rect.height;
        scene.push_glow(SceneGlow::new(
            format!("helper_sconce_glow_{i}"),
            gx,
            gy,
            18.0,
            [
                rgba(p.acc.r, p.acc.g, p.acc.b, (115.0 * pulse) as u8),
                rgba(p.acc.r, p.acc.g, p.acc.b, (42.0 * pulse) as u8),
                rgba(p.acc.r, p.acc.g, p.acc.b, 0),
            ],
            glow_z,
        ));
    }
}

/// Renders the Buddy Customizer Dressing Room stage (`23-modal-buddy-picker.png`: spotlight beam,
/// wardrobe mirror, coat stand, pedestal, and floor) inside `room_rect`.
pub fn append_dressing_room_scene(
    scene: &mut RenderScene,
    biome_id: &str,
    room_rect: Rect,
    z_layer: u8,
) {
    let pixels = dressing_room_sprite(biome_id);
    scene.push_sprite(
        SceneSprite::new("buddy_dressing_room", room_rect, 220, 40, pixels).with_z_layer(z_layer),
    );
}

fn helper_hallway_sprite(biome_id: &str) -> Arc<Vec<u8>> {
    static HALLWAYS: OnceLock<[Arc<Vec<u8>>; 10]> = OnceLock::new();
    let table = HALLWAYS.get_or_init(|| {
        std::array::from_fn(|i| {
            let p = room_palette(ALL_BIOME_IDS[i]);
            let mut c = PixelCanvas::new(300, 44);
            c.rect(0, 0, 300, 44, p.bg);
            c.rect(0, 34, 300, 10, p.floor);
            c.rect(0, 34, 300, 1, p.hi);
            c.rect(20, 37, 260, 3, rgba(p.acc.r, p.acc.g, p.acc.b, 71));
            for cx in [26, 98, 198, 270] {
                c.rect(cx, 0, 8, 34, p.floor);
                c.rect(cx + 1, 0, 2, 34, p.hi);
                c.rect(cx + 12, 10, 3, 5, p.acc);
                c.rect(cx + 12, 8, 3, 2, p.sub);
            }
            c.rect(132, 6, 36, 28, rgba(0, 0, 0, 107));
            c.rect(132, 6, 36, 2, p.hi);
            c.rect(132, 6, 2, 28, p.hi);
            c.rect(166, 6, 2, 28, p.hi);
            c.into_arc()
        })
    });
    Arc::clone(&table[biome_slot_index(biome_id)])
}

fn dressing_room_sprite(biome_id: &str) -> Arc<Vec<u8>> {
    static DRESSING: OnceLock<[Arc<Vec<u8>>; 10]> = OnceLock::new();
    let table = DRESSING.get_or_init(|| {
        std::array::from_fn(|i| {
            let p = room_palette(ALL_BIOME_IDS[i]);
            let mut c = PixelCanvas::new(220, 40);
            c.rect(0, 0, 220, 40, p.bg);
            for row in 0..32i32 {
                let frac = f64::from(row) / 32.0;
                let left = (94.0 - 18.0 * frac).round() as i32;
                let right = (126.0 + 18.0 * frac).round() as i32;
                c.rect(
                    left,
                    row,
                    right - left,
                    1,
                    rgba(p.acc.r, p.acc.g, p.acc.b, 36),
                );
            }
            c.rect(18, 6, 22, 24, p.floor);
            c.rect(20, 8, 18, 20, rgba(p.sub.r, p.sub.g, p.sub.b, 56));
            c.rect(22, 10, 4, 2, rgba(255, 255, 255, 115));
            c.rect(178, 8, 24, 2, p.hi);
            c.rect(182, 10, 2, 20, p.floor);
            c.rect(196, 10, 2, 20, p.floor);
            c.rect(186, 12, 6, 4, rgba(p.acc.r, p.acc.g, p.acc.b, 178));
            c.rect(0, 30, 220, 10, p.floor);
            c.rect(0, 30, 220, 1, p.hi);
            c.rect(82, 27, 56, 5, p.hi);
            c.rect(86, 25, 48, 2, p.acc);
            c.into_arc()
        })
    });
    Arc::clone(&table[biome_slot_index(biome_id)])
}

// =========================================================================
// 5. CACHED PIXEL-ART SPRITES (`OnceLock` — Zero Per-Frame Allocations)
// =========================================================================

fn studio_pegboard_tile() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(128, 128);
        let dot = rgba(255, 236, 209, 23);
        let mut y = 7i32;
        while y < 128 {
            let mut x = 7i32;
            while x < 128 {
                c.rect(x, y, 3, 3, dot);
                x += 16;
            }
            y += 16;
        }
        c.into_arc()
    })
}

fn halloween_bat_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(12, 6);
        c.rect(0, 1, 3, 2, rgb(0x3b, 0x07, 0x64));
        c.rect(2, 2, 2, 2, rgb(0x58, 0x1c, 0x87));
        c.rect(4, 1, 4, 4, rgb(0x1e, 0x1b, 0x4b));
        c.rect(5, 2, 1, 1, rgb(0xfb, 0x92, 0x3c));
        c.rect(7, 2, 1, 1, rgb(0xfb, 0x92, 0x3c));
        c.rect(8, 2, 2, 2, rgb(0x58, 0x1c, 0x87));
        c.rect(9, 1, 3, 2, rgb(0x3b, 0x07, 0x64));
        c.into_arc()
    })
}

fn torch_a_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(12, 20);
        c.rect(5, 1, 2, 2, rgb(0xff, 0xf7, 0xc2));
        c.rect(4, 3, 4, 2, rgb(0xff, 0xd1, 0x66));
        c.rect(3, 5, 6, 3, rgb(0xff, 0x8c, 0x42));
        c.rect(4, 5, 4, 2, rgb(0xff, 0xf3, 0xb0));
        c.rect(4, 8, 4, 1, rgb(0xe8, 0x5d, 0x04));
        draw_torch_sconce(&mut c);
        c.into_arc()
    })
}

fn torch_b_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(12, 20);
        c.rect(6, 0, 2, 2, rgb(0xff, 0xf7, 0xc2));
        c.rect(4, 2, 4, 3, rgb(0xff, 0xd1, 0x66));
        c.rect(3, 4, 6, 4, rgb(0xff, 0x7b, 0x29));
        c.rect(5, 5, 3, 2, rgb(0xff, 0xf3, 0xb0));
        c.rect(4, 8, 4, 1, rgb(0xdc, 0x2f, 0x02));
        draw_torch_sconce(&mut c);
        c.into_arc()
    })
}

fn draw_torch_sconce(c: &mut PixelCanvas) {
    c.rect(3, 9, 6, 2, rgb(0x52, 0x52, 0x5b));
    c.rect(4, 9, 4, 1, rgb(0x71, 0x71, 0x7a));
    c.rect(4, 11, 4, 2, rgb(0x3f, 0x3f, 0x46));
    c.rect(5, 13, 2, 6, rgb(0x7c, 0x4a, 0x2d));
    c.rect(5, 13, 1, 6, rgb(0x9a, 0x5f, 0x3b));
    c.rect(3, 14, 6, 2, rgb(0x27, 0x27, 0x2a));
}

fn vine_corner_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(24, 24);
        c.rect(0, 0, 14, 2, rgb(0x3f, 0x62, 0x12));
        c.rect(0, 2, 10, 2, rgb(0x4d, 0x7c, 0x0f));
        c.rect(2, 1, 6, 2, rgb(0x65, 0xa3, 0x0d));
        c.rect(10, 2, 4, 2, rgb(0x84, 0xcc, 0x16));
        c.rect(0, 4, 2, 14, rgb(0x3f, 0x62, 0x12));
        c.rect(2, 6, 2, 4, rgb(0x65, 0xa3, 0x0d));
        c.rect(2, 12, 2, 4, rgb(0x4d, 0x7c, 0x0f));
        c.rect(0, 18, 2, 4, rgb(0x65, 0xa3, 0x0d));
        c.rect(6, 4, 2, 8, rgb(0x4d, 0x7c, 0x0f));
        c.rect(8, 6, 2, 3, rgb(0x84, 0xcc, 0x16));
        c.rect(6, 12, 2, 2, rgb(0xa3, 0xe6, 0x35));
        c.rect(14, 0, 4, 2, rgb(0x4d, 0x7c, 0x0f));
        c.rect(16, 2, 2, 3, rgb(0x84, 0xcc, 0x16));
        c.into_arc()
    })
}

fn side_vine_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(8, 48);
        c.rect(0, 0, 2, 48, rgb(0x36, 0x53, 0x14));
        c.rect(2, 4, 2, 6, rgb(0x4d, 0x7c, 0x0f));
        c.rect(4, 6, 2, 2, rgb(0x84, 0xcc, 0x16));
        c.rect(2, 16, 3, 4, rgb(0x65, 0xa3, 0x0d));
        c.rect(5, 18, 2, 2, rgb(0xa3, 0xe6, 0x35));
        c.rect(2, 28, 2, 8, rgb(0x4d, 0x7c, 0x0f));
        c.rect(4, 32, 2, 3, rgb(0x84, 0xcc, 0x16));
        c.rect(2, 40, 3, 4, rgb(0x65, 0xa3, 0x0d));
        c.into_arc()
    })
}

fn pcb_corner_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(28, 16);
        c.rect(2, 2, 4, 4, rgb(0x33, 0x41, 0x55));
        c.rect(3, 3, 2, 2, rgb(0x94, 0xa3, 0xb8));
        c.rect(8, 3, 10, 1, rgb(0x0e, 0xa5, 0xe9));
        c.rect(18, 3, 1, 5, rgb(0x0e, 0xa5, 0xe9));
        c.rect(18, 8, 7, 1, rgb(0x38, 0xbd, 0xf8));
        c.rect(24, 7, 3, 3, rgb(0x38, 0xbd, 0xf8));
        c.rect(3, 8, 1, 6, rgb(0x02, 0x84, 0xc7));
        c.rect(3, 13, 8, 1, rgb(0x02, 0x84, 0xc7));
        c.rect(11, 12, 2, 2, rgb(0x7d, 0xd3, 0xfc));
        c.into_arc()
    })
}

fn snow_cap_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(120, 12);
        c.rect(0, 0, 120, 3, rgb(0xf8, 0xfa, 0xfc));
        c.rect(0, 3, 120, 2, rgb(0xe2, 0xe8, 0xf0));
        c.rect(4, 5, 14, 3, rgb(0xf8, 0xfa, 0xfc));
        c.rect(8, 8, 4, 2, rgb(0xba, 0xe6, 0xfd));
        c.rect(26, 5, 10, 2, rgb(0xf1, 0xf5, 0xf9));
        c.rect(44, 5, 18, 3, rgb(0xf8, 0xfa, 0xfc));
        c.rect(52, 8, 4, 3, rgb(0xe0, 0xf2, 0xfe));
        c.rect(70, 5, 12, 2, rgb(0xf1, 0xf5, 0xf9));
        c.rect(90, 5, 20, 3, rgb(0xf8, 0xfa, 0xfc));
        c.rect(102, 8, 4, 2, rgb(0xba, 0xe6, 0xfd));
        c.into_arc()
    })
}

fn pine_garland_swag_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(32, 12);
        c.rect(0, 0, 6, 3, rgb(0x14, 0x53, 0x2d));
        c.rect(4, 2, 8, 4, rgb(0x16, 0x65, 0x34));
        c.rect(10, 4, 12, 4, rgb(0x15, 0x80, 0x3d));
        c.rect(20, 2, 8, 4, rgb(0x16, 0x65, 0x34));
        c.rect(26, 0, 6, 3, rgb(0x14, 0x53, 0x2d));
        c.rect(6, 3, 4, 2, rgb(0x22, 0xc5, 0x5e));
        c.rect(14, 5, 4, 2, rgb(0x22, 0xc5, 0x5e));
        c.rect(22, 3, 4, 2, rgb(0x22, 0xc5, 0x5e));
        c.into_arc()
    })
}

fn brass_screw_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(8, 8);
        c.rect(0, 0, 8, 8, rgb(0x78, 0x35, 0x0f));
        c.rect(1, 1, 6, 6, rgb(0xd9, 0xa0, 0x5b));
        c.rect(1, 1, 6, 1, rgb(0xfe, 0xf3, 0xc7));
        c.rect(1, 1, 1, 6, rgb(0xfe, 0xf3, 0xc7));
        c.rect(2, 3, 4, 2, rgb(0x78, 0x35, 0x0f));
        c.into_arc()
    })
}

fn kelp_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(16, 48);
        c.rect(6, 4, 2, 10, rgb(0x0d, 0x94, 0x88));
        c.rect(8, 14, 2, 12, rgb(0x0f, 0x76, 0x6e));
        c.rect(6, 26, 2, 12, rgb(0x0d, 0x94, 0x88));
        c.rect(8, 38, 2, 10, rgb(0x11, 0x5e, 0x59));
        c.rect(2, 8, 4, 3, rgb(0x2d, 0xd4, 0xbf));
        c.rect(10, 16, 4, 3, rgb(0x14, 0xb8, 0xa6));
        c.rect(2, 24, 4, 3, rgb(0x5e, 0xea, 0xd4));
        c.rect(10, 32, 4, 3, rgb(0x2d, 0xd4, 0xbf));
        c.rect(3, 9, 2, 1, rgb(0xcc, 0xfb, 0xf1));
        c.rect(3, 25, 2, 1, rgb(0xcc, 0xfb, 0xf1));
        c.into_arc()
    })
}

fn coral_cluster_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(24, 18);
        c.rect(2, 12, 20, 6, rgb(0x13, 0x4e, 0x4a));
        c.rect(4, 4, 2, 10, rgb(0xfb, 0x71, 0x85));
        c.rect(2, 6, 2, 4, rgb(0xfd, 0xa4, 0xaf));
        c.rect(6, 7, 2, 3, rgb(0xf4, 0x3f, 0x5e));
        c.rect(11, 2, 2, 12, rgb(0x2d, 0xd4, 0xbf));
        c.rect(9, 5, 2, 4, rgb(0x99, 0xf6, 0xe4));
        c.rect(13, 6, 2, 4, rgb(0x14, 0xb8, 0xa6));
        c.rect(17, 6, 2, 8, rgb(0x38, 0xbd, 0xf8));
        c.rect(19, 8, 2, 3, rgb(0x7d, 0xd3, 0xfc));
        c.into_arc()
    })
}

fn lantern_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(14, 22);
        c.rect(6, 0, 2, 3, rgb(0x44, 0x40, 0x3c));
        c.rect(4, 3, 6, 2, rgb(0x1c, 0x19, 0x17));
        c.rect(2, 5, 10, 11, rgb(0xe1, 0x1d, 0x48));
        c.rect(3, 6, 8, 9, rgb(0xfb, 0x71, 0x85));
        c.rect(4, 7, 6, 7, rgb(0xfe, 0xcd, 0xd3));
        c.rect(5, 8, 4, 5, rgb(0xff, 0xf1, 0xf2));
        c.rect(2, 8, 10, 1, rgb(0xbe, 0x12, 0x3c));
        c.rect(2, 12, 10, 1, rgb(0xbe, 0x12, 0x3c));
        c.rect(4, 16, 6, 2, rgb(0x1c, 0x19, 0x17));
        c.rect(6, 18, 2, 4, rgb(0xfb, 0xbf, 0x24));
        c.into_arc()
    })
}

fn shoji_corner_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(20, 20);
        c.rect(0, 0, 20, 2, rgb(0xbe, 0x12, 0x3c));
        c.rect(0, 0, 2, 20, rgb(0xbe, 0x12, 0x3c));
        c.rect(2, 6, 14, 1, rgb(0x9f, 0x12, 0x39));
        c.rect(6, 2, 1, 14, rgb(0x9f, 0x12, 0x39));
        c.rect(11, 2, 2, 2, rgb(0xf9, 0xa8, 0xd4));
        c.rect(13, 4, 2, 2, rgb(0xfb, 0xcf, 0xe8));
        c.rect(9, 4, 2, 2, rgb(0xf4, 0x72, 0xb6));
        c.into_arc()
    })
}

fn arcade_strip_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(120, 6);
        c.rect(0, 2, 36, 2, rgb(0xe8, 0x79, 0xf9));
        c.rect(40, 2, 28, 2, rgb(0x22, 0xd3, 0xee));
        c.rect(72, 2, 20, 2, rgb(0xa3, 0xe6, 0x35));
        c.rect(96, 2, 24, 2, rgb(0xe8, 0x79, 0xf9));
        c.rect(36, 1, 4, 4, rgb(0xf0, 0xab, 0xfc));
        c.rect(68, 1, 4, 4, rgb(0x67, 0xe8, 0xf9));
        c.into_arc()
    })
}

fn arcade_heart_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(9, 8);
        c.rect(1, 1, 2, 2, rgb(0xf4, 0x3f, 0x5e));
        c.rect(6, 1, 2, 2, rgb(0xf4, 0x3f, 0x5e));
        c.rect(0, 2, 9, 2, rgb(0xfb, 0x71, 0x85));
        c.rect(1, 4, 7, 1, rgb(0xf4, 0x3f, 0x5e));
        c.rect(2, 5, 5, 1, rgb(0xe1, 0x1d, 0x48));
        c.rect(4, 6, 1, 1, rgb(0xe1, 0x1d, 0x48));
        c.into_arc()
    })
}

fn arcade_coin_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(8, 8);
        c.rect(2, 0, 4, 8, rgb(0xfb, 0xbf, 0x24));
        c.rect(1, 1, 6, 6, rgb(0xfd, 0xe0, 0x47));
        c.rect(3, 2, 2, 4, rgb(0xf5, 0x9e, 0x0b));
        c.into_arc()
    })
}

fn mushroom_cluster_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(24, 20);
        c.rect(4, 2, 10, 2, rgb(0x84, 0xcc, 0x16));
        c.rect(2, 4, 14, 4, rgb(0x4a, 0xde, 0x80));
        c.rect(1, 8, 16, 2, rgb(0x22, 0xc5, 0x5e));
        c.rect(4, 5, 2, 2, rgb(0xfe, 0xf0, 0x8a));
        c.rect(10, 4, 2, 2, rgb(0xec, 0xfc, 0xcb));
        c.rect(13, 7, 2, 1, rgb(0xfe, 0xf0, 0x8a));
        c.rect(7, 10, 4, 8, rgb(0xfe, 0xf3, 0xc7));
        c.rect(9, 10, 2, 8, rgb(0xfd, 0xe6, 0x8a));
        c.rect(16, 10, 6, 2, rgb(0xc0, 0x84, 0xfc));
        c.rect(15, 12, 8, 2, rgb(0xa8, 0x55, 0xf7));
        c.rect(18, 11, 2, 1, rgb(0xfe, 0xf0, 0x8a));
        c.rect(18, 14, 2, 4, rgb(0xfd, 0xe6, 0x8a));
        c.rect(2, 18, 20, 2, rgb(0x3f, 0x62, 0x12));
        c.into_arc()
    })
}

fn forest_roots_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(10, 48);
        c.rect(0, 0, 3, 48, rgb(0x5c, 0x3a, 0x21));
        c.rect(3, 6, 2, 10, rgb(0x7c, 0x4d, 0x2b));
        c.rect(5, 10, 2, 4, rgb(0x65, 0xa3, 0x0d));
        c.rect(3, 22, 3, 8, rgb(0x4d, 0x7c, 0x0f));
        c.rect(6, 25, 2, 2, rgb(0xbe, 0xf2, 0x64));
        c.rect(3, 36, 2, 10, rgb(0x7c, 0x4d, 0x2b));
        c.into_arc()
    })
}

fn bunting_swag_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(32, 12);
        c.rect(0, 0, 32, 1, rgb(0xfb, 0xbf, 0x24));
        c.rect(2, 1, 28, 2, rgb(0x1d, 0x4e, 0xd8));
        c.rect(5, 3, 22, 2, rgb(0xf8, 0xfa, 0xfc));
        c.rect(8, 5, 16, 2, rgb(0xef, 0x44, 0x44));
        c.rect(11, 7, 10, 2, rgb(0xf8, 0xfa, 0xfc));
        c.rect(14, 9, 4, 2, rgb(0xef, 0x44, 0x44));
        c.rect(8, 1, 2, 2, rgb(0xfe, 0xf0, 0x8a));
        c.rect(15, 1, 2, 2, rgb(0xff, 0xff, 0xff));
        c.rect(22, 1, 2, 2, rgb(0xfe, 0xf0, 0x8a));
        c.into_arc()
    })
}

fn sparkler_a_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(14, 20);
        c.rect(6, 0, 2, 2, rgb(0xfe, 0xf0, 0x8a));
        c.rect(2, 2, 2, 2, rgb(0xf4, 0x3f, 0x5e));
        c.rect(10, 2, 2, 2, rgb(0x60, 0xa5, 0xfa));
        c.rect(5, 3, 4, 4, rgb(0xff, 0xff, 0xff));
        c.rect(1, 6, 2, 2, rgb(0xfb, 0xbf, 0x24));
        c.rect(11, 6, 2, 2, rgb(0xf8, 0xfa, 0xfc));
        c.rect(3, 9, 2, 2, rgb(0x60, 0xa5, 0xfa));
        c.rect(9, 9, 2, 2, rgb(0xf4, 0x3f, 0x5e));
        c.rect(6, 8, 2, 11, rgb(0x94, 0xa3, 0xb8));
        c.rect(6, 8, 1, 11, rgb(0xcb, 0xd5, 0xe1));
        c.into_arc()
    })
}

fn sparkler_b_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(14, 20);
        c.rect(3, 1, 2, 2, rgb(0xfb, 0xbf, 0x24));
        c.rect(9, 1, 2, 2, rgb(0xf4, 0x3f, 0x5e));
        c.rect(6, 2, 2, 6, rgb(0xfe, 0xf0, 0x8a));
        c.rect(4, 4, 6, 2, rgb(0xff, 0xff, 0xff));
        c.rect(1, 4, 2, 2, rgb(0x60, 0xa5, 0xfa));
        c.rect(11, 4, 2, 2, rgb(0xfb, 0xbf, 0x24));
        c.rect(2, 8, 2, 2, rgb(0xf8, 0xfa, 0xfc));
        c.rect(10, 8, 2, 2, rgb(0x60, 0xa5, 0xfa));
        c.rect(6, 8, 2, 11, rgb(0x94, 0xa3, 0xb8));
        c.rect(6, 8, 1, 11, rgb(0xcb, 0xd5, 0xe1));
        c.into_arc()
    })
}

fn jack_o_lantern_a_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(16, 16);
        draw_pumpkin_body(&mut c, 0);
        c.rect(4, 7, 2, 2, rgb(0xfe, 0xf0, 0x8a));
        c.rect(10, 7, 2, 2, rgb(0xfe, 0xf0, 0x8a));
        c.rect(7, 9, 2, 1, rgb(0xfd, 0xe0, 0x47));
        c.rect(4, 11, 8, 2, rgb(0xfe, 0xf0, 0x8a));
        c.rect(6, 11, 1, 1, rgb(0xc2, 0x41, 0x0c));
        c.rect(9, 12, 1, 1, rgb(0xc2, 0x41, 0x0c));
        c.into_arc()
    })
}

fn jack_o_lantern_b_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(16, 16);
        draw_pumpkin_body(&mut c, 0);
        c.rect(4, 7, 2, 2, rgb(0xff, 0xff, 0xff));
        c.rect(10, 7, 2, 2, rgb(0xff, 0xff, 0xff));
        c.rect(7, 9, 2, 1, rgb(0xfe, 0xf0, 0x8a));
        c.rect(4, 11, 8, 2, rgb(0xfd, 0xe0, 0x47));
        c.rect(6, 11, 1, 1, rgb(0xc2, 0x41, 0x0c));
        c.rect(9, 12, 1, 1, rgb(0xc2, 0x41, 0x0c));
        c.into_arc()
    })
}

fn draw_pumpkin_body(c: &mut PixelCanvas, dy: i32) {
    c.rect(7, 1 + dy, 2, 3, rgb(0x4a, 0xde, 0x80));
    c.rect(8, 1 + dy, 2, 1, rgb(0x22, 0xc5, 0x5e));
    c.rect(3, 4 + dy, 10, 10, rgb(0xea, 0x58, 0x0c));
    c.rect(2, 5 + dy, 12, 8, rgb(0xf9, 0x73, 0x16));
    c.rect(5, 4 + dy, 6, 10, rgb(0xfb, 0x92, 0x3c));
}

fn spiderweb_corner_sprite() -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut c = PixelCanvas::new(24, 24);
        c.rect(0, 0, 22, 1, rgba(226, 232, 240, 115));
        c.rect(0, 0, 1, 22, rgba(226, 232, 240, 115));
        c.rect(1, 1, 2, 2, rgba(226, 232, 240, 102));
        c.rect(3, 3, 2, 2, rgba(226, 232, 240, 90));
        c.rect(5, 5, 2, 2, rgba(226, 232, 240, 90));
        c.rect(7, 7, 2, 2, rgba(226, 232, 240, 77));
        c.rect(9, 9, 2, 2, rgba(226, 232, 240, 77));
        c.rect(11, 11, 2, 2, rgba(226, 232, 240, 64));
        c.rect(1, 6, 5, 1, rgba(226, 232, 240, 82));
        c.rect(6, 1, 1, 5, rgba(226, 232, 240, 82));
        c.rect(1, 12, 10, 1, rgba(226, 232, 240, 66));
        c.rect(12, 1, 1, 10, rgba(226, 232, 240, 66));
        c.rect(16, 1, 1, 11, rgba(226, 232, 240, 71));
        c.rect(15, 12, 3, 2, rgb(0x1e, 0x1b, 0x4b));
        c.rect(14, 11, 1, 1, rgb(0xa8, 0x55, 0xf7));
        c.rect(18, 11, 1, 1, rgb(0xa8, 0x55, 0xf7));
        c.rect(15, 13, 1, 1, rgb(0xfb, 0x92, 0x3c));
        c.rect(17, 13, 1, 1, rgb(0xfb, 0x92, 0x3c));
        c.into_arc()
    })
}

// ---- 10 Habitat Floor Sprites (130x10) & 20 Habitat Props (16x20), OnceLock-Cached ----

fn biome_slot_index(biome_id: &str) -> usize {
    ALL_BIOME_IDS
        .iter()
        .position(|&id| id == biome_id)
        .unwrap_or(0)
}

fn habitat_ground_sprite(biome_id: &str) -> Arc<Vec<u8>> {
    static GROUNDS: OnceLock<[Arc<Vec<u8>>; 10]> = OnceLock::new();
    let table = GROUNDS
        .get_or_init(|| std::array::from_fn(|i| build_habitat_ground_sprite(ALL_BIOME_IDS[i])));
    Arc::clone(&table[biome_slot_index(biome_id)])
}

fn build_habitat_ground_sprite(biome_id: &str) -> Arc<Vec<u8>> {
    let mut c = PixelCanvas::new(130, 10);
    match biome_id {
        "space" => {
            c.rect(0, 0, 130, 10, rgb(0x11, 0x18, 0x27));
            c.rect(0, 0, 130, 1, rgb(0x38, 0xbd, 0xf8));
            c.rect(0, 1, 130, 1, rgb(0x1e, 0x29, 0x3b));
            for i in 0..10 {
                c.rect(4 + i * 12, 3, 8, 2, rgb(0x0f, 0x17, 0x2a));
            }
            c.rect(0, 7, 130, 1, rgb(0x33, 0x41, 0x55));
            c.rect(10, 8, 12, 1, rgb(0x0e, 0xa5, 0xe9));
            c.rect(58, 8, 14, 1, rgb(0x0e, 0xa5, 0xe9));
            c.rect(106, 8, 12, 1, rgb(0x0e, 0xa5, 0xe9));
        }
        "christmas" => {
            c.rect(0, 0, 130, 10, rgb(0x5c, 0x3a, 0x21));
            c.rect(0, 0, 130, 2, rgb(0xe2, 0xe8, 0xf0));
            c.rect(8, 2, 16, 1, rgb(0xf8, 0xfa, 0xfc));
            c.rect(52, 2, 22, 1, rgb(0xf8, 0xfa, 0xfc));
            c.rect(98, 2, 18, 1, rgb(0xf8, 0xfa, 0xfc));
            c.rect(0, 5, 130, 1, rgb(0x42, 0x28, 0x16));
            c.rect(26, 2, 1, 8, rgb(0x42, 0x28, 0x16));
            c.rect(64, 2, 1, 8, rgb(0x42, 0x28, 0x16));
            c.rect(102, 2, 1, 8, rgb(0x42, 0x28, 0x16));
        }
        "cozy-studio" => {
            c.rect(0, 0, 130, 10, rgb(0x3a, 0x2d, 0x24));
            c.rect(0, 0, 130, 1, rgb(0xd9, 0x77, 0x06));
            c.rect(4, 2, 122, 6, rgb(0x2c, 0x22, 0x1b));
            for x in [6, 14, 22, 104, 112, 120] {
                c.rect(x, 3, 4, 1, rgb(0x78, 0x61, 0x4e));
            }
        }
        "deep-ocean" => {
            c.rect(0, 0, 130, 10, rgb(0x1e, 0x3a, 0x4c));
            c.rect(0, 0, 130, 2, rgb(0x3b, 0x6e, 0x7c));
            c.rect(6, 2, 24, 3, rgb(0x2b, 0x54, 0x66));
            c.rect(44, 1, 28, 3, rgb(0x32, 0x60, 0x73));
            c.rect(88, 2, 26, 3, rgb(0x2b, 0x54, 0x66));
            c.rect(18, 6, 4, 2, rgb(0x5e, 0xea, 0xd4));
            c.rect(68, 5, 5, 2, rgb(0x2d, 0xd4, 0xbf));
            c.rect(110, 6, 4, 2, rgb(0x5e, 0xea, 0xd4));
        }
        "sakura-shrine" => {
            c.rect(0, 0, 130, 10, rgb(0x2a, 0x21, 0x26));
            c.rect(0, 0, 130, 1, rgb(0x7c, 0x5d, 0x6b));
            c.rect(4, 2, 20, 5, rgb(0x52, 0x45, 0x4c));
            c.rect(28, 2, 22, 5, rgb(0x47, 0x3c, 0x42));
            c.rect(54, 2, 22, 5, rgb(0x52, 0x45, 0x4c));
            c.rect(80, 2, 20, 5, rgb(0x47, 0x3c, 0x42));
            c.rect(104, 2, 22, 5, rgb(0x52, 0x45, 0x4c));
            c.rect(24, 3, 3, 2, rgb(0xf9, 0xa8, 0xd4));
            c.rect(76, 2, 2, 2, rgb(0xfb, 0xcf, 0xe8));
        }
        "cyber-arcade" => {
            c.rect(0, 0, 130, 10, rgb(0x0d, 0x07, 0x1c));
            c.rect(0, 0, 130, 1, rgb(0xe8, 0x79, 0xf9));
            c.rect(0, 4, 130, 1, rgb(0x22, 0xd3, 0xee));
            c.rect(0, 8, 130, 1, rgb(0xa2, 0x1c, 0xaf));
            for x in [12, 32, 52, 72, 92, 112] {
                c.rect(x, 0, 1, 10, rgb(0xa2, 0x1c, 0xaf));
            }
        }
        "enchanted-forest" => {
            c.rect(0, 0, 130, 10, rgb(0x1d, 0x35, 0x23));
            c.rect(0, 0, 130, 2, rgb(0x4d, 0x7c, 0x0f));
            c.rect(6, 1, 14, 2, rgb(0x65, 0xa3, 0x0d));
            c.rect(38, 0, 18, 2, rgb(0x84, 0xcc, 0x16));
            c.rect(82, 1, 20, 2, rgb(0x65, 0xa3, 0x0d));
            c.rect(16, 5, 6, 2, rgb(0x2c, 0x4a, 0x32));
            c.rect(64, 6, 8, 2, rgb(0x2c, 0x4a, 0x32));
            c.rect(104, 5, 6, 2, rgb(0x2c, 0x4a, 0x32));
        }
        "fourth-of-july" => {
            c.rect(0, 0, 130, 10, rgb(0x4a, 0x32, 0x22));
            c.rect(0, 0, 130, 1, rgb(0x9a, 0x6b, 0x48));
            c.rect(0, 4, 130, 1, rgb(0x31, 0x20, 0x15));
            for x in [18, 44, 70, 96, 118] {
                c.rect(x, 1, 1, 9, rgb(0x31, 0x20, 0x15));
            }
            c.rect(8, 2, 2, 1, rgb(0xfb, 0xbf, 0x24));
            c.rect(56, 2, 2, 1, rgb(0xf4, 0x3f, 0x5e));
            c.rect(106, 2, 2, 1, rgb(0x60, 0xa5, 0xfa));
        }
        "halloween" => {
            c.rect(0, 0, 130, 10, rgb(0x1e, 0x15, 0x29));
            c.rect(0, 0, 130, 1, rgb(0x58, 0x1c, 0x87));
            c.rect(3, 2, 16, 4, rgb(0x31, 0x24, 0x42));
            c.rect(22, 2, 18, 4, rgb(0x29, 0x1d, 0x38));
            c.rect(44, 2, 20, 4, rgb(0x36, 0x27, 0x4a));
            c.rect(68, 2, 16, 4, rgb(0x29, 0x1d, 0x38));
            c.rect(88, 2, 18, 4, rgb(0x31, 0x24, 0x42));
            c.rect(110, 2, 17, 4, rgb(0x29, 0x1d, 0x38));
            c.rect(18, 1, 3, 2, rgb(0x65, 0xa3, 0x0d));
            c.rect(64, 1, 4, 1, rgb(0xa3, 0xe6, 0x35));
            c.rect(106, 1, 3, 2, rgb(0x65, 0xa3, 0x0d));
        }
        _ => {
            c.rect(0, 0, 130, 10, rgb(0x2c, 0x24, 0x1d));
            c.rect(0, 0, 130, 1, rgb(0x6b, 0x56, 0x42));
            c.rect(2, 1, 18, 4, rgb(0x46, 0x38, 0x2b));
            c.rect(22, 1, 22, 4, rgb(0x3d, 0x31, 0x26));
            c.rect(46, 1, 19, 4, rgb(0x4b, 0x3c, 0x2e));
            c.rect(67, 1, 21, 4, rgb(0x3b, 0x2f, 0x24));
            c.rect(90, 1, 18, 4, rgb(0x46, 0x38, 0x2b));
            c.rect(110, 1, 18, 4, rgb(0x3f, 0x32, 0x27));
            c.rect(10, 6, 20, 3, rgb(0x37, 0x2c, 0x22));
            c.rect(34, 6, 24, 3, rgb(0x42, 0x35, 0x29));
            c.rect(62, 6, 20, 3, rgb(0x37, 0x2c, 0x22));
            c.rect(86, 6, 22, 3, rgb(0x42, 0x35, 0x29));
            c.rect(112, 6, 16, 3, rgb(0x35, 0x2a, 0x20));
            c.rect(19, 1, 3, 2, rgb(0x5a, 0x9a, 0x48));
            c.rect(64, 1, 3, 1, rgb(0x6f, 0xb9, 0x56));
            c.rect(107, 1, 3, 2, rgb(0x4d, 0x85, 0x3d));
        }
    }
    c.into_arc()
}

fn habitat_prop_sprites(biome_id: &str, alt: bool) -> (Arc<Vec<u8>>, Arc<Vec<u8>>) {
    type PropTable = [((Arc<Vec<u8>>, Arc<Vec<u8>>), (Arc<Vec<u8>>, Arc<Vec<u8>>)); 10];
    static PROPS: OnceLock<PropTable> = OnceLock::new();
    let table = PROPS.get_or_init(|| {
        std::array::from_fn(|i| {
            let id = ALL_BIOME_IDS[i];
            (
                build_habitat_prop_sprites(id, false),
                build_habitat_prop_sprites(id, true),
            )
        })
    });
    let entry = &table[biome_slot_index(biome_id)];
    let pair = if alt { &entry.1 } else { &entry.0 };
    (Arc::clone(&pair.0), Arc::clone(&pair.1))
}

fn build_habitat_prop_sprites(biome_id: &str, alt: bool) -> (Arc<Vec<u8>>, Arc<Vec<u8>>) {
    let mut l = PixelCanvas::new(16, 20);
    let mut r = PixelCanvas::new(16, 20);

    match biome_id {
        "space" => {
            // Left: Telemetry Console.
            l.rect(2, 4, 12, 10, rgb(0x33, 0x41, 0x55));
            l.rect(3, 5, 10, 7, rgb(0x0f, 0x17, 0x2a));
            l.rect(4, 6, 5, 1, rgb(0x38, 0xbd, 0xf8));
            l.rect(4, 8, 7, 1, rgb(0x22, 0xd3, 0xee));
            l.rect(
                10,
                6,
                2,
                1,
                if alt {
                    rgb(0x4a, 0xde, 0x80)
                } else {
                    rgb(0x16, 0x65, 0x34)
                },
            );
            l.rect(
                4,
                10,
                2,
                1,
                if alt {
                    rgb(0x71, 0x3f, 0x12)
                } else {
                    rgb(0xfa, 0xcc, 0x15)
                },
            );
            l.rect(7, 10, 4, 1, rgb(0x38, 0xbd, 0xf8));
            l.rect(4, 14, 8, 4, rgb(0x1e, 0x29, 0x3b));
            l.rect(2, 18, 12, 2, rgb(0x47, 0x55, 0x69));
            // Right: Power Core.
            r.rect(4, 2, 8, 2, rgb(0x47, 0x55, 0x69));
            r.rect(5, 4, 6, 12, rgb(0x0f, 0x17, 0x2a));
            r.rect(
                6,
                5,
                4,
                10,
                if alt {
                    rgb(0x38, 0xbd, 0xf8)
                } else {
                    rgb(0x0e, 0xa5, 0xe9)
                },
            );
            r.rect(7, 6, 2, 8, rgb(0xe0, 0xf2, 0xfe));
            r.rect(4, 8, 8, 1, rgb(0x64, 0x74, 0x8b));
            r.rect(4, 12, 8, 1, rgb(0x64, 0x74, 0x8b));
            r.rect(3, 16, 10, 4, rgb(0x33, 0x41, 0x55));
        }
        "christmas" => {
            // Left: Twinkling Pine Tree.
            l.rect(
                7,
                1,
                2,
                2,
                if alt {
                    rgb(0xfd, 0xe0, 0x47)
                } else {
                    rgb(0xfb, 0xbf, 0x24)
                },
            );
            l.rect(6, 3, 4, 3, rgb(0x22, 0xc5, 0x5e));
            l.rect(4, 6, 8, 3, rgb(0x16, 0xa3, 0x4a));
            l.rect(3, 9, 10, 4, rgb(0x15, 0x80, 0x3d));
            l.rect(2, 13, 12, 3, rgb(0x16, 0x65, 0x34));
            l.rect(6, 16, 4, 4, rgb(0x78, 0x35, 0x0f));
            l.rect(6, 7, 1, 1, rgb(0xf8, 0x71, 0x71));
            l.rect(9, 10, 1, 1, rgb(0x60, 0xa5, 0xfa));
            l.rect(5, 13, 1, 1, rgb(0xfd, 0xe0, 0x47));
            l.rect(10, 14, 1, 1, rgb(0xf8, 0x71, 0x71));
            // Right: Cozy Hearth.
            r.rect(2, 4, 12, 2, rgb(0x78, 0x35, 0x0f));
            r.rect(3, 6, 10, 14, rgb(0x7f, 0x1d, 0x1d));
            r.rect(4, 7, 3, 2, rgb(0x99, 0x1b, 0x1b));
            r.rect(9, 7, 3, 2, rgb(0x99, 0x1b, 0x1b));
            r.rect(5, 11, 6, 9, rgb(0x1c, 0x19, 0x17));
            if alt {
                r.rect(6, 12, 2, 2, rgb(0xfe, 0xf0, 0x8a));
                r.rect(6, 14, 4, 4, rgb(0xf9, 0x73, 0x16));
            } else {
                r.rect(7, 13, 2, 2, rgb(0xfe, 0xf0, 0x8a));
                r.rect(6, 15, 4, 3, rgb(0xfb, 0x92, 0x3c));
            }
            r.rect(5, 18, 6, 2, rgb(0x78, 0x35, 0x0f));
        }
        "cozy-studio" => {
            // Left: Brass Desk Lamp.
            l.rect(5, 3, 7, 3, rgb(0xd9, 0x77, 0x06));
            l.rect(4, 6, 9, 2, rgb(0xf5, 0x9e, 0x0b));
            l.rect(5, 8, 7, 2, rgb(0xfe, 0xf3, 0xc7));
            l.rect(4, 5, 2, 12, rgb(0xb4, 0x53, 0x09));
            l.rect(3, 17, 8, 3, rgb(0x92, 0x40, 0x0e));
            l.rect(4, 17, 6, 1, rgb(0xfb, 0xbf, 0x24));
            // Right: Coffee Mug & Succulent.
            r.rect(4, if alt { 6 } else { 7 }, 1, 2, rgb(0xe7, 0xe5, 0xe4));
            r.rect(6, if alt { 7 } else { 6 }, 1, 3, rgb(0xd6, 0xd3, 0xd1));
            r.rect(2, 11, 6, 9, rgb(0xfe, 0xf3, 0xc7));
            r.rect(8, 13, 2, 4, rgb(0xf5, 0x9e, 0x0b));
            r.rect(3, 12, 4, 2, rgb(0x78, 0x35, 0x0f));
            r.rect(11, 10, 2, 4, rgb(0x4a, 0xde, 0x80));
            r.rect(10, 12, 4, 2, rgb(0x22, 0xc5, 0x5e));
            r.rect(10, 14, 4, 6, rgb(0xc2, 0x41, 0x0c));
        }
        "deep-ocean" => {
            // Left: Swaying Kelp.
            l.rect(4, 3, 2, 17, rgb(0x0d, 0x94, 0x88));
            l.rect(2, 5, 2, 3, rgb(0x2d, 0xd4, 0xbf));
            l.rect(6, 8, 2, 3, rgb(0x14, 0xb8, 0xa6));
            l.rect(2, 12, 2, 3, rgb(0x2d, 0xd4, 0xbf));
            l.rect(10, 6, 2, 14, rgb(0x11, 0x5e, 0x59));
            l.rect(8, 9, 2, 3, rgb(0x14, 0xb8, 0xa6));
            l.rect(12, 13, 2, 3, rgb(0x2d, 0xd4, 0xbf));
            // Right: Glowing Coral Anemone.
            r.rect(4, 15, 8, 5, rgb(0xbe, 0x18, 0x5d));
            r.rect(3, 8, 2, 7, rgb(0xfb, 0x71, 0x85));
            r.rect(6, 6, 2, 9, rgb(0xf4, 0x3f, 0x5e));
            r.rect(9, 7, 2, 8, rgb(0xfb, 0x71, 0x85));
            r.rect(12, 9, 2, 6, rgb(0xfd, 0xa4, 0xaf));
            r.rect(3, 7, 2, 1, rgb(0xff, 0xe4, 0xe6));
            r.rect(6, 5, 2, 1, rgb(0xff, 0xe4, 0xe6));
            r.rect(9, 6, 2, 1, rgb(0xff, 0xe4, 0xe6));
        }
        "sakura-shrine" => {
            // Left: Paper Lantern.
            l.rect(5, 2, 6, 2, rgb(0x3f, 0x3f, 0x46));
            l.rect(4, 4, 8, 8, rgb(0xfb, 0x71, 0x85));
            l.rect(5, 5, 6, 6, rgb(0xfe, 0xf0, 0x8a));
            l.rect(4, 7, 8, 1, rgb(0xbe, 0x12, 0x3c));
            l.rect(5, 12, 6, 2, rgb(0x3f, 0x3f, 0x46));
            l.rect(7, 14, 2, 4, rgb(0x71, 0x71, 0x7a));
            l.rect(4, 18, 8, 2, rgb(0x52, 0x52, 0x5b));
            // Right: Blooming Bonsai.
            r.rect(3, 4, 6, 4, rgb(0xf4, 0x72, 0xb6));
            r.rect(8, 3, 6, 4, rgb(0xf9, 0xa8, 0xd4));
            r.rect(5, 6, 6, 3, rgb(0xfb, 0xcf, 0xe8));
            r.rect(7, 9, 2, 6, rgb(0x78, 0x35, 0x0f));
            r.rect(5, 11, 3, 2, rgb(0x78, 0x35, 0x0f));
            r.rect(4, 15, 8, 5, rgb(0x44, 0x40, 0x3c));
            r.rect(3, 15, 10, 1, rgb(0x78, 0x71, 0x6c));
        }
        "cyber-arcade" => {
            // Left: Mini Arcade Cabinet.
            l.rect(3, 2, 10, 18, rgb(0x31, 0x2e, 0x81));
            l.rect(4, 3, 8, 2, rgb(0xe8, 0x79, 0xf9));
            l.rect(4, 6, 8, 6, rgb(0x0f, 0x17, 0x2a));
            l.rect(5, 7, 3, 2, rgb(0x22, 0xd3, 0xee));
            l.rect(9, 9, 2, 2, rgb(0xfa, 0xcc, 0x15));
            l.rect(3, 13, 10, 2, rgb(0x4f, 0x46, 0xe5));
            l.rect(5, 13, 1, 1, rgb(0xf4, 0x3f, 0x5e));
            l.rect(8, 13, 2, 1, rgb(0x4a, 0xde, 0x80));
            l.rect(5, 16, 6, 2, rgb(0x1e, 0x1b, 0x4b));
            // Right: Coin Dispenser.
            r.rect(4, 5, 8, 15, rgb(0x4c, 0x1d, 0x95));
            r.rect(5, 6, 6, 3, rgb(0x22, 0xd3, 0xee));
            r.rect(6, 7, 4, 1, rgb(0x0f, 0x17, 0x2a));
            r.rect(6, 11, 4, 3, rgb(0x1e, 0x1b, 0x4b));
            r.rect(7, 12, 2, 1, rgb(0xfa, 0xcc, 0x15));
            r.rect(5, 16, 6, 2, rgb(0x0f, 0x17, 0x2a));
            r.rect(7, 16, 2, 2, rgb(0xfd, 0xe0, 0x47));
        }
        "enchanted-forest" => {
            // Left: Glowing Mushrooms.
            l.rect(3, 8, 7, 3, rgb(0x84, 0xcc, 0x16));
            l.rect(2, 10, 9, 2, rgb(0x4a, 0xde, 0x80));
            l.rect(4, 9, 2, 1, rgb(0xfe, 0xf0, 0x8a));
            l.rect(8, 10, 1, 1, rgb(0xfe, 0xf0, 0x8a));
            l.rect(5, 12, 3, 8, rgb(0xfe, 0xf3, 0xc7));
            l.rect(10, 13, 5, 2, rgb(0xa3, 0xe6, 0x35));
            l.rect(11, 15, 2, 5, rgb(0xfd, 0xe6, 0x8a));
            // Right: Fairy Tree Hollow.
            r.rect(3, 2, 10, 18, rgb(0x45, 0x1a, 0x03));
            r.rect(4, 3, 8, 17, rgb(0x78, 0x35, 0x0f));
            r.rect(2, 2, 12, 3, rgb(0x3f, 0x62, 0x12));
            r.rect(5, 9, 6, 7, rgb(0x1c, 0x19, 0x17));
            r.rect(7, 11, 2, 2, rgb(0xfe, 0xf0, 0x8a));
            r.rect(6, 13, 4, 2, rgb(0xbe, 0xf2, 0x64));
        }
        "fourth-of-july" => {
            // Left: Firework Mortar.
            if alt {
                l.rect(5, 2, 2, 2, rgb(0xfb, 0xbf, 0x24));
                l.rect(9, 2, 2, 2, rgb(0xf8, 0xfa, 0xfc));
                l.rect(7, 4, 2, 2, rgb(0xf4, 0x3f, 0x5e));
            } else {
                l.rect(7, 1, 2, 2, rgb(0xfe, 0xf0, 0x8a));
                l.rect(4, 3, 2, 2, rgb(0xf4, 0x3f, 0x5e));
                l.rect(10, 3, 2, 2, rgb(0x60, 0xa5, 0xfa));
            }
            l.rect(5, 7, 6, 11, rgb(0x1e, 0x3a, 0x8a));
            l.rect(6, 7, 4, 11, rgb(0x25, 0x63, 0xeb));
            l.rect(5, 10, 6, 2, rgb(0xef, 0x44, 0x44));
            l.rect(5, 13, 6, 1, rgb(0xf8, 0xfa, 0xfc));
            l.rect(3, 18, 10, 2, rgb(0x78, 0x35, 0x0f));
            // Right: Festive Flag Post.
            r.rect(3, 2, 2, 18, rgb(0xcb, 0xd5, 0xe1));
            r.rect(3, 1, 2, 1, rgb(0xfb, 0xbf, 0x24));
            r.rect(5, 3, 4, 4, rgb(0x1d, 0x4e, 0xd8));
            r.rect(6, 4, 1, 1, rgb(0xff, 0xff, 0xff));
            r.rect(7, 5, 1, 1, rgb(0xfe, 0xf0, 0x8a));
            r.rect(9, 3, 6, 1, rgb(0xef, 0x44, 0x44));
            r.rect(9, 4, 6, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(9, 5, 6, 1, rgb(0xef, 0x44, 0x44));
            r.rect(9, 6, 6, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(5, 7, 10, 1, rgb(0xef, 0x44, 0x44));
            r.rect(5, 8, 10, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(2, 18, 4, 2, rgb(0x47, 0x55, 0x69));
        }
        "halloween" => {
            // Left: Flickering Jack-o-Lantern.
            draw_pumpkin_body(&mut l, 6);
            let eye = if alt {
                rgb(0xff, 0xff, 0xff)
            } else {
                rgb(0xfe, 0xf0, 0x8a)
            };
            let mouth = if alt {
                rgb(0xfd, 0xe0, 0x47)
            } else {
                rgb(0xfe, 0xf0, 0x8a)
            };
            l.rect(4, 13, 2, 2, eye);
            l.rect(10, 13, 2, 2, eye);
            l.rect(4, 17, 8, 2, mouth);
            // Right: Haunted Tombstone.
            r.rect(10, 2, 2, 16, rgb(0x3b, 0x07, 0x64));
            r.rect(12, 5, 3, 2, rgb(0x3b, 0x07, 0x64));
            r.rect(8, 6, 2, 2, rgb(0x3b, 0x07, 0x64));
            r.rect(4, 8, 8, 10, rgb(0x64, 0x74, 0x8b));
            r.rect(5, 7, 6, 1, rgb(0x94, 0xa3, 0xb8));
            r.rect(5, 9, 6, 8, rgb(0x47, 0x55, 0x69));
            r.rect(7, 11, 2, 4, rgb(0xa3, 0xe6, 0x35));
            r.rect(6, 12, 4, 1, rgb(0xa3, 0xe6, 0x35));
            r.rect(2, 18, 12, 2, rgb(0x33, 0x41, 0x55));
        }
        _ => {
            // Ancient Temple — Left: Temple Brazier.
            if alt {
                l.rect(8, 0, 2, 2, rgb(0xff, 0xf7, 0xc2));
                l.rect(6, 2, 4, 3, rgb(0xff, 0xd1, 0x66));
                l.rect(5, 5, 6, 4, rgb(0xff, 0x7b, 0x29));
                l.rect(7, 6, 3, 2, rgb(0xff, 0xf3, 0xb0));
            } else {
                l.rect(7, 1, 2, 2, rgb(0xff, 0xf7, 0xc2));
                l.rect(6, 3, 4, 3, rgb(0xff, 0xd1, 0x66));
                l.rect(5, 6, 6, 3, rgb(0xff, 0x8c, 0x42));
                l.rect(6, 6, 4, 2, rgb(0xff, 0xf3, 0xb0));
            }
            l.rect(3, 9, 10, 2, rgb(0x71, 0x71, 0x7a));
            l.rect(4, 11, 8, 2, rgb(0x52, 0x52, 0x5b));
            l.rect(6, 13, 4, 5, rgb(0x3f, 0x3f, 0x46));
            l.rect(4, 18, 8, 2, rgb(0x52, 0x52, 0x5b));
            // Right: Mossy Rune Totem.
            r.rect(4, 2, 8, 16, rgb(0x57, 0x53, 0x4e));
            r.rect(5, 3, 6, 14, rgb(0x44, 0x40, 0x3c));
            r.rect(3, 18, 10, 2, rgb(0x3f, 0x3a, 0x34));
            r.rect(4, 2, 5, 2, rgb(0x65, 0xa3, 0x0d));
            r.rect(4, 4, 2, 2, rgb(0x4d, 0x7c, 0x0f));
            r.rect(6, 6, 4, 1, rgb(0xfb, 0xbf, 0x24));
            r.rect(7, 7, 2, 4, rgb(0xf5, 0x9e, 0x0b));
            r.rect(6, 11, 4, 1, rgb(0xfb, 0xbf, 0x24));
            r.rect(9, 14, 3, 2, rgb(0x65, 0xa3, 0x0d));
        }
    }

    (l.into_arc(), r.into_arc())
}
