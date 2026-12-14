//! All 10 living pixel biomes for Variant `#16` (`OwO-Workshop/owo-core-v2#72`,
//! ported verbatim from `prototype-16.html`):
//! - Ambient backdrops (`Z_BACKDROP = 0`)
//! - Primary frame ornaments (`Z_CHROME_ORNAMENT = 20`) & modal ornaments (`Z_MODAL_ORNAMENT = 60`)
//! - 10 living `268x92` habitat room dioramas (sky, `130x10` pixel floor, `16x20` animated props)
//! - Master OwO Helper hallway (`300x44`) & Buddy Customizer dressing room (`220x40`)
//! - Biome-specific `.v16-frame` interior textures (wood planks, pegboard dots, shoji lattice)

use std::f64::consts::TAU;
use std::sync::{Arc, OnceLock};

use crate::anim::{derive_anim_seed, splitmix64, OrganicAnim, SeededAnimation};
use crate::px_icon::{px_icon_sprite, PixelCanvas, PxIcon};
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneGlow, SceneQuad, SceneSprite, SceneText, TextAlign,
    Z_BACKDROP, Z_CHROME_ORNAMENT, Z_MODAL_ORNAMENT, Z_PANEL,
};
use crate::DisplayMode;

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

fn seeded_step_phase(
    now_ms: u64,
    boot_seed: u64,
    key: &str,
    period_ms: u64,
    steps: u64,
    reduce_motion: bool,
) -> f64 {
    if period_ms == 0 || steps == 0 {
        return 0.0;
    }
    let anim = OrganicAnim::new(period_ms, 12);
    let seed = derive_anim_seed(boot_seed, key);
    let bucket = anim.step(now_ms, seed, steps, reduce_motion);
    (bucket as f64) / (steps as f64)
}

fn seeded_linear_phase(
    now_ms: u64,
    boot_seed: u64,
    key: &str,
    period_ms: u64,
    reduce_motion: bool,
) -> f64 {
    if period_ms == 0 {
        return 0.0;
    }
    let anim = OrganicAnim::new(period_ms, 12);
    let seed = derive_anim_seed(boot_seed, key);
    anim.phase_unit(now_ms, seed, reduce_motion)
}

fn seeded_flame_is_b(
    now_ms: u64,
    boot_seed: u64,
    key: &str,
    period_ms: u64,
    reduce_motion: bool,
) -> bool {
    if period_ms == 0 {
        return false;
    }
    let anim = OrganicAnim::new(period_ms, 12);
    let seed = derive_anim_seed(boot_seed, key);
    anim.step(now_ms, seed, 2, reduce_motion) == 1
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
    let boot_seed = scene.anim_seed;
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
            for (i, (xp, yp, _del)) in embers.iter().enumerate() {
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("ember_{i}"),
                    4_600,
                    12,
                    reduce_motion,
                );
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
            for (i, (xp, yp, sz, _del)) in stars.iter().enumerate() {
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("space_star_{i}"),
                    2_800,
                    3,
                    reduce_motion,
                );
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
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("xmas_flake_{i}"),
                    dur,
                    reduce_motion,
                );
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
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("ocean_bubble_{i}"),
                    dur,
                    reduce_motion,
                );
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
            append_deep_ocean_backdrop_creatures(
                scene,
                Rect::new(0.0, 0.0, width, height),
                now_ms,
                reduce_motion,
            );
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
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("petal_{i}"),
                    dur,
                    reduce_motion,
                );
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
            let shimmer = 0.45
                + 0.35
                    * ((seeded_linear_phase(
                        now_ms,
                        boot_seed,
                        "arcade_shimmer",
                        4_000,
                        reduce_motion,
                    ) * TAU)
                        .sin()
                        * 0.5
                        + 0.5);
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
            for (i, (xp, yp, _del)) in spores.iter().enumerate() {
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("forest_spore_{i}"),
                    5_200,
                    12,
                    reduce_motion,
                );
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
            for (bi, (bxp, byp, _del, c1, c2)) in bursts.iter().enumerate() {
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("july_fw_{bi}"),
                    3_200,
                    10,
                    reduce_motion,
                );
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
            for (i, (yp, dur, _del)) in bats.iter().enumerate() {
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("hw_bat_{i}"),
                    *dur,
                    reduce_motion,
                );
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
            for (i, (xp, yp, _del)) in wisps.iter().enumerate() {
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("hw_wisp_{i}"),
                    5_600,
                    12,
                    reduce_motion,
                );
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
            let mut y = inner.y + 20.0;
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
                y += 20.0;
                yi += 1;
            }
            let mut x = inner.x + 20.0;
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
                x += 20.0;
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
    let z = Z_CHROME_ORNAMENT;
    let top = frames.top_bar;
    let left = frames.left_rail;
    let main = frames.main_term;
    let right = frames.right_panel;

    match biome_id {
        "ancient-temple" => {
            push_torch(
                scene,
                "orn_torch_top_l",
                top.x - 8.0,
                top.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_torch(
                scene,
                "orn_torch_top_r",
                top.right() - 16.0,
                top.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_torch(
                scene,
                "orn_torch_left_tr",
                left.right() - 30.0,
                left.y - 4.0,
                now_ms,
                reduce_motion,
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
                now_ms,
                reduce_motion,
                z,
            );
            if let Some(rp) = right {
                push_led_bank(
                    scene,
                    "orn_led_right",
                    rp.right() - 57.0,
                    rp.y + 6.0,
                    now_ms,
                    reduce_motion,
                    z,
                );
            }
        }
        "christmas" => {
            push_pine_garland(
                scene,
                "orn_xmas_garland",
                Rect::new(top.x, top.bottom() - 9.0, top.width, 24.0),
                now_ms,
                reduce_motion,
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
                now_ms,
                reduce_motion,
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
                now_ms,
                reduce_motion,
                z,
            );
            push_kelp(
                scene,
                "orn_kelp_left",
                (left.x - 10.0, left.bottom() - 82.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            push_coral_cluster(
                scene,
                "orn_coral_left",
                (left.right() - 58.0, left.bottom() - 34.0, true),
                now_ms,
                reduce_motion,
                z,
            );
            push_sonar_beacon(
                scene,
                "orn_sonar_main",
                main.right() - 26.0,
                main.y + 7.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_coral_cluster(
                scene,
                "orn_coral_main",
                (main.x + 10.0, main.bottom() - 34.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            if let Some(rp) = right {
                push_kelp(
                    scene,
                    "orn_kelp_right",
                    (rp.right() - 18.0, rp.bottom() - 82.0, true),
                    now_ms,
                    reduce_motion,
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
                now_ms,
                reduce_motion,
                z,
            );
            push_lantern(
                scene,
                "orn_lantern_top_r",
                top.right() - 18.0,
                top.y - 4.0,
                now_ms,
                reduce_motion,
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
            push_sakura_gutter_petals(scene, frames, now_ms, reduce_motion, z);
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
                now_ms,
                reduce_motion,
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
                (top.x + 6.0, top.y - 18.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            push_mushroom_cluster(
                scene,
                "orn_shroom_top_r",
                (top.right() - 52.0, top.y - 18.0, true),
                now_ms,
                reduce_motion,
                z,
            );
            push_mushroom_cluster(
                scene,
                "orn_shroom_left_tr",
                (left.right() - 50.0, left.y - 18.0, true),
                now_ms,
                reduce_motion,
                z,
            );
            push_forest_roots(
                scene,
                "orn_roots_left",
                (left.x - 4.0, left.y + 56.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            push_mushroom_cluster(
                scene,
                "orn_shroom_main_tl",
                (main.x + 6.0, main.y - 18.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            if let Some(rp) = right {
                push_mushroom_cluster(
                    scene,
                    "orn_shroom_right_tr",
                    (rp.right() - 52.0, rp.y - 18.0, true),
                    now_ms,
                    reduce_motion,
                    z,
                );
                push_forest_roots(
                    scene,
                    "orn_roots_right",
                    (rp.right() - 14.0, rp.bottom() - 122.0, true),
                    now_ms,
                    reduce_motion,
                    z,
                );
            }
        }
        "fourth-of-july" => {
            push_bunting_banner(
                scene,
                "orn_july_bunting",
                Rect::new(top.x, top.bottom() - 9.0, top.width, 24.0),
                now_ms,
                reduce_motion,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_top_l",
                top.x - 6.0,
                top.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_top_r",
                top.right() - 20.0,
                top.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_left",
                left.right() - 32.0,
                left.y - 14.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_main_l",
                main.x - 6.0,
                main.y - 12.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_sparkler(
                scene,
                "orn_sparkler_main_r",
                main.right() - 20.0,
                main.y - 12.0,
                now_ms,
                reduce_motion,
                z,
            );
            if let Some(rp) = right {
                push_sparkler(
                    scene,
                    "orn_sparkler_right",
                    rp.right() - 20.0,
                    rp.y - 12.0,
                    now_ms,
                    reduce_motion,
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
                now_ms,
                reduce_motion,
                z,
            );
            push_jack_o_lantern(
                scene,
                "orn_pumpkin_top_r",
                top.right() - 22.0,
                top.y - 10.0,
                now_ms,
                reduce_motion,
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
            push_roaming_spider(
                scene,
                "orn_spider_left_tl",
                RoamingSpiderSpec {
                    anchor_x: left.x + 26.0,
                    anchor_y: left.y,
                    corner_flip_x: false,
                    span_x: (left.width - 96.0).clamp(0.0, 92.0),
                    drop_y: 34.0,
                    sprite_w: 18.0,
                    sprite_h: 14.0,
                },
                now_ms,
                reduce_motion,
                z,
            );
            push_jack_o_lantern(
                scene,
                "orn_pumpkin_left",
                left.right() - 36.0,
                left.y - 12.0,
                now_ms,
                reduce_motion,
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
            push_roaming_spider(
                scene,
                "orn_spider_main_tl",
                RoamingSpiderSpec {
                    anchor_x: main.x + 26.0,
                    anchor_y: main.y,
                    corner_flip_x: false,
                    span_x: (main.width * 0.25).clamp(0.0, 110.0),
                    drop_y: 42.0,
                    sprite_w: 18.0,
                    sprite_h: 14.0,
                },
                now_ms,
                reduce_motion,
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
            push_roaming_spider(
                scene,
                "orn_spider_main_tr",
                RoamingSpiderSpec {
                    anchor_x: main.right() - 26.0,
                    anchor_y: main.y,
                    corner_flip_x: true,
                    span_x: (main.width * 0.25).clamp(0.0, 102.0),
                    drop_y: 32.0,
                    sprite_w: 18.0,
                    sprite_h: 14.0,
                },
                now_ms,
                reduce_motion,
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
                push_roaming_spider(
                    scene,
                    "orn_spider_right_tr",
                    RoamingSpiderSpec {
                        anchor_x: rp.right() - 26.0,
                        anchor_y: rp.y,
                        corner_flip_x: true,
                        span_x: (rp.width - 96.0).clamp(0.0, 96.0),
                        drop_y: 38.0,
                        sprite_w: 18.0,
                        sprite_h: 14.0,
                    },
                    now_ms,
                    reduce_motion,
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
    let boot_seed = scene.anim_seed;
    let z = Z_MODAL_ORNAMENT;
    let m = modal_rect;

    match biome_id {
        "ancient-temple" => {
            push_torch(
                scene,
                "morn_torch_l",
                m.x - 8.0,
                m.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_torch(
                scene,
                "morn_torch_r",
                m.right() - 16.0,
                m.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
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
            push_led_bank(
                scene,
                "morn_led",
                m.right() - 93.0,
                m.y - 11.0,
                now_ms,
                reduce_motion,
                z,
            );
        }
        "christmas" => {
            push_snow_cap(scene, "morn_snow", m, z);
            push_pine_garland(
                scene,
                "morn_garland",
                Rect::new(m.x, m.bottom() - 8.0, m.width, 24.0),
                now_ms,
                reduce_motion,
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
                now_ms,
                reduce_motion,
                z,
            );
        }
        "deep-ocean" => {
            push_kelp(
                scene,
                "morn_kelp_bl",
                (m.x - 10.0, m.bottom() - 82.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            push_kelp(
                scene,
                "morn_kelp_br",
                (m.right() - 18.0, m.bottom() - 82.0, true),
                now_ms,
                reduce_motion,
                z,
            );
            push_coral_cluster(
                scene,
                "morn_coral_bl",
                (m.x + 10.0, m.bottom() - 34.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            push_sonar_beacon(
                scene,
                "morn_sonar",
                m.right() - 42.0,
                m.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
        }
        "sakura-shrine" => {
            push_lantern(
                scene,
                "morn_lantern_l",
                m.x - 8.0,
                m.y - 4.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_lantern(
                scene,
                "morn_lantern_r",
                m.right() - 18.0,
                m.y - 4.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_shoji_corner(scene, "morn_shoji_tl", m.x - 1.0, m.y - 1.0, false, z);
            push_shoji_corner(scene, "morn_shoji_tr", m.right() - 37.0, m.y - 1.0, true, z);
            for (i, (xp, _del)) in [(0.16, 0u64), (0.48, 1100), (0.78, 2000)]
                .iter()
                .enumerate()
            {
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("morn_petal_{i}"),
                    3_400,
                    reduce_motion,
                );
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
                now_ms,
                reduce_motion,
                z,
            );
        }
        "enchanted-forest" => {
            push_mushroom_cluster(
                scene,
                "morn_shroom_tl",
                (m.x + 6.0, m.y - 18.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            push_mushroom_cluster(
                scene,
                "morn_shroom_tr",
                (m.right() - 52.0, m.y - 18.0, true),
                now_ms,
                reduce_motion,
                z,
            );
            push_forest_roots(
                scene,
                "morn_roots_l",
                (m.x - 4.0, m.y + 56.0, false),
                now_ms,
                reduce_motion,
                z,
            );
            push_forest_roots(
                scene,
                "morn_roots_r",
                (m.right() - 14.0, m.bottom() - 122.0, true),
                now_ms,
                reduce_motion,
                z,
            );
        }
        "fourth-of-july" => {
            push_bunting_banner(
                scene,
                "morn_bunting",
                Rect::new(m.x, m.bottom() - 8.0, m.width, 24.0),
                now_ms,
                reduce_motion,
                z,
            );
            push_sparkler(
                scene,
                "morn_sparkler_l",
                m.x - 6.0,
                m.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_sparkler(
                scene,
                "morn_sparkler_r",
                m.right() - 20.0,
                m.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
        }
        "halloween" => {
            push_jack_o_lantern(
                scene,
                "morn_pumpkin_l",
                m.x - 8.0,
                m.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_jack_o_lantern(
                scene,
                "morn_pumpkin_r",
                m.right() - 22.0,
                m.y - 10.0,
                now_ms,
                reduce_motion,
                z,
            );
            push_spiderweb_corner(scene, "morn_web_tl", m.x - 2.0, m.y - 2.0, false, z);
            push_roaming_spider(
                scene,
                "morn_spider_tl",
                RoamingSpiderSpec {
                    anchor_x: m.x + 26.0,
                    anchor_y: m.y,
                    corner_flip_x: false,
                    span_x: (m.width * 0.22).clamp(0.0, 76.0),
                    drop_y: 28.0,
                    sprite_w: 16.0,
                    sprite_h: 12.5,
                },
                now_ms,
                reduce_motion,
                z,
            );
            push_spiderweb_corner(scene, "morn_web_tr", m.right() - 42.0, m.y - 2.0, true, z);
            push_roaming_spider(
                scene,
                "morn_spider_tr",
                RoamingSpiderSpec {
                    anchor_x: m.right() - 26.0,
                    anchor_y: m.y,
                    corner_flip_x: true,
                    span_x: (m.width * 0.22).clamp(0.0, 76.0),
                    drop_y: 36.0,
                    sprite_w: 16.0,
                    sprite_h: 12.5,
                },
                now_ms,
                reduce_motion,
                z,
            );
        }
        _ => {
            append_modal_ornaments(scene, "ancient-temple", modal_rect, now_ms, reduce_motion);
        }
    }
}

// ---- Individual Ornament Emitters ----

fn push_torch(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    let pulse_p = seeded_step_phase(
        now_ms,
        boot_seed,
        &format!("{id}_glow"),
        450,
        3,
        reduce_motion,
    );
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
    let pixels = if seeded_flame_is_b(now_ms, boot_seed, id, 360, reduce_motion) {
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
    push_led_bank(scene, id, x, y, now_ms, reduce_motion, z);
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

fn push_led_bank(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    scene.push_quad(
        SceneQuad::new(id, "ornament", x, y, 49.0, 14.0, rgb(0x06, 0x0b, 0x14))
            .with_border(rgb(0x1e, 0x3a, 0x5f), 1.0)
            .with_z_layer(z),
    );
    let leds: [(ColorRgba, u64); 4] = [
        (rgb(0xef, 0x44, 0x44), 1_400),
        (rgb(0x22, 0xd3, 0xee), 900),
        (rgb(0xf5, 0x9e, 0x0b), 1_800),
        (rgb(0x4a, 0xde, 0x80), 1_200),
    ];
    let led_z = z.saturating_add(1);
    for (i, (col, period)) in leds.iter().enumerate() {
        let on = seeded_step_phase(
            now_ms,
            boot_seed,
            &format!("{id}_space_led_{i}"),
            *period,
            2,
            reduce_motion,
        ) < 0.5;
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
    bounds: Rect,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let (x, y, width) = (bounds.x, bounds.y, bounds.width);
    let boot_seed = scene.anim_seed;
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
        let b1_on = seeded_step_phase(
            now_ms,
            boot_seed,
            &format!("{id}_garland_bulb_{i}_a"),
            1_300,
            2,
            reduce_motion,
        ) < 0.5;
        let b2_on = seeded_step_phase(
            now_ms,
            boot_seed,
            &format!("{id}_garland_bulb_{i}_b"),
            1_300,
            2,
            reduce_motion,
        ) < 0.5;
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

fn push_keycap_charms(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    let charms: [(Option<&str>, ColorRgba, ColorRgba); 4] = [
        (None, rgb(0xf5, 0x9e, 0x0b), rgb(0x1c, 0x19, 0x17)),
        (Some("O"), rgb(0xfe, 0xf3, 0xc7), rgb(0x29, 0x25, 0x24)),
        (Some("w"), rgb(0xfd, 0xba, 0x74), rgb(0x29, 0x25, 0x24)),
        (Some("O"), rgb(0xfe, 0xf3, 0xc7), rgb(0x29, 0x25, 0x24)),
    ];
    for (i, (label, bg, fg)) in charms.iter().enumerate() {
        let sway = (seeded_linear_phase(
            now_ms,
            boot_seed,
            &format!("{id}_charm_{i}"),
            3_200,
            reduce_motion,
        ) * TAU)
            .sin()
            * 1.5;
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

const KELP_FRAME_COUNT: usize = 8;
const KELP_CANVAS_W: u32 = 22;
const KELP_CANVAS_H: u32 = 48;
const KELP_ROOT_START_Y: i32 = 42;
const KELP_RENDER_W: f64 = 34.0;
const KELP_RENDER_H: f64 = 84.0;
const KELP_ANIM: OrganicAnim = OrganicAnim::new(5_800, 14);

const HAB_KELP_CANVAS_W: u32 = 12;
const HAB_KELP_CANVAS_H: u32 = 24;
const HAB_KELP_ROOT_START_Y: i32 = 20;
const HAB_KELP_ANIM: OrganicAnim = OrganicAnim::new(6_200, 14);

fn kelp_frame_index(
    anim: OrganicAnim,
    now_ms: u64,
    boot_seed: u64,
    id: &str,
    reduce_motion: bool,
) -> usize {
    let seed = derive_anim_seed(boot_seed, id);
    anim.step(now_ms, seed, KELP_FRAME_COUNT as u64, reduce_motion) as usize
}

fn push_kelp(
    scene: &mut RenderScene,
    id: &str,
    pos: (f64, f64, bool),
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let (x, y, flip_x) = pos;
    let frame = kelp_frame_index(KELP_ANIM, now_ms, scene.anim_seed, id, reduce_motion);
    // Center the wider 34px bend canvas on the same rooted anchor as the original 28px box.
    let anchored_x = x - (KELP_RENDER_W - 28.0) * 0.5;
    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(anchored_x, y, KELP_RENDER_W, KELP_RENDER_H),
            KELP_CANVAS_W,
            KELP_CANVAS_H,
            Arc::clone(kelp_sprite(frame)),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OceanCreatureKind {
    Jellyfish,
    BackdropFish,
    HabitatFish,
    Manta,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct OceanCreaturePose {
    x: f64,
    y: f64,
    flip_x: bool,
    frame: usize,
}

fn ocean_creature_pose(
    kind: OceanCreatureKind,
    now_ms: u64,
    seed: u64,
    bounds: Rect,
    reduce_motion: bool,
) -> Option<OceanCreaturePose> {
    if reduce_motion
        || !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.width.is_finite()
        || !bounds.height.is_finite()
    {
        return None;
    }

    let min_h = match kind {
        OceanCreatureKind::HabitatFish => 48.0,
        _ => 80.0,
    };
    if bounds.width < 120.0 || bounds.height < min_h {
        return None;
    }

    let (anim, hidden_frac, frame_ms) = match kind {
        OceanCreatureKind::Jellyfish => (OrganicAnim::new(26_000, 14), 0.58, 650_u64),
        OceanCreatureKind::BackdropFish => (OrganicAnim::new(21_000, 12), 0.60, 320_u64),
        OceanCreatureKind::HabitatFish => (OrganicAnim::new(23_500, 12), 0.62, 340_u64),
        OceanCreatureKind::Manta => (OrganicAnim::new(31_000, 10), 0.65, 780_u64),
    };

    let period = anim.jittered_period_ms(seed).max(1);
    let offset = anim.start_tick_offset_ms(seed);
    let total_ms = now_ms.wrapping_add(offset);
    let parity = splitmix64(seed ^ 0xA5A5_5A5A_4F43_4541) & 1;
    let cycle_idx = (total_ms / period).wrapping_add(parity);
    let phase_ms = total_ms % period;
    let u = (phase_ms as f64) / (period as f64);

    if u < hidden_frac {
        return None;
    }

    let progress = ((u - hidden_frac) / (1.0 - hidden_frac)).clamp(0.0, 1.0);
    let frame = ((phase_ms / frame_ms) as usize) % 2;
    let lane_u =
        ((splitmix64(seed ^ cycle_idx.wrapping_mul(0x9E37_79B9_7F4A_7C15)) % 101) as f64) / 100.0;
    let even_cycle = cycle_idx.is_multiple_of(2);

    let (x, y, flip_x) = match kind {
        OceanCreatureKind::Jellyfish => {
            let margin = (bounds.width * 0.04).clamp(8.0, 44.0);
            let sway_amp = (bounds.width * 0.014).clamp(6.0, 14.0);
            let base_x = if even_cycle {
                bounds.x + margin
            } else {
                (bounds.right() - 20.0 - margin).max(bounds.x)
            };
            let x = base_x + (progress * 2.0 * TAU).sin() * sway_amp;
            let start_y = bounds.bottom() + 4.0;
            let end_y = bounds.y - 28.0;
            let y = start_y + (end_y - start_y) * progress;
            (x, y, !even_cycle)
        }
        OceanCreatureKind::BackdropFish => {
            let travel = if even_cycle { progress } else { 1.0 - progress };
            let x = (bounds.x - 20.0) + (bounds.width + 24.0) * travel;
            let min_y = bounds.y + bounds.height * 0.34;
            let max_y = bounds.y + bounds.height * 0.78;
            let lane_y = min_y + (max_y - min_y) * lane_u;
            let y = lane_y + (progress * 3.0 * TAU).sin() * 10.0;
            (x, y, !even_cycle)
        }
        OceanCreatureKind::HabitatFish => {
            let travel = if even_cycle { progress } else { 1.0 - progress };
            let min_x = bounds.x + 12.0;
            let max_x = (bounds.right() - 27.0).max(min_x);
            let x = min_x + (max_x - min_x) * travel;
            let min_y = bounds.y + 10.0;
            let max_y = (bounds.bottom() - 44.0).max(min_y);
            let lane_y = min_y + (max_y - min_y) * lane_u;
            let y = (lane_y + (progress * 2.5 * TAU).sin() * 3.0)
                .clamp(bounds.y + 4.0, (bounds.bottom() - 32.0).max(bounds.y + 4.0));
            (x, y, !even_cycle)
        }
        OceanCreatureKind::Manta => {
            let travel = if even_cycle { progress } else { 1.0 - progress };
            let x = (bounds.x - 28.0) + (bounds.width + 32.0) * travel;
            let min_y = bounds.y + bounds.height * 0.08;
            let max_y = bounds.y + bounds.height * 0.28;
            let lane_y = min_y + (max_y - min_y) * lane_u;
            let y = lane_y + (progress * 1.5 * TAU).sin() * 7.0;
            (x, y, !even_cycle)
        }
    };

    Some(OceanCreaturePose {
        x,
        y,
        flip_x,
        frame,
    })
}

fn append_deep_ocean_backdrop_creatures(
    scene: &mut RenderScene,
    bounds: Rect,
    now_ms: u64,
    reduce_motion: bool,
) {
    let boot_seed = scene.anim_seed;

    let jelly_seed = derive_anim_seed(boot_seed, "bg_ocean_jellyfish");
    if let Some(pose) = ocean_creature_pose(
        OceanCreatureKind::Jellyfish,
        now_ms,
        jelly_seed,
        bounds,
        reduce_motion,
    ) {
        scene.push_glow(SceneGlow::new(
            "bg_ocean_jellyfish_glow",
            pose.x + 10.0,
            pose.y + 8.0,
            20.0,
            [
                rgba(0x5e, 0xea, 0xd4, 34),
                rgba(0xc0, 0x84, 0xfc, 14),
                rgba(0xc0, 0x84, 0xfc, 0),
            ],
            Z_BACKDROP,
        ));
        scene.push_sprite(
            SceneSprite::new(
                "bg_ocean_jellyfish",
                Rect::new(pose.x, pose.y, 20.0, 24.0),
                10,
                12,
                Arc::clone(ocean_jellyfish_sprite(pose.frame)),
            )
            .with_flip_x(pose.flip_x)
            .with_z_layer(Z_BACKDROP),
        );
    }

    let fish_seed = derive_anim_seed(boot_seed, "bg_ocean_fish");
    if let Some(pose) = ocean_creature_pose(
        OceanCreatureKind::BackdropFish,
        now_ms,
        fish_seed,
        bounds,
        reduce_motion,
    ) {
        scene.push_sprite(
            SceneSprite::new(
                "bg_ocean_fish",
                Rect::new(pose.x, pose.y, 20.0, 12.0),
                10,
                6,
                Arc::clone(ocean_fish_sprite(pose.frame)),
            )
            .with_flip_x(pose.flip_x)
            .with_z_layer(Z_BACKDROP),
        );
    }

    let manta_seed = derive_anim_seed(boot_seed, "bg_ocean_manta");
    if let Some(pose) = ocean_creature_pose(
        OceanCreatureKind::Manta,
        now_ms,
        manta_seed,
        bounds,
        reduce_motion,
    ) {
        scene.push_sprite(
            SceneSprite::new(
                "bg_ocean_manta",
                Rect::new(pose.x, pose.y, 28.0, 16.0),
                14,
                8,
                Arc::clone(ocean_manta_sprite(pose.frame)),
            )
            .with_flip_x(pose.flip_x)
            .with_z_layer(Z_BACKDROP),
        );
    }
}

fn push_deep_ocean_habitat_fish(
    scene: &mut RenderScene,
    stage_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let seed = derive_anim_seed(scene.anim_seed, "hab_ocean_fish");
    if let Some(pose) = ocean_creature_pose(
        OceanCreatureKind::HabitatFish,
        now_ms,
        seed,
        stage_rect,
        reduce_motion,
    ) {
        scene.push_sprite(
            SceneSprite::new(
                "hab_ocean_fish",
                Rect::new(pose.x, pose.y, 15.0, 9.0),
                10,
                6,
                Arc::clone(ocean_fish_sprite(pose.frame)),
            )
            .with_flip_x(pose.flip_x)
            .with_z_layer(z),
        );
    }
}

fn push_coral_cluster(
    scene: &mut RenderScene,
    id: &str,
    pos: (f64, f64, bool),
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let (x, y, flip_x) = pos;
    let phase = seeded_step_phase(now_ms, scene.anim_seed, id, 2_200, 6, reduce_motion);
    let wave = 0.5 + 0.5 * (phase * std::f64::consts::TAU).sin();
    let pulse = (22.0 + wave * 42.0).round() as u8;
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + 24.0,
        y + 18.0,
        24.0,
        [
            rgba(0xfb, 0x71, 0x85, pulse),
            rgba(0xf4, 0x3f, 0x5e, pulse / 2),
            rgba(0xf4, 0x3f, 0x5e, 0),
        ],
        z,
    ));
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

fn push_sonar_beacon(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let p = seeded_step_phase(now_ms, scene.anim_seed, id, 2_000, 6, reduce_motion);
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

fn push_lantern(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let sway =
        (seeded_linear_phase(now_ms, scene.anim_seed, id, 3_400, reduce_motion) * TAU).sin() * 2.0;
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

fn push_sakura_gutter_petals(
    scene: &mut RenderScene,
    frames: PrimaryFrameRects,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    let top = frames.top_bar;
    let left = frames.left_rail;
    let main = frames.main_term;
    let p0 = (seeded_linear_phase(now_ms, boot_seed, "gutter_petal_0", 5_600, reduce_motion) * TAU)
        .sin()
        * 2.5;
    let p1 = (seeded_linear_phase(now_ms, boot_seed, "gutter_petal_1", 6_400, reduce_motion) * TAU)
        .sin()
        * 2.5;
    let p2 = (seeded_linear_phase(now_ms, boot_seed, "gutter_petal_2", 5_200, reduce_motion) * TAU)
        .sin()
        * 2.0;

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

fn push_arcade_hud(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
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
    let led_on = seeded_step_phase(
        now_ms,
        boot_seed,
        &format!("{id}_led"),
        1_200,
        2,
        reduce_motion,
    ) < 0.5;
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
    placement: (f64, f64, bool),
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let (x, y, flip_x) = placement;
    let pulse = 0.78
        + 0.22
            * ((seeded_linear_phase(now_ms, scene.anim_seed, id, 1_800, reduce_motion) * TAU)
                .sin()
                * 0.5
                + 0.5);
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

fn push_forest_roots(
    scene: &mut RenderScene,
    id: &str,
    pos: (f64, f64, bool),
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let (x, y, flip_x) = pos;
    let phase = seeded_step_phase(now_ms, scene.anim_seed, id, 2_600, 6, reduce_motion);
    let wave = 0.5 + 0.5 * (phase * std::f64::consts::TAU).sin();
    let pulse = (18.0 + wave * 38.0).round() as u8;
    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + 9.0,
        y + 42.0,
        18.0,
        [
            rgba(0xa3, 0xe6, 0x35, pulse),
            rgba(0x4a, 0xde, 0x80, pulse / 2),
            rgba(0x4a, 0xde, 0x80, 0),
        ],
        z,
    ));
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
    bounds: Rect,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let (x, y, width) = (bounds.x, bounds.y, bounds.width);
    let boot_seed = scene.anim_seed;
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
        let on = seeded_step_phase(
            now_ms,
            boot_seed,
            &format!("{id}_star_{i}"),
            1_200,
            2,
            reduce_motion,
        ) < 0.5;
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

fn push_sparkler(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    let pulse = 0.78
        + 0.22
            * seeded_step_phase(
                now_ms,
                boot_seed,
                &format!("{id}_glow"),
                380,
                3,
                reduce_motion,
            );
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
    let pixels = if seeded_flame_is_b(now_ms, boot_seed, id, 360, reduce_motion) {
        sparkler_b_sprite()
    } else {
        sparkler_a_sprite()
    };
    scene.push_sprite(
        SceneSprite::new(id, Rect::new(x, y, 26.0, 38.0), 14, 20, Arc::clone(pixels))
            .with_z_layer(z),
    );
}

fn push_jack_o_lantern(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    let pulse = 0.75
        + 0.25
            * seeded_step_phase(
                now_ms,
                boot_seed,
                &format!("{id}_glow"),
                520,
                3,
                reduce_motion,
            );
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
    let pixels = if seeded_flame_is_b(now_ms, boot_seed, id, 360, reduce_motion) {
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

#[derive(Debug, Clone, Copy, PartialEq)]
struct SpiderPose {
    dx: f64,
    dy: f64,
    frame: usize,
    flip_x: bool,
    silk_len: f64,
}

#[derive(Debug, Clone, Copy)]
struct RoamingSpiderSpec {
    anchor_x: f64,
    anchor_y: f64,
    corner_flip_x: bool,
    span_x: f64,
    drop_y: f64,
    sprite_w: f64,
    sprite_h: f64,
}

fn smoothstep(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

fn roaming_spider_pose(
    now_ms: u64,
    seed: u64,
    span_x: f64,
    drop_y: f64,
    reduce_motion: bool,
) -> SpiderPose {
    let span_x = if span_x.is_finite() {
        span_x.max(0.0)
    } else {
        0.0
    };
    let drop_y = if drop_y.is_finite() {
        drop_y.max(0.0)
    } else {
        0.0
    };
    let rest_silk = drop_y.min(10.0);

    if reduce_motion {
        return SpiderPose {
            dx: 0.0,
            dy: 0.0,
            frame: 0,
            flip_x: false,
            silk_len: rest_silk,
        };
    }

    // ~14-20s cycle length varied per seed so corner spiders act independently.
    let anim = OrganicAnim::new(17_000, 18);
    let period = anim.jittered_period_ms(seed).max(1);
    let offset = anim.start_tick_offset_ms(seed);
    let total_ms = now_ms.wrapping_add(offset);
    let parity = splitmix64(seed ^ 0xA5A5_5A5A_1234_5678) & 1;
    let cycle_idx = (total_ms / period).wrapping_add(parity);
    let phase_ms = total_ms % period;
    let u = (phase_ms as f64) / (period as f64);

    // Dwell (~55% of cycle): calmly tucked in corner cobweb with occasional leg twitch.
    if u < 0.55 {
        let twitch = (0.22..0.25).contains(&u) || (0.46..0.49).contains(&u);
        let frame = if twitch {
            ((phase_ms / 180) as usize) % 2
        } else {
            0
        };
        return SpiderPose {
            dx: 0.0,
            dy: 0.0,
            frame,
            flip_x: false,
            silk_len: rest_silk,
        };
    }

    let t = ((u - 0.55) / 0.45).clamp(0.0, 1.0);
    if cycle_idx.is_multiple_of(2) || span_x < 1.0 {
        // Action A (even cycles): slow silk rappel, pause with leg wiggle, smooth climb back.
        let (dy, frame) = if t < 0.35 {
            (
                drop_y * smoothstep(t / 0.35),
                ((phase_ms / 180) as usize) % 2,
            )
        } else if t < 0.65 {
            (drop_y, ((phase_ms / 140) as usize) % 2)
        } else {
            (
                drop_y * (1.0 - smoothstep((t - 0.65) / 0.35)),
                ((phase_ms / 150) as usize) % 2,
            )
        };
        SpiderPose {
            dx: 0.0,
            dy,
            frame,
            flip_x: false,
            silk_len: rest_silk + dy,
        }
    } else {
        // Action B (odd cycles): horizontal edge scuttle (~110ms/step), brief peek, flipped return.
        let (dx, frame, flip_x) = if t < 0.40 {
            (
                span_x * smoothstep(t / 0.40),
                ((phase_ms / 110) as usize) % 2,
                false,
            )
        } else if t < 0.60 {
            (span_x, 0, t >= 0.52)
        } else {
            (
                span_x * (1.0 - smoothstep((t - 0.60) / 0.40)),
                ((phase_ms / 110) as usize) % 2,
                true,
            )
        };
        let mount = smoothstep((dx / 12.0).min(1.0));
        SpiderPose {
            dx,
            dy: 0.0,
            frame,
            flip_x,
            silk_len: rest_silk * (1.0 - mount),
        }
    }
}

fn push_roaming_spider(
    scene: &mut RenderScene,
    id: &str,
    spec: RoamingSpiderSpec,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let seed = derive_anim_seed(scene.anim_seed, id);
    let pose = roaming_spider_pose(now_ms, seed, spec.span_x, spec.drop_y, reduce_motion);
    let dir = if spec.corner_flip_x { -1.0 } else { 1.0 };
    let spider_cx = spec.anchor_x + dir * pose.dx;
    let spider_top_y = spec.anchor_y + pose.silk_len;

    if pose.silk_len >= 1.0 {
        let silk_alpha = if reduce_motion {
            88
        } else {
            let shimmer =
                (seeded_linear_phase(now_ms, scene.anim_seed, &format!("{id}_silk"), 1_400, false)
                    * TAU)
                    .sin()
                    * 16.0;
            (88.0 + shimmer).round().clamp(64.0, 112.0) as u8
        };
        // Extend 1 sprite-pixel into the 9x7 body (row y=1) so the thread attaches cleanly.
        let silk_h = pose.silk_len + spec.sprite_h / 7.0;
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_silk"),
                "decoration",
                spec.anchor_x.round(),
                spec.anchor_y,
                1.0,
                silk_h,
                rgba(226, 232, 240, silk_alpha),
            )
            .with_z_layer(z),
        );
    }

    scene.push_sprite(
        SceneSprite::new(
            id,
            Rect::new(
                spider_cx - spec.sprite_w * 0.5,
                spider_top_y,
                spec.sprite_w,
                spec.sprite_h,
            ),
            9,
            7,
            Arc::clone(halloween_spider_sprite(pose.frame)),
        )
        .with_flip_x(spec.corner_flip_x ^ pose.flip_x)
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
    append_habitat_room_scene_with_props(
        scene,
        biome_id,
        stage_rect,
        now_ms,
        reduce_motion,
        super::HabitatPropRenderState::default(),
    );
}

/// Renders the habitat diorama while projecting active Prop FSM states into left/right prop
/// animation cadence and accent glows (`OwO-Workshop/owo-core-v2#148`).
pub fn append_habitat_room_scene_with_props(
    scene: &mut RenderScene,
    biome_id: &str,
    stage_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
    props: super::HabitatPropRenderState,
) {
    let boot_seed = scene.anim_seed;
    let z = Z_PANEL;
    let left_period = if props.left_active {
        140
    } else if biome_id == "deep-ocean" {
        1_800
    } else {
        360
    };
    let right_period = if props.right_active { 140 } else { 360 };
    let alt_left = if props.left_active && reduce_motion {
        true
    } else {
        seeded_flame_is_b(now_ms, boot_seed, "hab_prop_left", left_period, reduce_motion)
    };
    let alt_right = if props.right_active && reduce_motion {
        true
    } else {
        seeded_flame_is_b(
            now_ms,
            boot_seed,
            "hab_prop_right",
            right_period,
            reduce_motion,
        )
    };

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

    if biome_id == "deep-ocean" && stage_rect.width >= 120.0 {
        let kelp_y = stage_rect.bottom() - 52.0;
        for (id, x, flip_x) in [
            ("hab_ocean_kelp_l", stage_rect.x + 42.0, false),
            ("hab_ocean_kelp_r", stage_rect.right() - 60.0, true),
        ] {
            let frame = kelp_frame_index(HAB_KELP_ANIM, now_ms, boot_seed, id, reduce_motion);
            scene.push_sprite(
                SceneSprite::new(
                    id,
                    Rect::new(x, kelp_y, 18.0, 36.0),
                    HAB_KELP_CANVAS_W,
                    HAB_KELP_CANVAS_H,
                    Arc::clone(mini_kelp_sprite(frame)),
                )
                .with_flip_x(flip_x)
                .with_z_layer(z),
            );
        }
        push_deep_ocean_habitat_fish(scene, stage_rect, now_ms, reduce_motion, z);
    }

    // Left & right 32x40 pixel-art props (`left: 8, bottom: 16` and `right: 8, bottom: 16`).
    let prop_y = stage_rect.bottom() - 56.0;
    let left_x = stage_rect.x + 8.0;
    let right_x = stage_rect.right() - 40.0;
    let (left_px, _) = habitat_prop_sprites(biome_id, alt_left);
    let (_, right_px) = habitat_prop_sprites(biome_id, alt_right);
    let pal = room_palette(biome_id);

    if props.left_active {
        scene.push_glow(SceneGlow::new(
            "hab_prop_left_glow",
            left_x + 16.0,
            prop_y + 18.0,
            24.0,
            [
                ColorRgba::rgba(pal.acc.r, pal.acc.g, pal.acc.b, 112),
                ColorRgba::rgba(pal.acc.r, pal.acc.g, pal.acc.b, 44),
                ColorRgba::rgba(pal.acc.r, pal.acc.g, pal.acc.b, 0),
            ],
            z,
        ));
    }
    if props.right_active {
        scene.push_glow(SceneGlow::new(
            "hab_prop_right_glow",
            right_x + 16.0,
            prop_y + 18.0,
            24.0,
            [
                ColorRgba::rgba(pal.sub.r, pal.sub.g, pal.sub.b, 112),
                ColorRgba::rgba(pal.sub.r, pal.sub.g, pal.sub.b, 44),
                ColorRgba::rgba(pal.sub.r, pal.sub.g, pal.sub.b, 0),
            ],
            z,
        ));
    }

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

    if biome_id == "halloween" {
        scene.push_sprite(
            SceneSprite::new(
                "hab_hw_web",
                Rect::new(stage_rect.right() - 22.0, stage_rect.y, 22.0, 22.0),
                24,
                24,
                Arc::clone(spiderweb_corner_sprite()),
            )
            .with_flip_x(true)
            .with_z_layer(z),
        );
        push_roaming_spider(
            scene,
            "hab_hw_spider",
            RoamingSpiderSpec {
                anchor_x: stage_rect.right() - 14.0,
                anchor_y: stage_rect.y + 1.0,
                corner_flip_x: true,
                span_x: (stage_rect.width * 0.14).clamp(0.0, 36.0),
                drop_y: (stage_rect.height * 0.26).clamp(0.0, 24.0),
                sprite_w: 13.5,
                sprite_h: 10.5,
            },
            now_ms,
            reduce_motion,
            z,
        );
    }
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
    let boot_seed = scene.anim_seed;
    let p = room_palette(biome_id);
    let bg_pixels = helper_hallway_sprite(biome_id);

    let z = crate::render_target::Z_MODAL;
    scene.push_sprite(
        SceneSprite::new("helper_hallway_bg", hallway_rect, 300, 44, bg_pixels).with_z_layer(z),
    );

    // Soft sconce glow halos above the hallway backdrop sprite (`z + 1`).
    let glow_z = z.saturating_add(1);
    for (i, cx) in [39.5f64, 111.5, 211.5, 283.5].iter().enumerate() {
        let pulse = 0.85
            + 0.15
                * seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("helper_sconce_{i}"),
                    600,
                    3,
                    reduce_motion,
                );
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

fn kelp_frame_phase(frame: usize) -> f64 {
    // Phase offset 1.45 rad places frame 0 in a balanced upright rest pose for reduce_motion.
    ((frame % KELP_FRAME_COUNT) as f64 / KELP_FRAME_COUNT as f64) * TAU + 1.45
}

fn kelp_bend_x(h: f64, frame_phase: f64, amplitude: f64) -> i32 {
    if h <= 0.0 {
        return 0;
    }
    ((frame_phase - h * 1.45).sin() * (amplitude * h.powf(1.35))).round() as i32
}

fn render_kelp_frame(frame: usize) -> Arc<Vec<u8>> {
    let mut c = PixelCanvas::new(KELP_CANVAS_W, KELP_CANVAS_H);
    let base_x = 10i32;
    let phase = kelp_frame_phase(frame);
    let stalk_span = f64::from(KELP_ROOT_START_Y - 4);

    // Strictly rooted lower stem (y = 42..48) stays fixed at base_x across all frames.
    c.rect(
        base_x,
        KELP_ROOT_START_Y,
        2,
        (KELP_CANVAS_H as i32) - KELP_ROOT_START_Y,
        rgb(0x11, 0x5e, 0x59),
    );

    // Progressive S-wave bending stalk (y = 4..42) plus buoyant crown tip at y = 3.
    let tip_x = base_x + kelp_bend_x(1.0, phase, 3.6);
    c.rect(tip_x, 3, 2, 1, rgb(0x2d, 0xd4, 0xbf));
    for y in 4..KELP_ROOT_START_Y {
        let h = f64::from(KELP_ROOT_START_Y - y) / stalk_span;
        let sx = base_x + kelp_bend_x(h, phase, 3.6);
        let stalk_col = if y < 14 {
            rgb(0x0d, 0x94, 0x88)
        } else if y < 26 {
            rgb(0x0f, 0x76, 0x6e)
        } else if y < 38 {
            rgb(0x0d, 0x94, 0x88)
        } else {
            rgb(0x11, 0x5e, 0x59)
        };
        c.rect(sx, y, 2, 1, stalk_col);
    }

    // Alternating fronds trailing 0.55 rad behind their stalk row so leaves curl in the current.
    let fronds: [(i32, bool, ColorRgba, Option<ColorRgba>); 5] = [
        (8, false, rgb(0x2d, 0xd4, 0xbf), Some(rgb(0xcc, 0xfb, 0xf1))),
        (15, true, rgb(0x14, 0xb8, 0xa6), Some(rgb(0x5e, 0xea, 0xd4))),
        (22, false, rgb(0x5e, 0xea, 0xd4), Some(rgb(0xcc, 0xfb, 0xf1))),
        (29, true, rgb(0x2d, 0xd4, 0xbf), Some(rgb(0xcc, 0xfb, 0xf1))),
        (36, false, rgb(0x14, 0xb8, 0xa6), None),
    ];
    for (fy, on_right, leaf_col, hi_col) in fronds {
        let h = f64::from(KELP_ROOT_START_Y - fy) / stalk_span;
        let sx = base_x + kelp_bend_x(h, phase, 3.6);
        let trail = (phase - h * 1.45 - 0.55).sin();
        let tip_dy = (trail * 1.1).round() as i32;
        let curl = (trail * 0.7).round().clamp(-1.0, 1.0) as i32;
        if on_right {
            c.rect(sx + 2, fy, 2, 3, leaf_col);
            if curl > 0 {
                c.rect(sx + 4, fy + tip_dy, 3, 2, leaf_col);
            } else {
                c.rect(sx + 4 + curl, fy + tip_dy, 2, 2, leaf_col);
            }
            if let Some(hi) = hi_col {
                c.rect(sx + 3, fy + 1, 2, 1, hi);
            }
        } else {
            c.rect(sx - 2, fy, 2, 3, leaf_col);
            if curl < 0 {
                c.rect(sx - 5, fy + tip_dy, 3, 2, leaf_col);
            } else {
                c.rect(sx - 4 + curl, fy + tip_dy, 2, 2, leaf_col);
            }
            if let Some(hi) = hi_col {
                c.rect(sx - 3, fy + 1, 2, 1, hi);
            }
        }
    }

    c.into_arc()
}

fn kelp_sprite(frame: usize) -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<[Arc<Vec<u8>>; KELP_FRAME_COUNT]> = OnceLock::new();
    let frames = CACHE.get_or_init(|| std::array::from_fn(render_kelp_frame));
    &frames[frame % KELP_FRAME_COUNT]
}

fn render_mini_kelp_frame(frame: usize) -> Arc<Vec<u8>> {
    let mut c = PixelCanvas::new(HAB_KELP_CANVAS_W, HAB_KELP_CANVAS_H);
    let base_x = 5i32;
    let phase = kelp_frame_phase(frame);
    let stalk_span = f64::from(HAB_KELP_ROOT_START_Y - 3);

    // Strictly rooted seafloor stem (y = 20..24).
    c.rect(
        base_x,
        HAB_KELP_ROOT_START_Y,
        2,
        (HAB_KELP_CANVAS_H as i32) - HAB_KELP_ROOT_START_Y,
        rgb(0x11, 0x5e, 0x59),
    );

    let tip_x = base_x + kelp_bend_x(1.0, phase, 2.2);
    c.rect(tip_x, 2, 2, 1, rgb(0x2d, 0xd4, 0xbf));
    for y in 3..HAB_KELP_ROOT_START_Y {
        let h = f64::from(HAB_KELP_ROOT_START_Y - y) / stalk_span;
        let sx = base_x + kelp_bend_x(h, phase, 2.2);
        let stalk_col = if y < 10 {
            rgb(0x0d, 0x94, 0x88)
        } else if y < 16 {
            rgb(0x0f, 0x76, 0x6e)
        } else {
            rgb(0x11, 0x5e, 0x59)
        };
        c.rect(sx, y, 2, 1, stalk_col);
    }

    for (fy, on_right, leaf_col, hi_col) in [
        (6, false, rgb(0x2d, 0xd4, 0xbf), Some(rgb(0x5e, 0xea, 0xd4))),
        (11, true, rgb(0x14, 0xb8, 0xa6), None),
        (15, false, rgb(0x2d, 0xd4, 0xbf), None),
    ] {
        let h = f64::from(HAB_KELP_ROOT_START_Y - fy) / stalk_span;
        let sx = base_x + kelp_bend_x(h, phase, 2.2);
        let trail = (phase - h * 1.45 - 0.55).sin();
        let tip_dy = (trail * 0.8).round() as i32;
        if on_right {
            c.rect(sx + 2, fy + tip_dy, 2, 2, leaf_col);
        } else {
            c.rect(sx - 2, fy + tip_dy, 2, 2, leaf_col);
            if let Some(hi) = hi_col {
                c.rect(sx - 1, fy + tip_dy, 1, 1, hi);
            }
        }
    }

    c.into_arc()
}

fn mini_kelp_sprite(frame: usize) -> &'static Arc<Vec<u8>> {
    static CACHE: OnceLock<[Arc<Vec<u8>>; KELP_FRAME_COUNT]> = OnceLock::new();
    let frames = CACHE.get_or_init(|| std::array::from_fn(render_mini_kelp_frame));
    &frames[frame % KELP_FRAME_COUNT]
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

fn draw_pixel_rows(c: &mut PixelCanvas, rows: &[&[u8]], palette: impl Fn(u8) -> Option<ColorRgba>) {
    for (y, row) in rows.iter().enumerate() {
        for (x, &ch) in row.iter().enumerate() {
            if let Some(col) = palette(ch) {
                c.rect(x as i32, y as i32, 1, 1, col);
            }
        }
    }
}

fn ocean_jellyfish_sprite(frame: usize) -> &'static Arc<Vec<u8>> {
    static FRAMES: OnceLock<[Arc<Vec<u8>>; 2]> = OnceLock::new();
    let sprites = FRAMES.get_or_init(|| {
        let palette = |ch: u8| match ch {
            b'e' => Some(rgba(0x2d, 0xd4, 0xbf, 185)),
            b'b' => Some(rgba(0x5e, 0xea, 0xd4, 195)),
            b'l' => Some(rgba(0xc0, 0x84, 0xfc, 180)),
            b's' => Some(rgba(0x38, 0xbd, 0xf8, 175)),
            b'c' => Some(rgba(0xe0, 0xf2, 0xfe, 225)),
            b'h' => Some(rgba(0x5e, 0xea, 0xd4, 155)),
            b'm' => Some(rgba(0xc0, 0x84, 0xfc, 130)),
            b't' => Some(rgba(0x38, 0xbd, 0xf8, 105)),
            _ => None,
        };
        let frame0: [&[u8]; 12] = [
            b"...eeee...",
            b"..bcccbb..",
            b".bccbbllb.",
            b".sslcclss.",
            b".elelelel.",
            b"..h.h.h.h.",
            b"..h.h.h.h.",
            b".m.m...m.m",
            b".m.m...m.m",
            b"..t.t.t.t.",
            b"..t.t.t...",
            b"...t...t..",
        ];
        let frame1: [&[u8]; 12] = [
            b"...bccb...",
            b"..bccbbl..",
            b"..slccls..",
            b"..bbllbb..",
            b"..eeeeee..",
            b"...eeee...",
            b"..h.h.h.h.",
            b"...h.h.h..",
            b"..m.m.m.m.",
            b"..mm...m..",
            b".t..t.t...",
            b"....tt....",
        ];
        let build = |rows: &[&[u8]]| {
            let mut c = PixelCanvas::new(10, 12);
            draw_pixel_rows(&mut c, rows, palette);
            c.into_arc()
        };
        [build(&frame0), build(&frame1)]
    });
    &sprites[frame % 2]
}

fn ocean_fish_sprite(frame: usize) -> &'static Arc<Vec<u8>> {
    static FRAMES: OnceLock<[Arc<Vec<u8>>; 2]> = OnceLock::new();
    let sprites = FRAMES.get_or_init(|| {
        let palette = |ch: u8| match ch {
            b'r' => Some(rgba(0xfb, 0x71, 0x85, 225)),
            b'g' => Some(rgba(0xe0, 0xf2, 0xfe, 220)),
            b'a' => Some(rgba(0x5e, 0xea, 0xd4, 215)),
            b'f' => Some(rgba(0x2d, 0xd4, 0xbf, 200)),
            b'e' => Some(rgba(0x0f, 0x76, 0x6e, 240)),
            _ => None,
        };
        let frame0: [&[u8]; 6] = [
            b".....aa...",
            b"af..rggr..",
            b".frrrarerr",
            b".frrrarrrr",
            b"af..rrrr..",
            b".....aa...",
        ];
        let frame1: [&[u8]; 6] = [
            b".....aa...",
            b"af..rggr..",
            b"afrrrarerr",
            b".frrrarrrr",
            b"....rrrr..",
            b".....aa...",
        ];
        let build = |rows: &[&[u8]]| {
            let mut c = PixelCanvas::new(10, 6);
            draw_pixel_rows(&mut c, rows, palette);
            c.into_arc()
        };
        [build(&frame0), build(&frame1)]
    });
    &sprites[frame % 2]
}

fn ocean_manta_sprite(frame: usize) -> &'static Arc<Vec<u8>> {
    static FRAMES: OnceLock<[Arc<Vec<u8>>; 2]> = OnceLock::new();
    let sprites = FRAMES.get_or_init(|| {
        let palette = |ch: u8| match ch {
            b'd' => Some(rgba(0x0f, 0x76, 0x6e, 140)),
            b'm' => Some(rgba(0x2d, 0xd4, 0xbf, 150)),
            b'g' => Some(rgba(0x5e, 0xea, 0xd4, 130)),
            b't' => Some(rgba(0x0f, 0x76, 0x6e, 115)),
            _ => None,
        };
        let frame0: [&[u8]; 8] = [
            b".......mm.....",
            b".......ddm....",
            b"......dddd.mm.",
            b"t....ddmggdd..",
            b".ttttddmmmdd..",
            b"......dddd.mm.",
            b".......ddm....",
            b".......mm.....",
        ];
        let frame1: [&[u8]; 8] = [
            b"..............",
            b"......mmm.....",
            b"......dddd.mm.",
            b".....ddmggdd..",
            b"..tttddmmmdd..",
            b"tt....dddd.mm.",
            b"......mmm.....",
            b"..............",
        ];
        let build = |rows: &[&[u8]]| {
            let mut c = PixelCanvas::new(14, 8);
            draw_pixel_rows(&mut c, rows, palette);
            c.into_arc()
        };
        [build(&frame0), build(&frame1)]
    });
    &sprites[frame % 2]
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
        c.rect(1, 17, 14, 1, rgba(226, 232, 240, 48));
        c.rect(17, 1, 1, 14, rgba(226, 232, 240, 48));
        // Subtle gossamer dewdrop glints on web intersections.
        c.rect(6, 6, 1, 1, rgba(248, 250, 252, 180));
        c.rect(12, 12, 1, 1, rgba(248, 250, 252, 150));
        c.into_arc()
    })
}

fn halloween_spider_sprite(frame: usize) -> &'static Arc<Vec<u8>> {
    static FRAMES: OnceLock<[Arc<Vec<u8>>; 2]> = OnceLock::new();
    let sprites = FRAMES.get_or_init(|| {
        let body = rgb(0x1e, 0x1b, 0x4b);
        let highlight = rgb(0x31, 0x2e, 0x81);
        let leg = rgb(0xa8, 0x55, 0xf7);
        let eye = rgb(0xfb, 0x92, 0x3c);

        let draw_side = |c: &mut PixelCanvas, right: bool, stance_a: bool| {
            let px = |x: i32| if right { 8 - x } else { x };
            let pts: [(i32, i32); 8] = if stance_a {
                [(0, 0), (1, 1), (0, 2), (1, 2), (0, 4), (1, 4), (1, 6), (2, 5)]
            } else {
                [(0, 1), (1, 1), (0, 3), (1, 3), (0, 5), (1, 4), (2, 6), (2, 5)]
            };
            for (lx, ly) in pts {
                c.rect(px(lx), ly, 1, 1, leg);
            }
        };

        let build_frame = |alt: bool| {
            let mut c = PixelCanvas::new(9, 7);
            draw_side(&mut c, false, !alt);
            draw_side(&mut c, true, alt);
            c.rect(3, 1, 3, 5, body);
            c.rect(2, 2, 5, 2, body);
            c.rect(4, 2, 1, 1, highlight);
            c.rect(3, 4, 1, 1, eye);
            c.rect(5, 4, 1, 1, eye);
            c.into_arc()
        };

        [build_frame(false), build_frame(true)]
    });
    &sprites[frame % 2]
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

pub fn habitat_prop_sprites(biome_id: &str, alt: bool) -> (Arc<Vec<u8>>, Arc<Vec<u8>>) {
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
            // Left: Brass Desk Lamp (warm shade pulse on alt).
            l.rect(5, 3, 7, 3, rgb(0xd9, 0x77, 0x06));
            l.rect(4, 6, 9, 2, rgb(0xf5, 0x9e, 0x0b));
            l.rect(
                5,
                8,
                7,
                2,
                if alt {
                    rgb(0xff, 0xfb, 0xeb)
                } else {
                    rgb(0xfe, 0xf3, 0xc7)
                },
            );
            l.rect(
                7,
                8,
                3,
                1,
                if alt {
                    rgb(0xff, 0xff, 0xff)
                } else {
                    rgb(0xfd, 0xe6, 0x8a)
                },
            );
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
            // Left: Swaying Kelp (rooted lower stalks fixed, upper stalks & fronds bend on alt).
            let sway = if alt { 1 } else { 0 };
            l.rect(4 + sway, 3, 2, 6, rgb(0x0d, 0x94, 0x88));
            l.rect(4, 9, 2, 11, rgb(0x0d, 0x94, 0x88));
            l.rect(2 + sway, 5, 2, 3, rgb(0x2d, 0xd4, 0xbf));
            l.rect(6 + sway, 8, 2, 3, rgb(0x14, 0xb8, 0xa6));
            l.rect(2, 12, 2, 3, rgb(0x2d, 0xd4, 0xbf));
            l.rect(10 - sway, 6, 2, 6, rgb(0x11, 0x5e, 0x59));
            l.rect(10, 12, 2, 8, rgb(0x11, 0x5e, 0x59));
            l.rect(8 - sway, 9, 2, 3, rgb(0x14, 0xb8, 0xa6));
            l.rect(12 - sway, 13, 2, 3, rgb(0x2d, 0xd4, 0xbf));
            // Right: Glowing Coral Anemone (bioluminescent tip pulse on alt).
            let tip = if alt {
                rgb(0xff, 0xff, 0xff)
            } else {
                rgb(0xff, 0xe4, 0xe6)
            };
            r.rect(4, 15, 8, 5, rgb(0xbe, 0x18, 0x5d));
            r.rect(3, 8, 2, 7, rgb(0xfb, 0x71, 0x85));
            r.rect(6, 6, 2, 9, rgb(0xf4, 0x3f, 0x5e));
            r.rect(9, 7, 2, 8, rgb(0xfb, 0x71, 0x85));
            r.rect(12, 9, 2, 6, rgb(0xfd, 0xa4, 0xaf));
            r.rect(3, if alt { 6 } else { 7 }, 2, 1, tip);
            r.rect(6, 5, 2, 1, tip);
            r.rect(9, if alt { 5 } else { 6 }, 2, 1, tip);
        }
        "sakura-shrine" => {
            // Left: Paper Lantern (warm candle flicker on alt).
            l.rect(5, 2, 6, 2, rgb(0x3f, 0x3f, 0x46));
            l.rect(4, 4, 8, 8, rgb(0xfb, 0x71, 0x85));
            l.rect(
                5,
                5,
                6,
                6,
                if alt {
                    rgb(0xff, 0xfb, 0xeb)
                } else {
                    rgb(0xfe, 0xf0, 0x8a)
                },
            );
            l.rect(
                7,
                if alt { 6 } else { 5 },
                2,
                3,
                if alt {
                    rgb(0xff, 0xff, 0xff)
                } else {
                    rgb(0xfd, 0xe0, 0x47)
                },
            );
            l.rect(4, 7, 8, 1, rgb(0xbe, 0x12, 0x3c));
            l.rect(5, 12, 6, 2, rgb(0x3f, 0x3f, 0x46));
            l.rect(7, 14, 2, 4, rgb(0x71, 0x71, 0x7a));
            l.rect(4, 18, 8, 2, rgb(0x52, 0x52, 0x5b));
            // Right: Blooming Bonsai (drifting blossom petal glint on alt).
            r.rect(3, 4, 6, 4, rgb(0xf4, 0x72, 0xb6));
            r.rect(8, 3, 6, 4, rgb(0xf9, 0xa8, 0xd4));
            r.rect(5, 6, 6, 3, rgb(0xfb, 0xcf, 0xe8));
            r.rect(7, 9, 2, 6, rgb(0x78, 0x35, 0x0f));
            r.rect(5, 11, 3, 2, rgb(0x78, 0x35, 0x0f));
            r.rect(4, 15, 8, 5, rgb(0x44, 0x40, 0x3c));
            r.rect(3, 15, 10, 1, rgb(0x78, 0x71, 0x6c));
            r.rect(
                if alt { 11 } else { 10 },
                if alt { 11 } else { 9 },
                2,
                1,
                rgb(0xfd, 0xf2, 0xf8),
            );
        }
        "cyber-arcade" => {
            // Left: Mini Arcade Cabinet (CRT pixel & LED blink on alt).
            l.rect(3, 2, 10, 18, rgb(0x31, 0x2e, 0x81));
            l.rect(
                4,
                3,
                8,
                2,
                if alt {
                    rgb(0xf0, 0xab, 0xfc)
                } else {
                    rgb(0xe8, 0x79, 0xf9)
                },
            );
            l.rect(4, 6, 8, 6, rgb(0x0f, 0x17, 0x2a));
            l.rect(if alt { 6 } else { 5 }, 7, 3, 2, rgb(0x22, 0xd3, 0xee));
            l.rect(if alt { 8 } else { 9 }, 9, 2, 2, rgb(0xfa, 0xcc, 0x15));
            l.rect(3, 13, 10, 2, rgb(0x4f, 0x46, 0xe5));
            l.rect(
                5,
                13,
                1,
                1,
                if alt {
                    rgb(0x4a, 0xde, 0x80)
                } else {
                    rgb(0xf4, 0x3f, 0x5e)
                },
            );
            l.rect(
                8,
                13,
                2,
                1,
                if alt {
                    rgb(0xf4, 0x3f, 0x5e)
                } else {
                    rgb(0x4a, 0xde, 0x80)
                },
            );
            l.rect(5, 16, 6, 2, rgb(0x1e, 0x1b, 0x4b));
            // Right: Coin Dispenser (marquee pulse & coin glint on alt).
            r.rect(4, 5, 8, 15, rgb(0x4c, 0x1d, 0x95));
            r.rect(
                5,
                6,
                6,
                3,
                if alt {
                    rgb(0xe8, 0x79, 0xf9)
                } else {
                    rgb(0x22, 0xd3, 0xee)
                },
            );
            r.rect(6, 7, 4, 1, rgb(0x0f, 0x17, 0x2a));
            r.rect(6, 11, 4, 3, rgb(0x1e, 0x1b, 0x4b));
            r.rect(
                7,
                12,
                2,
                1,
                if alt {
                    rgb(0xff, 0xff, 0xff)
                } else {
                    rgb(0xfa, 0xcc, 0x15)
                },
            );
            r.rect(5, 16, 6, 2, rgb(0x0f, 0x17, 0x2a));
            r.rect(7, 16, 2, 2, rgb(0xfd, 0xe0, 0x47));
        }
        "enchanted-forest" => {
            // Left: Glowing Mushrooms (bioluminescent spot pulse on alt).
            let spot = if alt {
                rgb(0xff, 0xff, 0xff)
            } else {
                rgb(0xfe, 0xf0, 0x8a)
            };
            l.rect(3, 8, 7, 3, rgb(0x84, 0xcc, 0x16));
            l.rect(2, 10, 9, 2, rgb(0x4a, 0xde, 0x80));
            l.rect(4, 9, 2, 1, spot);
            l.rect(8, 10, 1, 1, spot);
            l.rect(5, 12, 3, 8, rgb(0xfe, 0xf3, 0xc7));
            l.rect(
                10,
                13,
                5,
                2,
                if alt {
                    rgb(0xbe, 0xf2, 0x64)
                } else {
                    rgb(0xa3, 0xe6, 0x35)
                },
            );
            l.rect(11, 15, 2, 5, rgb(0xfd, 0xe6, 0x8a));
            // Right: Fairy Tree Hollow (firefly bob/glow inside hollow on alt).
            r.rect(3, 2, 10, 18, rgb(0x45, 0x1a, 0x03));
            r.rect(4, 3, 8, 17, rgb(0x78, 0x35, 0x0f));
            r.rect(2, 2, 12, 3, rgb(0x3f, 0x62, 0x12));
            r.rect(5, 9, 6, 7, rgb(0x1c, 0x19, 0x17));
            r.rect(
                if alt { 8 } else { 7 },
                if alt { 10 } else { 11 },
                2,
                2,
                if alt {
                    rgb(0xff, 0xff, 0xff)
                } else {
                    rgb(0xfe, 0xf0, 0x8a)
                },
            );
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
            // Right: Festive Flag Post (gentle tail wave on alt).
            let wy = if alt { 1 } else { 0 };
            r.rect(3, 2, 2, 18, rgb(0xcb, 0xd5, 0xe1));
            r.rect(3, 1, 2, 1, rgb(0xfb, 0xbf, 0x24));
            r.rect(5, 3, 4, 4, rgb(0x1d, 0x4e, 0xd8));
            r.rect(6, 4, 1, 1, rgb(0xff, 0xff, 0xff));
            r.rect(7, 5, 1, 1, rgb(0xfe, 0xf0, 0x8a));
            r.rect(9, 3, 3, 1, rgb(0xef, 0x44, 0x44));
            r.rect(12, 3 + wy, 3, 1, rgb(0xef, 0x44, 0x44));
            r.rect(9, 4, 3, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(12, 4 + wy, 3, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(9, 5, 3, 1, rgb(0xef, 0x44, 0x44));
            r.rect(12, 5 + wy, 3, 1, rgb(0xef, 0x44, 0x44));
            r.rect(9, 6, 3, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(12, 6 + wy, 3, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(5, 7, 7, 1, rgb(0xef, 0x44, 0x44));
            r.rect(12, 7 + wy, 3, 1, rgb(0xef, 0x44, 0x44));
            r.rect(5, 8, 7, 1, rgb(0xf8, 0xfa, 0xfc));
            r.rect(12, 8 + wy, 3, 1, rgb(0xf8, 0xfa, 0xfc));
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
            // Right: Haunted Tombstone (spectral cross pulse & floating wisp on alt).
            r.rect(10, 2, 2, 16, rgb(0x3b, 0x07, 0x64));
            r.rect(12, 5, 3, 2, rgb(0x3b, 0x07, 0x64));
            r.rect(8, 6, 2, 2, rgb(0x3b, 0x07, 0x64));
            r.rect(4, 8, 8, 10, rgb(0x64, 0x74, 0x8b));
            r.rect(5, 7, 6, 1, rgb(0x94, 0xa3, 0xb8));
            r.rect(5, 9, 6, 8, rgb(0x47, 0x55, 0x69));
            let rune = if alt {
                rgb(0xd9, 0xf9, 0x9d)
            } else {
                rgb(0xa3, 0xe6, 0x35)
            };
            r.rect(7, 11, 2, 4, rune);
            r.rect(6, 12, 4, 1, rune);
            r.rect(if alt { 6 } else { 5 }, if alt { 4 } else { 5 }, 2, 1, rune);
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
            // Right: Mossy Rune Totem (carved rune glint on alt).
            let rune_hi = if alt {
                rgb(0xff, 0xf7, 0xc2)
            } else {
                rgb(0xfb, 0xbf, 0x24)
            };
            let rune_mid = if alt {
                rgb(0xfd, 0xe0, 0x47)
            } else {
                rgb(0xf5, 0x9e, 0x0b)
            };
            r.rect(4, 2, 8, 16, rgb(0x57, 0x53, 0x4e));
            r.rect(5, 3, 6, 14, rgb(0x44, 0x40, 0x3c));
            r.rect(3, 18, 10, 2, rgb(0x3f, 0x3a, 0x34));
            r.rect(4, 2, 5, 2, rgb(0x65, 0xa3, 0x0d));
            r.rect(4, 4, 2, 2, rgb(0x4d, 0x7c, 0x0f));
            r.rect(6, 6, 4, 1, rune_hi);
            r.rect(7, 7, 2, 4, rune_mid);
            r.rect(6, 11, 4, 1, rune_hi);
            r.rect(9, 14, 3, 2, rgb(0x65, 0xa3, 0x0d));
        }
    }

    (l.into_arc(), r.into_arc())
}

// =========================================================================
// 5. ALL 10 BIOME HOLD-TO-DELETE FX (`delete_fx`, prototype-16.html:6877-7065)
// =========================================================================

/// Canonical nearest-neighbor `delete_fx` pixel canvas dimensions (`prototype-16.html:6880-6881`).
pub const DELETE_FX_WIDTH: u32 = 140;
pub const DELETE_FX_HEIGHT: u32 = 31;

/// Canonical hold-to-delete duration (`1600ms`, matching `HOLD_DELETE_THRESHOLD_MS`).
pub const DELETE_FX_DURATION_MS: u64 = 1_600;

/// Rendered hold-to-delete overlay sprite plus optional border tint and >62% tile shake offsets.
#[derive(Debug, Clone)]
pub struct DeleteFxRender {
    pub sprite: SceneSprite,
    pub border_override: Option<ColorRgba>,
    pub shake_dx: f64,
    pub shake_dy: f64,
}

fn hash_unit(state: u64) -> f64 {
    let mixed = splitmix64(state);
    ((mixed >> 11) as f64) / ((1u64 << 53) as f64)
}

fn shuffled_delete_cells(seed: u64) -> Vec<(i32, i32)> {
    let w = DELETE_FX_WIDTH as i32;
    let h = DELETE_FX_HEIGHT as i32;
    let mut cells = Vec::with_capacity(((w / 3) * (h / 3)) as usize + 32);
    let mut y = 0i32;
    while y < h {
        let mut x = 0i32;
        while x < w {
            cells.push((x, y));
            x += 3;
        }
        y += 3;
    }
    let mut rng = splitmix64(seed ^ 0xD1B5_4A32_D192_ED03);
    for i in (1..cells.len()).rev() {
        rng = splitmix64(rng);
        let j = (rng as usize) % (i + 1);
        cells.swap(i, j);
    }
    cells
}

/// Renders one pure deterministic frame of the `140x31` nearest-neighbor hold-to-delete overlay
/// (`prototype-16.html:6877-7062`) for all 10 Fun biomes plus Boring / `reduce_motion` linear bar.
#[must_use]
pub fn build_delete_fx_overlay(
    session_id: &str,
    biome_id: &str,
    display_mode: DisplayMode,
    reduce_motion: bool,
    elapsed_ms: u64,
    card_rect: Rect,
    seed: u64,
) -> DeleteFxRender {
    let w = DELETE_FX_WIDTH as i32;
    let h = DELETE_FX_HEIGHT as i32;
    let raw_t = ((elapsed_ms as f64) / (DELETE_FX_DURATION_MS as f64)).clamp(0.0, 1.0);
    let t = 1.0 - (1.0 - raw_t).powf(2.5);
    let step_idx = elapsed_ms / 45;
    let mut c = PixelCanvas::new(DELETE_FX_WIDTH, DELETE_FX_HEIGHT);
    let mut border_override = None;
    let mut shake_dx = 0.0;
    let mut shake_dy = 0.0;

    if display_mode == DisplayMode::Boring || reduce_motion {
        // Boring clean-studio & Reduce Motion: static linear red fill + 3px bottom bar, zero shake.
        let fill_w = (raw_t * f64::from(w)).floor() as i32;
        c.rect(0, 0, fill_w, h, rgba(239, 68, 68, 41));
        c.rect(0, h - 3, fill_w, 3, rgb(0xef, 0x44, 0x44));
        border_override = Some(rgb(0xef, 0x44, 0x44));
    } else {
        match biome_id {
            "ancient-temple" => {
                // Powder Fuse & 18 TNT Blocks + sparking yellow/white tip + rising flame sparks.
                let blocks = 18i32;
                let bw = (w - 8) / blocks;
                let filled = (t * f64::from(blocks)).floor() as i32;
                c.rect(
                    0,
                    0,
                    (t * f64::from(w)).floor() as i32,
                    h,
                    rgba(239, 68, 68, 61),
                );
                for i in 0..filled {
                    let col = if i > blocks - 4 {
                        rgb(0xf5, 0x9e, 0x0b)
                    } else {
                        rgb(0xef, 0x44, 0x44)
                    };
                    c.rect(4 + i * bw, h - 6, bw - 2, 4, col);
                }
                let fx_x = 4 + filled * bw;
                let tip_col = if hash_unit(seed ^ step_idx.wrapping_mul(0x9E37)) > 0.5 {
                    rgb(0xfe, 0xf0, 0x8a)
                } else {
                    rgb(0xff, 0xff, 0xff)
                };
                c.rect(fx_x, h - 8, 3, 6, tip_col);
                let start_tick = step_idx.saturating_sub(6);
                for spawn_tick in start_tick..=step_idx {
                    let h0 = seed ^ spawn_tick.wrapping_mul(0x517C_C1B7);
                    if hash_unit(h0) < 0.8 {
                        let age = (step_idx - spawn_tick) as f64;
                        let life = 7.0 - age;
                        if life > 0.0 {
                            let spawn_raw = ((spawn_tick * 45) as f64
                                / (DELETE_FX_DURATION_MS as f64))
                                .clamp(0.0, 1.0);
                            let spawn_t = 1.0 - (1.0 - spawn_raw).powf(2.5);
                            let sx =
                                f64::from(4 + (spawn_t * f64::from(blocks)).floor() as i32 * bw)
                                    + 1.0;
                            let vx = (hash_unit(h0 ^ 1) - 0.5) * 3.0;
                            let vy = -1.5 - hash_unit(h0 ^ 2) * 1.5;
                            let px = (sx + vx * (age + 1.0)).round() as i32;
                            let py = (f64::from(h - 8) + vy * (age + 1.0)).round() as i32;
                            let col = if life > 3.0 {
                                rgb(0xfe, 0xf0, 0x8a)
                            } else {
                                rgb(0xf9, 0x73, 0x16)
                            };
                            c.rect(px, py, 2, 2, col);
                        }
                    }
                }
                if raw_t > 0.72 {
                    shake_dx = ((hash_unit(seed ^ step_idx ^ 17) - 0.5) * 2.0).round();
                    shake_dy = ((hash_unit(seed ^ step_idx ^ 31) - 0.5) * 2.0).round();
                }
            }
            "space" => {
                // Airlock Decompression / CRT Telemetry Tear.
                let bands = (4.0 + t * 14.0).floor() as usize;
                let wash_a = ((0.16 + t * 0.54) * 255.0).round().clamp(0.0, 255.0) as u8;
                c.rect(0, 0, w, h, rgba(239, 68, 68, wash_a));
                for i in 0..bands {
                    let s = seed ^ step_idx.wrapping_mul(131) ^ (i as u64).wrapping_mul(977);
                    let y = (hash_unit(s ^ 1) * f64::from(h)).floor() as i32;
                    let bh = if hash_unit(s ^ 2) < 0.5 { 1 } else { 2 };
                    let x = (hash_unit(s ^ 3) * f64::from(w) * 0.4).floor() as i32;
                    let bw = (f64::from(w) * (0.3 + hash_unit(s ^ 4) * 0.7)).floor() as i32;
                    let pick = hash_unit(s ^ 5);
                    let col = if pick < 0.35 {
                        rgb(0x38, 0xbd, 0xf8)
                    } else if pick < 0.68 {
                        rgb(0xef, 0x44, 0x44)
                    } else {
                        rgb(0x09, 0x09, 0x0b)
                    };
                    c.rect(x, y, bw, bh, col);
                }
                shake_dx = ((hash_unit(seed ^ step_idx ^ 53) - 0.5) * 4.0 * t).round();
            }
            "christmas" => {
                // Blizzard Frost Freeze.
                border_override = Some(rgb(0xba, 0xe6, 0xfd));
                let cells = shuffled_delete_cells(seed);
                let count = ((t * (cells.len() as f64)).floor() as usize).min(cells.len());
                for (i, &(cx, cy)) in cells.iter().take(count).enumerate() {
                    let col = if i.is_multiple_of(3) {
                        rgba(240, 249, 255, 217)
                    } else {
                        rgba(56, 189, 248, 148)
                    };
                    c.rect(cx, cy, 3, 3, col);
                }
            }
            "deep-ocean" => {
                // Abyssal Flood & Rising Bubbles.
                border_override = Some(rgb(0x22, 0xd3, 0xee));
                let water_h = (t * f64::from(h + 4)).floor() as i32;
                let top_y = h - water_h;
                let mut x = 0i32;
                while x < w {
                    let wave_y =
                        top_y + (((f64::from(x) + raw_t * 60.0) * 0.22).sin() * 2.0).round() as i32;
                    c.rect(x, wave_y, 4, h - wave_y, rgba(14, 116, 144, 184));
                    c.rect(x, wave_y, 4, 2, rgb(0x67, 0xe8, 0xf9));
                    x += 4;
                }
                let start_tick = step_idx.saturating_sub(13);
                for spawn_tick in start_tick..=step_idx {
                    let s = seed ^ spawn_tick.wrapping_mul(0x2545_F491);
                    if hash_unit(s) < 0.85 {
                        let age = (step_idx - spawn_tick + 1) as f64;
                        let bx = (hash_unit(s ^ 1) * f64::from(w)).round() as i32;
                        let vy = -1.4 - hash_unit(s ^ 2);
                        let by = (f64::from(h - 2) + vy * age).round() as i32;
                        if by > top_y {
                            c.rect(bx, by, 2, 2, rgb(0xcf, 0xfa, 0xfe));
                        }
                    }
                }
            }
            "sakura-shrine" => {
                // Cherry Blossom Whirlwind.
                border_override = Some(rgb(0xf4, 0x72, 0xb6));
                let sweep_a = (t * 0.45 * 255.0).round().clamp(0.0, 255.0) as u8;
                c.rect(
                    0,
                    0,
                    (t * f64::from(w)).floor() as i32,
                    h,
                    rgba(244, 114, 182, sweep_a),
                );
                let start_tick = step_idx.saturating_sub(27);
                for spawn_tick in start_tick..=step_idx {
                    let age = (step_idx - spawn_tick + 1) as f64;
                    let life_rem = 28u64.saturating_sub(step_idx - spawn_tick + 1);
                    for k in 0..3u64 {
                        let s = seed ^ spawn_tick.wrapping_mul(313) ^ k.wrapping_mul(1_009);
                        let sy = hash_unit(s ^ 1) * f64::from(h);
                        let vx = 3.0 + hash_unit(s ^ 2) * 4.0;
                        let vy = (hash_unit(s ^ 3) - 0.5) * 1.6;
                        let px = (-2.0 + vx * age).round() as i32;
                        let py = (sy + vy * age).round() as i32;
                        if px < w + 4 {
                            let col = if life_rem.is_multiple_of(2) {
                                rgb(0xfb, 0xcf, 0xe8)
                            } else {
                                rgb(0xf4, 0x3f, 0x5e)
                            };
                            c.rect(px, py, 3, 2, col);
                        }
                    }
                }
            }
            "cyber-arcade" => {
                // Neon KO Drain Bar + Hit-Shake.
                border_override = Some(rgb(0xe8, 0x79, 0xf9));
                let blocks = 16i32;
                let bw = (w - 8) / blocks;
                let filled = (t * f64::from(blocks)).floor() as i32;
                c.rect(
                    0,
                    0,
                    (t * f64::from(w)).floor() as i32,
                    h,
                    rgba(217, 70, 239, 64),
                );
                for i in 0..filled {
                    let col = if i % 2 == 0 {
                        rgb(0xe8, 0x79, 0xf9)
                    } else {
                        rgb(0x22, 0xd3, 0xee)
                    };
                    c.rect(4 + i * bw, 4, bw - 2, h - 8, col);
                }
                if raw_t > 0.65 {
                    shake_dx = ((hash_unit(seed ^ step_idx ^ 79) - 0.5) * 3.0).round();
                }
            }
            "enchanted-forest" => {
                // Glowing Moss & Spore Overgrowth.
                border_override = Some(rgb(0x4a, 0xde, 0x80));
                let cells = shuffled_delete_cells(seed);
                let count = ((t * (cells.len() as f64)).floor() as usize).min(cells.len());
                for (i, &(cx, cy)) in cells.iter().take(count).enumerate() {
                    let col = if i.is_multiple_of(5) {
                        rgb(0xc0, 0x84, 0xfc)
                    } else if i.is_multiple_of(3) {
                        rgb(0x4a, 0xde, 0x80)
                    } else {
                        rgba(22, 101, 52, 191)
                    };
                    c.rect(cx, cy, 3, 3, col);
                }
            }
            "fourth-of-july" => {
                // Colorful Red/White/Blue/Gold Pixel Firework Bursts.
                border_override = Some(rgb(0xfb, 0xbf, 0x24));
                let sky_a = ((0.25 + t * 0.55) * 255.0).round().clamp(0.0, 255.0) as u8;
                c.rect(
                    0,
                    0,
                    (t * f64::from(w)).floor() as i32,
                    h,
                    rgba(11, 17, 36, sky_a),
                );
                let cols = [
                    rgb(0xf4, 0x3f, 0x5e),
                    rgb(0xf8, 0xfa, 0xfc),
                    rgb(0x60, 0xa5, 0xfa),
                    rgb(0xfb, 0xbf, 0x24),
                ];
                let start_tick = step_idx.saturating_sub(10);
                for spawn_tick in start_tick..=step_idx {
                    let s = seed ^ spawn_tick.wrapping_mul(0x3C6E_F372);
                    if hash_unit(s) < 0.42 {
                        let age = (step_idx - spawn_tick + 1) as f64;
                        let cx = 14.0 + hash_unit(s ^ 1) * f64::from(w - 28);
                        let cy = 6.0 + hash_unit(s ^ 2) * f64::from(h - 12);
                        let spawn_raw = ((spawn_tick * 45) as f64 / (DELETE_FX_DURATION_MS as f64))
                            .clamp(0.0, 1.0);
                        let base_col = (spawn_raw * 10.0).floor() as usize;
                        for k in 0..10usize {
                            let ks = s ^ ((k as u64 + 1) * 197);
                            let ang = (k as f64 / 10.0) * TAU + hash_unit(ks ^ 1) * 0.3;
                            let spd = 1.1 + hash_unit(ks ^ 2) * 2.2;
                            let px = (cx + ang.cos() * spd * age).round() as i32;
                            let py = (cy + (ang.sin() * spd + 0.12) * age).round() as i32;
                            c.rect(px, py, 2, 2, cols[(k + base_col) % cols.len()]);
                        }
                    }
                }
            }
            "halloween" => {
                // Swirling Pixel Bat Swarm & Pumpkin-Orange/Violet Dissolve.
                border_override = Some(rgb(0xfb, 0x92, 0x3c));
                let cells = shuffled_delete_cells(seed);
                let count = ((t * (cells.len() as f64)).floor() as usize).min(cells.len());
                for (i, &(cx, cy)) in cells.iter().take(count).enumerate() {
                    let col = if i.is_multiple_of(6) {
                        rgb(0xfb, 0x92, 0x3c)
                    } else if i.is_multiple_of(4) {
                        rgb(0xa3, 0xe6, 0x35)
                    } else {
                        rgba(59, 7, 100, 199)
                    };
                    c.rect(cx, cy, 3, 3, col);
                }
                let start_tick = step_idx.saturating_sub(25);
                for spawn_tick in start_tick..=step_idx {
                    let s = seed ^ spawn_tick.wrapping_mul(0xBB67_AE85);
                    if hash_unit(s) < 0.7 {
                        let age = (step_idx - spawn_tick + 1) as f64;
                        let sy = 4.0 + hash_unit(s ^ 1) * f64::from(h - 8);
                        let vx = 3.2 + hash_unit(s ^ 2) * 2.5;
                        let vy = (hash_unit(s ^ 3) - 0.5) * 1.6;
                        let bx = (-4.0 + vx * age).round() as i32;
                        let wave = (26.0 - age).mul_add(0.7, 0.0).sin() * 2.2;
                        let by = (sy + vy * age + wave).round() as i32;
                        if bx < w + 6 {
                            c.rect(bx, by, 5, 2, rgb(0x1e, 0x1b, 0x4b));
                            c.rect(bx + 2, by, 1, 1, rgb(0xfb, 0x92, 0x3c));
                        }
                    }
                }
            }
            _ => {
                // Cozy Studio: Warm Brass Paper Shredder Sweep.
                border_override = Some(rgb(0xf5, 0x9e, 0x0b));
                let cut_x = (t * f64::from(w)).floor() as i32;
                let mut x = 0i32;
                while x < cut_x {
                    let col = if x % 8 == 0 {
                        rgba(245, 158, 11, 148)
                    } else {
                        rgba(180, 83, 9, 122)
                    };
                    let drop = (((cut_x - x) as f64) * 0.4).floor().min(f64::from(h)) as i32;
                    c.rect(x, drop, 3, h - drop, col);
                    x += 4;
                }
                c.rect(cut_x, 0, 2, h, rgb(0xfe, 0xf3, 0xc7));
            }
        }

        // Universal >62% shake (amplified >85%), matching prototype-16.html:7055-7058.
        if raw_t > 0.62 {
            let amp = if raw_t > 0.85 { 2.5 } else { 1.5 };
            let sh_x =
                ((hash_unit(seed ^ step_idx.wrapping_mul(17) ^ 0xA1) - 0.5) * amp * 2.0).round();
            let sh_y =
                ((hash_unit(seed ^ step_idx.wrapping_mul(29) ^ 0xB2) - 0.5) * amp * 1.4).round();
            shake_dx = sh_x;
            shake_dy = sh_y;
        }
    }

    let sprite = SceneSprite::new(
        format!("delete_fx_{session_id}"),
        Rect::new(
            card_rect.x + shake_dx,
            card_rect.y + shake_dy,
            card_rect.width,
            card_rect.height,
        ),
        DELETE_FX_WIDTH,
        DELETE_FX_HEIGHT,
        c.into_arc(),
    )
    .with_z_layer(Z_PANEL + 2);

    DeleteFxRender {
        sprite,
        border_override,
        shake_dx,
        shake_dy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_rgba_pixel(pixels: &[u8], target: [u8; 4]) -> bool {
        pixels.as_chunks::<4>().0.contains(&target)
    }

    #[test]
    fn spiderweb_corner_sprite_has_no_baked_spider_and_spider_frames_animate() {
        let web = spiderweb_corner_sprite();
        assert_eq!(web.len(), 24 * 24 * 4);
        // Corner cobweb must be pure silk + dewdrop glint (no frozen spider pixels).
        assert!(!has_rgba_pixel(web, [0x1e, 0x1b, 0x4b, 255]));
        assert!(!has_rgba_pixel(web, [0xa8, 0x55, 0xf7, 255]));
        assert!(!has_rgba_pixel(web, [0xfb, 0x92, 0x3c, 255]));
        assert!(web.as_chunks::<4>().0.iter().any(|px| px[3] > 0));

        let f0 = halloween_spider_sprite(0);
        let f1 = halloween_spider_sprite(1);
        assert_eq!(f0.len(), 9 * 7 * 4);
        assert_eq!(f1.len(), 9 * 7 * 4);
        assert_ne!(f0, f1, "2-frame spider sprite must animate legs");
        for frame in [f0, f1] {
            assert!(has_rgba_pixel(frame, [0x1e, 0x1b, 0x4b, 255]));
            assert!(has_rgba_pixel(frame, [0xa8, 0x55, 0xf7, 255]));
            assert!(has_rgba_pixel(frame, [0xfb, 0x92, 0x3c, 255]));
        }
    }

    #[test]
    fn roaming_spider_pose_freezes_when_reduce_motion_true() {
        let seed = derive_anim_seed(42, "orn_spider_main_tl");
        let base = roaming_spider_pose(0, seed, 96.0, 40.0, true);
        assert_eq!(base.dx, 0.0);
        assert_eq!(base.dy, 0.0);
        assert_eq!(base.frame, 0);
        assert!(!base.flip_x);
        assert!(base.silk_len > 0.0 && base.silk_len <= 10.0);

        for t in [500_u64, 4_200, 11_750, 23_400, 41_000] {
            let pose = roaming_spider_pose(t, seed, 96.0, 40.0, true);
            assert_eq!(pose, base, "reduce_motion=true must freeze spider at t={t}");
        }
    }

    #[test]
    fn roaming_spider_pose_visits_rappel_with_silk_and_edge_crawl() {
        let seed = derive_anim_seed(7, "orn_spider_main_tl");
        let mut saw_rest = false;
        let mut saw_rappel = false;
        let mut saw_rappel_f0 = false;
        let mut saw_rappel_f1 = false;
        let mut saw_crawl = false;
        let mut saw_crawl_out = false;
        let mut saw_crawl_back = false;
        let mut saw_crawl_f0 = false;
        let mut saw_crawl_f1 = false;

        for step in 0..=460_u64 {
            let now_ms = step * 100;
            let pose = roaming_spider_pose(now_ms, seed, 88.0, 38.0, false);
            if pose.dx == 0.0 && pose.dy == 0.0 {
                saw_rest = true;
            }
            if pose.dy > 10.0 && pose.silk_len > 15.0 {
                saw_rappel = true;
                if pose.frame == 0 {
                    saw_rappel_f0 = true;
                } else {
                    saw_rappel_f1 = true;
                }
            }
            if pose.dx.abs() > 15.0 {
                saw_crawl = true;
                if pose.flip_x {
                    saw_crawl_back = true;
                } else {
                    saw_crawl_out = true;
                }
                if pose.frame == 0 {
                    saw_crawl_f0 = true;
                } else {
                    saw_crawl_f1 = true;
                }
            }
        }

        assert!(saw_rest, "spider must dwell calmly in corner web");
        assert!(saw_rappel, "spider must rappel down with silk thread");
        assert!(saw_rappel_f0 && saw_rappel_f1, "rappel must wiggle legs");
        assert!(saw_crawl, "spider must scuttle along top panel border");
        assert!(
            saw_crawl_out && saw_crawl_back,
            "edge crawl must flip facing on return"
        );
        assert!(saw_crawl_f0 && saw_crawl_f1, "edge crawl must alternate legs");
    }

    #[test]
    fn roaming_spider_corners_are_not_in_lockstep() {
        let seed_tl = derive_anim_seed(0, "orn_spider_main_tl");
        let seed_tr = derive_anim_seed(0, "orn_spider_main_tr");
        let mut diffs = 0usize;
        for step in 0..80_u64 {
            let t = step * 500;
            let a = roaming_spider_pose(t, seed_tl, 96.0, 38.0, false);
            let b = roaming_spider_pose(t, seed_tr, 96.0, 38.0, false);
            if a != b {
                diffs += 1;
            }
        }
        assert!(
            diffs > 10,
            "distinct corner seeds must not animate in robotic lockstep (diffs={diffs})"
        );
    }

    #[test]
    fn halloween_ornaments_and_habitat_emit_roaming_spiders_and_decoration_silk() {
        let rects = PrimaryFrameRects::new(
            Rect::new(0.0, 0.0, 1440.0, 44.0),
            Rect::new(0.0, 50.0, 288.0, 840.0),
            Rect::new(294.0, 50.0, 820.0, 840.0),
            Some(Rect::new(1120.0, 50.0, 316.0, 840.0)),
        );
        let expected_ids = [
            "orn_spider_left_tl",
            "orn_spider_main_tl",
            "orn_spider_main_tr",
            "orn_spider_right_tr",
        ];

        let mut saw_rappel_silk = false;
        let mut saw_motion = false;
        let mut first_positions: Option<Vec<(f64, f64)>> = None;

        for step in 0..80_u64 {
            let t = step * 500;
            let mut scene = RenderScene::new(
                1440,
                900,
                1.0,
                ColorRgba::rgb(0, 0, 0),
                "pixel-biome",
                DisplayMode::Fun,
            );
            append_primary_frame_ornaments(&mut scene, "halloween", rects, t, false);

            let mut positions = Vec::with_capacity(expected_ids.len());
            for id in expected_ids {
                let found = scene.sprites.iter().find(|s| s.id == id);
                assert!(found.is_some(), "missing spider sprite '{id}' at t={t}");
                if let Some(spr) = found {
                    assert_eq!(spr.z_layer, Z_CHROME_ORNAMENT);
                    positions.push((spr.x, spr.y));
                }
            }

            if let Some(ref base) = first_positions {
                if base != &positions {
                    saw_motion = true;
                }
            } else {
                first_positions = Some(positions);
            }

            for quad in scene.quads.iter().filter(|q| q.id.ends_with("_silk")) {
                assert_eq!(
                    quad.kind, "decoration",
                    "silk quad '{}' must be non-interactive decoration",
                    quad.id
                );
                assert_eq!(quad.z_layer, Z_CHROME_ORNAMENT);
                if quad.height > 20.0 {
                    saw_rappel_silk = true;
                }
            }
        }

        assert!(saw_motion, "halloween corner spiders must move over time");
        assert!(
            saw_rappel_silk,
            "halloween corner spiders must emit rappelling silk thread quads"
        );

        // Modal ornaments emit spiders + decoration silk at Z_MODAL_ORNAMENT.
        let modal = Rect::new(400.0, 200.0, 480.0, 320.0);
        let mut modal_scene = RenderScene::new(
            1440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        append_modal_ornaments(&mut modal_scene, "halloween", modal, 0, true);
        for id in ["morn_spider_tl", "morn_spider_tr"] {
            let spr = modal_scene.sprites.iter().find(|s| s.id == id);
            assert!(spr.is_some(), "missing modal spider '{id}'");
            if let Some(s) = spr {
                assert_eq!(s.z_layer, Z_MODAL_ORNAMENT);
            }
        }
        for quad in modal_scene.quads.iter().filter(|q| q.id.ends_with("_silk")) {
            assert_eq!(quad.kind, "decoration");
            assert_eq!(quad.z_layer, Z_MODAL_ORNAMENT);
        }

        // Habitat stage emits cobweb + peeking spider and freezes under reduce_motion.
        let stage = Rect::new(10.0, 60.0, 268.0, 92.0);
        let mut hab_rm0 = RenderScene::new(
            300,
            200,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        let mut hab_rm1 = RenderScene::new(
            300,
            200,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        append_habitat_room_scene(&mut hab_rm0, "halloween", stage, 0, true);
        append_habitat_room_scene(&mut hab_rm1, "halloween", stage, 22_000, true);
        assert!(hab_rm0.sprites.iter().any(|s| s.id == "hab_hw_spider"));
        assert_eq!(hab_rm0, hab_rm1);
    }

    fn row_slice(pixels: &[u8], width: usize, y_start: usize, y_end: usize) -> &[u8] {
        let stride = width * 4;
        &pixels[y_start * stride..y_end * stride]
    }

    fn opaque_mean_x(pixels: &[u8], width: usize, y_start: usize, y_end: usize) -> f64 {
        let mut sum_x = 0.0;
        let mut count = 0.0;
        for y in y_start..y_end {
            for x in 0..width {
                let alpha = pixels[(y * width + x) * 4 + 3];
                if alpha > 0 {
                    sum_x += x as f64;
                    count += 1.0;
                }
            }
        }
        assert!(count > 0.0, "expected non-empty pixels in rows {y_start}..{y_end}");
        sum_x / count
    }

    #[test]
    fn kelp_sprite_frames_keep_rooted_base_anchored_and_bend_tip_across_cycle() {
        let frames: Vec<&Arc<Vec<u8>>> = (0..KELP_FRAME_COUNT).map(kelp_sprite).collect();
        let w = KELP_CANVAS_W as usize;
        let h = KELP_CANVAS_H as usize;
        let root_y = KELP_ROOT_START_Y as usize;
        let base_root = row_slice(frames[0], w, root_y, h);
        assert!(
            base_root.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
            "kelp rooted base rows {root_y}..{h} must contain opaque stem pixels"
        );

        let mut tip_means = Vec::with_capacity(KELP_FRAME_COUNT);
        let mut unique_frames = std::collections::HashSet::new();
        for (idx, frame) in frames.iter().enumerate() {
            assert_eq!(frame.len(), w * h * 4, "kelp frame {idx} byte size mismatch");
            assert_eq!(
                row_slice(frame, w, root_y, h),
                base_root,
                "kelp rooted base rows {root_y}..{h} must remain strictly anchored on frame {idx}"
            );
            tip_means.push(opaque_mean_x(frame, w, 3, 10));
            unique_frames.insert(frame.as_slice());

            // Preserve the exact Deep Ocean kelp teal/aqua palette across all frames.
            for expected in [
                [0x0d, 0x94, 0x88, 255],
                [0x0f, 0x76, 0x6e, 255],
                [0x11, 0x5e, 0x59, 255],
                [0x2d, 0xd4, 0xbf, 255],
                [0x14, 0xb8, 0xa6, 255],
                [0x5e, 0xea, 0xd4, 255],
                [0xcc, 0xfb, 0xf1, 255],
            ] {
                assert!(
                    has_rgba_pixel(frame, expected),
                    "kelp frame {idx} missing palette color {expected:?}"
                );
            }
        }

        assert_eq!(
            unique_frames.len(),
            KELP_FRAME_COUNT,
            "all 8 kelp bend frames should be visually distinct"
        );
        let min_tip_x = tip_means.iter().copied().fold(f64::INFINITY, f64::min);
        let max_tip_x = tip_means.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let root_mean_x = opaque_mean_x(frames[0], w, root_y, h);
        assert!(
            min_tip_x < root_mean_x - 1.5 && max_tip_x > root_mean_x + 1.5,
            "kelp tip must bend smoothly both left and right of rooted column {root_mean_x:.2} (min={min_tip_x:.2}, max={max_tip_x:.2})"
        );
    }

    #[test]
    fn push_kelp_anchors_rect_x_cycles_slowly_and_freezes_under_reduce_motion() {
        let mut seen_frames = std::collections::HashSet::new();
        let mut same_adjacent_100ms = 0usize;
        let mut prev_pixels: Option<Arc<Vec<u8>>> = None;
        let expected_x = 100.0 - (KELP_RENDER_W - 28.0) * 0.5;

        for step in 0..=72_u64 {
            let now_ms = step * 100;
            let mut scene = RenderScene::new(
                400,
                300,
                1.0,
                ColorRgba::rgb(0, 0, 0),
                "pixel-biome",
                DisplayMode::Fun,
            );
            push_kelp(
                &mut scene,
                "orn_kelp_left",
                (100.0, 200.0, false),
                now_ms,
                false,
                Z_CHROME_ORNAMENT,
            );
            let found = scene.sprites.iter().find(|s| s.id == "orn_kelp_left");
            assert!(found.is_some(), "missing orn_kelp_left at t={now_ms}");
            if let Some(spr) = found {
                assert_eq!(
                    spr.x, expected_x,
                    "push_kelp must never slide rect.x horizontally at t={now_ms}"
                );
                assert_eq!(spr.y, 200.0);
                assert_eq!(spr.width, KELP_RENDER_W);
                assert_eq!(spr.height, KELP_RENDER_H);
                assert_eq!(spr.tex_w, KELP_CANVAS_W);
                assert_eq!(spr.tex_h, KELP_CANVAS_H);
                if let Some(ref prev) = prev_pixels {
                    if prev == &spr.rgba_pixels {
                        same_adjacent_100ms += 1;
                    }
                }
                for f in 0..KELP_FRAME_COUNT {
                    if spr.rgba_pixels == *kelp_sprite(f) {
                        seen_frames.insert(f);
                    }
                }
                prev_pixels = Some(Arc::clone(&spr.rgba_pixels));
            }
        }

        assert_eq!(
            seen_frames.len(),
            KELP_FRAME_COUNT,
            "push_kelp must cycle through all 8 bend frames over ~5.8s window (seen={seen_frames:?})"
        );
        assert!(
            same_adjacent_100ms > 50,
            "kelp pacing must be slow and dreamy (~5.8s cycle), not twitchy (held={same_adjacent_100ms})"
        );

        // reduce_motion=true freezes cleanly on neutral rest frame 0 with anchored rect.x.
        for now_ms in [0_u64, 900, 2_450, 5_800, 11_200] {
            let mut scene = RenderScene::new(
                400,
                300,
                1.0,
                ColorRgba::rgb(0, 0, 0),
                "pixel-biome",
                DisplayMode::Fun,
            );
            push_kelp(
                &mut scene,
                "orn_kelp_left",
                (100.0, 200.0, false),
                now_ms,
                true,
                Z_CHROME_ORNAMENT,
            );
            let found = scene.sprites.iter().find(|s| s.id == "orn_kelp_left");
            assert!(found.is_some());
            if let Some(spr) = found {
                assert_eq!(spr.x, expected_x);
                assert_eq!(
                    spr.rgba_pixels,
                    *kelp_sprite(0),
                    "reduce_motion=true must freeze kelp on frame 0 at t={now_ms}"
                );
            }
        }
    }

    #[test]
    fn kelp_stalks_have_independent_seeded_phases() {
        let rects = PrimaryFrameRects::new(
            Rect::new(0.0, 0.0, 1440.0, 44.0),
            Rect::new(0.0, 50.0, 288.0, 840.0),
            Rect::new(294.0, 50.0, 820.0, 840.0),
            Some(Rect::new(1120.0, 50.0, 316.0, 840.0)),
        );
        let mut diffs = 0usize;
        let mut left_xs = Vec::new();
        let mut right_xs = Vec::new();
        for step in 0..24_u64 {
            let t = step * 300;
            let mut scene = RenderScene::new(
                1440,
                900,
                1.0,
                ColorRgba::rgb(0, 0, 0),
                "pixel-biome",
                DisplayMode::Fun,
            );
            append_primary_frame_ornaments(&mut scene, "deep-ocean", rects, t, false);
            let left = scene.sprites.iter().find(|s| s.id == "orn_kelp_left");
            let right = scene.sprites.iter().find(|s| s.id == "orn_kelp_right");
            assert!(left.is_some() && right.is_some());
            if let (Some(l), Some(r)) = (left, right) {
                left_xs.push(l.x);
                right_xs.push(r.x);
                if l.rgba_pixels != r.rgba_pixels {
                    diffs += 1;
                }
            }
        }
        assert!(
            diffs > 12,
            "orn_kelp_left and orn_kelp_right must sway out-of-phase via derive_anim_seed (diffs={diffs})"
        );
        assert!(left_xs.windows(2).all(|w| (w[0] - w[1]).abs() == 0.0));
        assert!(right_xs.windows(2).all(|w| (w[0] - w[1]).abs() == 0.0));
    }

    #[test]
    fn deep_ocean_habitat_emits_slow_bending_background_kelp_respecting_reduce_motion() {
        let w = HAB_KELP_CANVAS_W as usize;
        let h = HAB_KELP_CANVAS_H as usize;
        let root_y = HAB_KELP_ROOT_START_Y as usize;
        let base_root = row_slice(mini_kelp_sprite(0), w, root_y, h);
        let mut tip_means = Vec::with_capacity(KELP_FRAME_COUNT);
        for frame in 0..KELP_FRAME_COUNT {
            let px = mini_kelp_sprite(frame);
            assert_eq!(px.len(), w * h * 4);
            assert_eq!(
                row_slice(px, w, root_y, h),
                base_root,
                "mini habitat kelp rooted base must stay anchored on frame {frame}"
            );
            tip_means.push(opaque_mean_x(px, w, 2, 8));
        }
        let min_tip = tip_means.iter().copied().fold(f64::INFINITY, f64::min);
        let max_tip = tip_means.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            max_tip - min_tip >= 2.0,
            "mini habitat kelp tip must visibly bend across frames (min={min_tip:.2}, max={max_tip:.2})"
        );

        let stage = Rect::new(10.0, 60.0, 268.0, 92.0);
        let mut left_seen = std::collections::HashSet::new();
        let mut out_of_phase = 0usize;
        let mut prev_pos: Option<(f64, f64, f64, f64)> = None;
        for step in 0..24_u64 {
            let t = step * 350;
            let mut scene = RenderScene::new(
                300,
                200,
                1.0,
                ColorRgba::rgb(0, 0, 0),
                "pixel-biome",
                DisplayMode::Fun,
            );
            append_habitat_room_scene(&mut scene, "deep-ocean", stage, t, false);
            let kl = scene.sprites.iter().find(|s| s.id == "hab_ocean_kelp_l");
            let kr = scene.sprites.iter().find(|s| s.id == "hab_ocean_kelp_r");
            assert!(kl.is_some(), "missing hab_ocean_kelp_l at t={t}");
            assert!(kr.is_some(), "missing hab_ocean_kelp_r at t={t}");
            if let (Some(l), Some(r)) = (kl, kr) {
                assert_eq!(l.z_layer, Z_PANEL);
                assert_eq!(r.z_layer, Z_PANEL);
                let pos = (l.x, l.y, r.x, r.y);
                if let Some(prev) = prev_pos {
                    assert_eq!(pos, prev, "habitat kelp rects must stay rooted at t={t}");
                }
                prev_pos = Some(pos);
                for f in 0..KELP_FRAME_COUNT {
                    if l.rgba_pixels == *mini_kelp_sprite(f) {
                        left_seen.insert(f);
                    }
                }
                if l.rgba_pixels != r.rgba_pixels {
                    out_of_phase += 1;
                }
            }
        }
        assert_eq!(
            left_seen.len(),
            KELP_FRAME_COUNT,
            "hab_ocean_kelp_l must visit all 8 frames slowly over ~6.2s"
        );
        assert!(
            out_of_phase > 10,
            "hab_ocean_kelp_l and hab_ocean_kelp_r must sway out-of-phase (diffs={out_of_phase})"
        );

        // reduce_motion=true freezes both habitat kelp stalks on neutral rest frame 0.
        let mut rm0 = RenderScene::new(
            300,
            200,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        let mut rm1 = RenderScene::new(
            300,
            200,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        append_habitat_room_scene(&mut rm0, "deep-ocean", stage, 0, true);
        append_habitat_room_scene(&mut rm1, "deep-ocean", stage, 5_500, true);
        assert_eq!(rm0, rm1);
        for id in ["hab_ocean_kelp_l", "hab_ocean_kelp_r"] {
            let found = rm0.sprites.iter().find(|s| s.id == id);
            assert!(found.is_some());
            if let Some(s) = found {
                assert_eq!(s.rgba_pixels, *mini_kelp_sprite(0));
            }
        }
    }

    fn has_rgb_pixel(pixels: &[u8], target: [u8; 3]) -> bool {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] > 0 && px[0] == target[0] && px[1] == target[1] && px[2] == target[2])
    }

    #[test]
    fn ocean_creature_sprites_are_cached_two_frame_and_match_deep_ocean_palette() {
        let j0 = ocean_jellyfish_sprite(0);
        let j1 = ocean_jellyfish_sprite(1);
        assert!(Arc::ptr_eq(j0, ocean_jellyfish_sprite(2)));
        assert_eq!(j0.len(), 10 * 12 * 4);
        assert_eq!(j1.len(), 10 * 12 * 4);
        assert_ne!(j0, j1, "jellyfish 2-frame bell pulse must animate");
        assert!(has_rgb_pixel(j0, [0x2d, 0xd4, 0xbf]));
        assert!(has_rgb_pixel(j0, [0x5e, 0xea, 0xd4]));
        assert!(has_rgb_pixel(j0, [0x38, 0xbd, 0xf8]));
        assert!(has_rgb_pixel(j0, [0xc0, 0x84, 0xfc]));
        assert!(has_rgb_pixel(j0, [0xe0, 0xf2, 0xfe]));
        assert!(
            j0.as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 0)
                .all(|px| px[3] < 245),
            "jellyfish should render with soft translucent alpha"
        );

        let f0 = ocean_fish_sprite(0);
        let f1 = ocean_fish_sprite(1);
        assert!(Arc::ptr_eq(f0, ocean_fish_sprite(2)));
        assert_eq!(f0.len(), 10 * 6 * 4);
        assert_eq!(f1.len(), 10 * 6 * 4);
        assert_ne!(f0, f1, "tiny fish 2-frame tail swish must animate");
        assert!(has_rgb_pixel(f0, [0xfb, 0x71, 0x85]));
        assert!(has_rgb_pixel(f0, [0x5e, 0xea, 0xd4]));
        assert!(has_rgb_pixel(f0, [0x2d, 0xd4, 0xbf]));

        let m0 = ocean_manta_sprite(0);
        let m1 = ocean_manta_sprite(1);
        assert!(Arc::ptr_eq(m0, ocean_manta_sprite(2)));
        assert_eq!(m0.len(), 14 * 8 * 4);
        assert_eq!(m1.len(), 14 * 8 * 4);
        assert_ne!(m0, m1, "manta 2-frame wing glide must animate");
        assert!(has_rgb_pixel(m0, [0x0f, 0x76, 0x6e]));
        assert!(has_rgb_pixel(m0, [0x2d, 0xd4, 0xbf]));
        assert!(
            m0.as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 0)
                .all(|px| px[3] <= 170),
            "manta silhouette should stay at soft alpha"
        );
    }

    #[test]
    fn ocean_creature_pose_periodically_appears_hides_and_flips_direction() {
        let backdrop = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let habitat = Rect::new(12.0, 48.0, 268.0, 92.0);
        let cases = [
            (OceanCreatureKind::Jellyfish, "bg_ocean_jellyfish", backdrop),
            (OceanCreatureKind::BackdropFish, "bg_ocean_fish", backdrop),
            (OceanCreatureKind::HabitatFish, "hab_ocean_fish", habitat),
            (OceanCreatureKind::Manta, "bg_ocean_manta", backdrop),
        ];

        for (kind, key, bounds) in cases {
            let seed = derive_anim_seed(17, key);
            let mut hidden_count = 0usize;
            let mut active_count = 0usize;
            let mut saw_f0 = false;
            let mut saw_f1 = false;
            let mut saw_ltr = false;
            let mut saw_rtl = false;
            let mut saw_rise = false;
            let mut prev: Option<OceanCreaturePose> = None;

            for step in 0..=320_u64 {
                let now_ms = step * 250;
                match ocean_creature_pose(kind, now_ms, seed, bounds, false) {
                    None => {
                        hidden_count += 1;
                        prev = None;
                    }
                    Some(pose) => {
                        active_count += 1;
                        assert!(pose.x.is_finite() && pose.y.is_finite());
                        if pose.frame == 0 {
                            saw_f0 = true;
                        } else {
                            saw_f1 = true;
                        }
                        if kind == OceanCreatureKind::HabitatFish {
                            assert!(
                                pose.x >= bounds.x && pose.x + 15.0 <= bounds.right(),
                                "habitat fish must stay inside stage_rect x bounds: {pose:?}"
                            );
                            assert!(
                                pose.y >= bounds.y && pose.y + 9.0 <= bounds.bottom() - 20.0,
                                "habitat fish must stay in water above habitat floor: {pose:?}"
                            );
                        }
                        if let Some(p) = prev {
                            let dx = pose.x - p.x;
                            let dy = pose.y - p.y;
                            match kind {
                                OceanCreatureKind::Jellyfish => {
                                    assert!(
                                        dy < 0.0 && dy.abs() < 45.0,
                                        "jellyfish must rise smoothly upward: prev={p:?} cur={pose:?}"
                                    );
                                    assert!(
                                        dx.abs() < 25.0,
                                        "jellyfish horizontal sway must stay smooth: dx={dx}"
                                    );
                                    saw_rise = true;
                                }
                                _ => {
                                    assert!(
                                        dx.abs() > 0.1 && dx.abs() < 80.0,
                                        "{key} must glide smoothly horizontally: dx={dx}"
                                    );
                                    assert!(
                                        dy.abs() < 20.0,
                                        "{key} vertical bob must stay smooth: dy={dy}"
                                    );
                                    if dx > 0.0 {
                                        assert!(
                                            !pose.flip_x,
                                            "{key} moving L->R must have flip_x=false"
                                        );
                                        saw_ltr = true;
                                    } else {
                                        assert!(
                                            pose.flip_x,
                                            "{key} moving R->L must have flip_x=true"
                                        );
                                        saw_rtl = true;
                                    }
                                }
                            }
                        }
                        prev = Some(pose);
                    }
                }
            }

            assert!(
                hidden_count > active_count,
                "{key} must spend most of its cycle hidden off-stage (hidden={hidden_count}, active={active_count})"
            );
            assert!(
                active_count >= 25,
                "{key} must periodically visit across an 80s window (active={active_count})"
            );
            assert!(
                saw_f0 && saw_f1,
                "{key} must animate both frames during visits"
            );
            if kind == OceanCreatureKind::Jellyfish {
                assert!(saw_rise, "jellyfish must rise smoothly during visits");
            } else {
                assert!(
                    saw_ltr && saw_rtl,
                    "{key} must alternate L->R and R->L visits with matching flip_x"
                );
            }
        }
    }

    #[test]
    fn ocean_creatures_have_independent_seeded_schedules() {
        let backdrop = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let habitat = Rect::new(0.0, 0.0, 268.0, 92.0);
        let pairs = [
            (
                OceanCreatureKind::Jellyfish,
                derive_anim_seed(0, "bg_ocean_jellyfish"),
                backdrop,
                OceanCreatureKind::BackdropFish,
                derive_anim_seed(0, "bg_ocean_fish"),
                backdrop,
            ),
            (
                OceanCreatureKind::BackdropFish,
                derive_anim_seed(0, "bg_ocean_fish"),
                backdrop,
                OceanCreatureKind::Manta,
                derive_anim_seed(0, "bg_ocean_manta"),
                backdrop,
            ),
            (
                OceanCreatureKind::BackdropFish,
                derive_anim_seed(0, "bg_ocean_fish"),
                backdrop,
                OceanCreatureKind::HabitatFish,
                derive_anim_seed(0, "hab_ocean_fish"),
                habitat,
            ),
        ];

        for (k_a, s_a, b_a, k_b, s_b, b_b) in pairs {
            let mut presence_diffs = 0usize;
            for step in 0..120_u64 {
                let t = step * 500;
                let a = ocean_creature_pose(k_a, t, s_a, b_a, false).is_some();
                let b = ocean_creature_pose(k_b, t, s_b, b_b, false).is_some();
                if a != b {
                    presence_diffs += 1;
                }
            }
            assert!(
                presence_diffs > 10,
                "independent ocean creatures must not share identical visit schedules (diffs={presence_diffs})"
            );
        }
    }

    #[test]
    fn ocean_creature_pose_stays_motionless_under_reduce_motion_and_rejects_bad_bounds() {
        let bounds = Rect::new(0.0, 0.0, 1440.0, 900.0);
        for (kind, key) in [
            (OceanCreatureKind::Jellyfish, "bg_ocean_jellyfish"),
            (OceanCreatureKind::BackdropFish, "bg_ocean_fish"),
            (OceanCreatureKind::HabitatFish, "hab_ocean_fish"),
            (OceanCreatureKind::Manta, "bg_ocean_manta"),
        ] {
            let seed = derive_anim_seed(99, key);
            for t in [0_u64, 1_500, 9_000, 18_750, 29_400, 44_000] {
                assert_eq!(
                    ocean_creature_pose(kind, t, seed, bounds, true),
                    None,
                    "reduce_motion=true must keep {key} hidden/motionless at t={t}"
                );
            }
            assert_eq!(
                ocean_creature_pose(kind, 15_000, seed, Rect::new(0.0, 0.0, 40.0, 30.0), false),
                None,
                "tiny viewport bounds must safely suppress {key}"
            );
            assert_eq!(
                ocean_creature_pose(
                    kind,
                    15_000,
                    seed,
                    Rect::new(0.0, 0.0, f64::NAN, 900.0),
                    false
                ),
                None,
                "non-finite bounds must safely suppress {key}"
            );
        }
    }

    #[test]
    fn deep_ocean_backdrop_and_habitat_emit_sea_creatures_during_visit_windows() {
        let mut saw_jelly = false;
        let mut saw_jelly_glow = false;
        let mut saw_fish = false;
        let mut saw_manta = false;
        let mut saw_jelly_hidden = false;
        let mut saw_fish_hidden = false;
        let mut saw_manta_hidden = false;

        for step in 0..=80_u64 {
            let t = step * 500;
            let mut scene = RenderScene::new(
                1440,
                900,
                1.0,
                ColorRgba::rgb(0, 0, 0),
                "pixel-biome",
                DisplayMode::Fun,
            );
            append_biome_backdrop(&mut scene, "deep-ocean", 1440.0, 900.0, t, false);

            if let Some(j) = scene.sprites.iter().find(|s| s.id == "bg_ocean_jellyfish") {
                saw_jelly = true;
                assert_eq!(j.z_layer, Z_BACKDROP);
                assert_eq!((j.tex_w, j.tex_h), (10, 12));
                if let Some(g) = scene
                    .glows
                    .iter()
                    .find(|g| g.id == "bg_ocean_jellyfish_glow")
                {
                    saw_jelly_glow = true;
                    assert_eq!(g.z_layer, Z_BACKDROP);
                }
            } else {
                saw_jelly_hidden = true;
            }

            if let Some(f) = scene.sprites.iter().find(|s| s.id == "bg_ocean_fish") {
                saw_fish = true;
                assert_eq!(f.z_layer, Z_BACKDROP);
                assert_eq!((f.tex_w, f.tex_h), (10, 6));
            } else {
                saw_fish_hidden = true;
            }

            if let Some(m) = scene.sprites.iter().find(|s| s.id == "bg_ocean_manta") {
                saw_manta = true;
                assert_eq!(m.z_layer, Z_BACKDROP);
                assert_eq!((m.tex_w, m.tex_h), (14, 8));
            } else {
                saw_manta_hidden = true;
            }
        }

        assert!(saw_jelly && saw_jelly_hidden && saw_jelly_glow);
        assert!(saw_fish && saw_fish_hidden);
        assert!(saw_manta && saw_manta_hidden);

        // Habitat stage emits periodic tiny fish at Z_PANEL inside stage_rect.
        let stage = Rect::new(12.0, 48.0, 268.0, 92.0);
        let mut saw_hab_fish = false;
        let mut saw_hab_hidden = false;
        for step in 0..=64_u64 {
            let t = step * 500;
            let mut scene = RenderScene::new(
                300,
                200,
                1.0,
                ColorRgba::rgb(0, 0, 0),
                "pixel-biome",
                DisplayMode::Fun,
            );
            append_habitat_room_scene(&mut scene, "deep-ocean", stage, t, false);
            if let Some(f) = scene.sprites.iter().find(|s| s.id == "hab_ocean_fish") {
                saw_hab_fish = true;
                assert_eq!(f.z_layer, Z_PANEL);
                assert_eq!((f.tex_w, f.tex_h), (10, 6));
                assert!(f.x >= stage.x && f.x + f.width <= stage.right());
            } else {
                saw_hab_hidden = true;
            }
        }
        assert!(saw_hab_fish && saw_hab_hidden);

        // reduce_motion=true produces identical scenes with zero moving sea creatures.
        let mut bg_rm0 = RenderScene::new(
            1440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        let mut bg_rm1 = RenderScene::new(
            1440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            DisplayMode::Fun,
        );
        append_biome_backdrop(&mut bg_rm0, "deep-ocean", 1440.0, 900.0, 0, true);
        append_biome_backdrop(&mut bg_rm1, "deep-ocean", 1440.0, 900.0, 22_000, true);
        assert_eq!(bg_rm0, bg_rm1);
        assert!(bg_rm0.sprites.is_empty());
    }
}
