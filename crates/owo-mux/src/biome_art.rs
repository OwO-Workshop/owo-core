//! Data-driven runtime biome artwork renderer (`OwO-Workshop/owo-core#297`, `#589`, `CHARTER.md` §5).
//!
//! Ships ZERO hardcoded pixel biome IDs, embedded pixel-art assets, or process-global mutable
//! biome caches. All biomes are loaded into instance-local [`BiomeArtHandle`]s stored inside
//! each [`crate::display_pack_store::DisplayPackStore`] / [`crate::palette::PaletteRegistry`].
//! Unknown or unloaded biome handles cleanly no-op without panicking.

use std::collections::HashMap;
use std::f64::consts::TAU;
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};

use owo_packs::{
    BackdropCreatureKind, BackdropLayersSpec, BackdropParticlesSpec, BandAxis, BiomeOrnaments,
    BiomePack, DeleteFx, FrameTextureKind, FrameTextureSpec, GlowPulseMode, HabitatDioramaSpec,
    HabitatExtraSpec, HabitatPoofStyle, HallwaySconcesSpec, HorizontalAnchor, OrnamentAnchor,
    OrnamentGlowSpec, OrnamentPlacement, OrnamentSpec, OrnamentTarget, SpanXMode, VisualSlot,
};

use crate::anim::{derive_anim_seed, splitmix64, OrganicAnim, SeededAnimation};
use crate::pack_loader::read_rel_regular_file_nofollow;
use crate::palette::parse_color_rgba;
use crate::px_icon::{px_icon_sprite, PixelCanvas, PxIcon};
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneGlow, SceneQuad, SceneSprite, SceneText, TextAlign,
    Z_BACKDROP, Z_CHROME_ORNAMENT, Z_MODAL, Z_MODAL_ORNAMENT, Z_PANEL,
};
use crate::ChromeStyle;

/// `owo-mux` compiles ZERO hardcoded Fun biome IDs (`CHARTER.md` §5, `#297`).
/// Runtime Fun biomes are discovered from `$OWO_HOME/packs/` into [`crate::palette::PaletteRegistry`]
/// with instance-local [`BiomeArtHandle`] artwork.
pub const ALL_BIOME_IDS: [&str; 0] = [];

/// Canonical nearest-neighbor `delete_fx` pixel canvas dimensions.
pub const DELETE_FX_WIDTH: u32 = 140;
pub const DELETE_FX_HEIGHT: u32 = 31;

/// Canonical hold-to-delete duration (`1600ms`, matching `HOLD_DELETE_THRESHOLD_MS`).
pub const DELETE_FX_DURATION_MS: u64 = 1_600;

/// Maximum PNG asset size read from a biome pack directory (16 MiB).
const MAX_BIOME_PNG_BYTES: usize = owo_packs::MAX_DECODED_RGBA_BYTES as usize;

/// Projected prop FSM state passed into [`append_habitat_room_scene_with_props`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HabitatPropRenderState {
    /// Whether the left alcove prop is in an active/flaring FSM state.
    pub left_active: bool,
    /// Whether the right alcove prop is in an active/flaring FSM state.
    pub right_active: bool,
}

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

/// Rendered hold-to-delete overlay sprite plus optional border tint and shake offsets.
#[derive(Debug, Clone)]
pub struct DeleteFxRender {
    pub sprite: SceneSprite,
    pub border_override: Option<ColorRgba>,
    pub shake_dx: f64,
    pub shake_dy: f64,
}

#[derive(Debug, Clone)]
struct DecodedSprite {
    width: u32,
    height: u32,
    rgba: Arc<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct RuntimeBiomeArt {
    sprites: HashMap<String, DecodedSprite>,
    frame_texture: Option<FrameTextureSpec>,
    backdrop_layers: Option<BackdropLayersSpec>,
    habitat_diorama: Option<HabitatDioramaSpec>,
    hallway_asset: Option<String>,
    hallway_sconces: Option<HallwaySconcesSpec>,
    dressing_room_asset: Option<String>,
    ornaments: Option<BiomeOrnaments>,
    delete_fx_preset: Option<String>,
    biome_auto_hat: Option<String>,
}

/// Immutable instance-local handle to decoded runtime artwork for a validated [`BiomePack`].
///
/// Owned per [`crate::palette::PaletteRegistry`] / [`crate::display_pack_store::DisplayPackStore`]
/// instance so multiple `MuxRuntime` / `BoringShell` instances never share mutable global state.
#[derive(Debug, Clone)]
pub struct BiomeArtHandle {
    id: String,
    inner: Arc<RuntimeBiomeArt>,
}

impl PartialEq for BiomeArtHandle {
    fn eq(&self, other: &Self) -> bool {
        if self.id != other.id {
            return false;
        }
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return true;
        }
        self.inner.sprites.len() == other.inner.sprites.len()
            && self.inner.delete_fx_preset == other.inner.delete_fx_preset
            && self.inner.biome_auto_hat == other.inner.biome_auto_hat
            && self.has_top_bar_underlay() == other.has_top_bar_underlay()
            && self.has_custom_hearts() == other.has_custom_hearts()
            && self.poof_duration_ms() == other.poof_duration_ms()
            && self.poof_style() == other.poof_style()
            && self.inner.sprites.iter().all(|(k, v)| {
                other
                    .inner
                    .sprites
                    .get(k)
                    .is_some_and(|ov| ov.width == v.width && ov.height == v.height && ov.rgba.len() == v.rgba.len())
            })
    }
}

impl BiomeArtHandle {
    /// Decodes a validated runtime [`BiomePack`] from `pack_dir` into an immutable [`BiomeArtHandle`].
    ///
    /// Fails closed if any referenced PNG asset cannot be read (`O_NOFOLLOW`) or decoded.
    pub fn load(pack_dir: &Path, biome: &BiomePack) -> Result<Self, String> {
        let mut sprites = HashMap::new();
        let mut asset_paths: Vec<&str> = Vec::new();

        let hallway_asset = biome
            .rooms
            .as_ref()
            .and_then(|r| r.hallway.as_ref())
            .and_then(|slot| match slot {
                VisualSlot::Path(p) if p.ends_with(".png") => Some(p.clone()),
                _ => None,
            });
        if let Some(ref p) = hallway_asset {
            asset_paths.push(p.as_str());
        }
        let dressing_room_asset = biome
            .rooms
            .as_ref()
            .and_then(|r| r.dressing_room.as_ref())
            .and_then(|slot| match slot {
                VisualSlot::Path(p) if p.ends_with(".png") => Some(p.clone()),
                _ => None,
            });
        if let Some(ref p) = dressing_room_asset {
            asset_paths.push(p.as_str());
        }

        asset_paths.extend(biome.referenced_v2_png_assets());

        for rel in asset_paths {
            if sprites.contains_key(rel) {
                continue;
            }
            let bytes = read_rel_regular_file_nofollow(pack_dir, rel, MAX_BIOME_PNG_BYTES)?;
            let decoded = owo_packs::decode_png_rgba(&bytes)
                .map_err(|e| format!("{rel}: PNG decode failed ({e})"))?;
            sprites.insert(
                rel.to_owned(),
                DecodedSprite {
                    width: decoded.width,
                    height: decoded.height,
                    rgba: Arc::new(decoded.rgba),
                },
            );
        }

        let delete_fx_preset = match &biome.delete_fx {
            Some(DeleteFx::Inline(spec)) => spec.preset.clone(),
            _ => None,
        };

        let art = Arc::new(RuntimeBiomeArt {
            sprites,
            frame_texture: biome.frame_style.as_ref().and_then(|f| f.texture.clone()),
            backdrop_layers: biome.backdrop_fx.as_ref().and_then(|b| b.layers.clone()),
            habitat_diorama: biome
                .rooms
                .as_ref()
                .and_then(|r| r.habitat_diorama.clone()),
            hallway_asset,
            hallway_sconces: biome
                .rooms
                .as_ref()
                .and_then(|r| r.hallway_sconces.clone()),
            dressing_room_asset,
            ornaments: biome.ornaments.clone(),
            delete_fx_preset,
            biome_auto_hat: biome.biome_auto_hat.clone(),
        });

        Ok(Self {
            id: biome.id.clone(),
            inner: art,
        })
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn auto_hat_slug(&self) -> Option<&str> {
        self.inner.biome_auto_hat.as_deref()
    }

    #[must_use]
    pub fn has_top_bar_underlay(&self) -> bool {
        self.inner
            .ornaments
            .as_ref()
            .is_some_and(|o| !o.top_bar_underlay.is_empty())
    }

    #[must_use]
    pub fn has_custom_hearts(&self) -> bool {
        self.inner
            .habitat_diorama
            .as_ref()
            .and_then(|d| d.hearts.as_ref())
            .is_some_and(|h| {
                self.inner.sprites.contains_key(&h.filled_asset)
                    && self.inner.sprites.contains_key(&h.empty_asset)
            })
    }

    #[must_use]
    pub fn poof_duration_ms(&self) -> u64 {
        self.inner
            .habitat_diorama
            .as_ref()
            .and_then(|d| d.poof.as_ref())
            .and_then(|p| p.duration_ms)
            .map_or(DEFAULT_POOF_DURATION_MS, |ms| ms.clamp(160, 600))
    }

    #[must_use]
    pub fn poof_style(&self) -> HabitatPoofStyle {
        self.inner
            .habitat_diorama
            .as_ref()
            .and_then(|d| d.poof.as_ref())
            .map(|p| p.style)
            .unwrap_or(HabitatPoofStyle::Puff)
    }
}

/// Returns the optional auto-hat slug declared by a loaded biome pack (e.g. `"santa"`).
#[must_use]
pub fn biome_auto_hat_slug(art: Option<&BiomeArtHandle>) -> Option<&str> {
    art.and_then(BiomeArtHandle::auto_hat_slug)
}

/// Returns `true` when the loaded biome pack declares top-bar underlay ornaments (e.g. PCB traces).
#[must_use]
pub fn has_top_bar_underlay(art: Option<&BiomeArtHandle>) -> bool {
    art.is_some_and(BiomeArtHandle::has_top_bar_underlay)
}

// =========================================================================
// Helpers (color parsing, seeded animation, sprite lookup)
// =========================================================================

const fn rgb(r: u8, g: u8, b: u8) -> ColorRgba {
    ColorRgba::rgb(r, g, b)
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> ColorRgba {
    ColorRgba::rgba(r, g, b, a)
}

fn color_or_transparent(raw: &str) -> ColorRgba {
    parse_color_rgba(raw).unwrap_or(rgba(0, 0, 0, 0))
}

fn stops3(raw: &[String; 3]) -> [ColorRgba; 3] {
    [
        color_or_transparent(&raw[0]),
        color_or_transparent(&raw[1]),
        color_or_transparent(&raw[2]),
    ]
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

fn smoothstep(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

// =========================================================================
// 1. AMBIENT BACKDROPS (Layer Z_BACKDROP = 0)
// =========================================================================

/// Appends the full-window living pixel backdrop for a runtime-loaded biome at `Z_BACKDROP = 0`.
/// Unloaded biome handles cleanly no-op. Respects `reduce_motion`.
pub fn append_biome_backdrop(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    width: f64,
    height: f64,
    now_ms: u64,
    reduce_motion: bool,
) {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return;
    }
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(layers) = biome.backdrop_layers.as_ref() else {
        return;
    };
    let boot_seed = scene.anim_seed;
    let max_dim = width.max(height);

    for g in &layers.glows {
        let gx = width * g.x_pct;
        let gy = g.y_px.unwrap_or(height * g.y_pct);
        let radius = g
            .radius_px
            .or_else(|| g.radius_pct.map(|p| max_dim * p))
            .unwrap_or(max_dim * 0.4);
        scene.push_glow(SceneGlow::new(
            g.id.clone(),
            gx,
            gy,
            radius,
            stops3(&g.stops),
            Z_BACKDROP,
        ));
    }

    if let Some(b) = &layers.bands {
        if b.step.is_finite() && b.step > 0.0 && b.thickness.is_finite() && b.thickness > 0.0 {
            let col = color_or_transparent(&b.color);
            let mut pos = 0.0;
            let mut idx = 0usize;
            match b.axis {
                BandAxis::Horizontal => {
                    while pos < height {
                        scene.push_quad(
                            SceneQuad::new(
                                format!("{}_{idx}", b.id_prefix),
                                "backdrop",
                                0.0,
                                pos + b.offset,
                                width,
                                b.thickness,
                                col,
                            )
                            .with_z_layer(Z_BACKDROP),
                        );
                        pos += b.step;
                        idx += 1;
                    }
                }
                BandAxis::Vertical => {
                    while pos < width {
                        scene.push_quad(
                            SceneQuad::new(
                                format!("{}_{idx}", b.id_prefix),
                                "backdrop",
                                pos + b.offset,
                                0.0,
                                b.thickness,
                                height,
                                col,
                            )
                            .with_z_layer(Z_BACKDROP),
                        );
                        pos += b.step;
                        idx += 1;
                    }
                }
            }
        }
    }

    if let Some(grid) = &layers.grid {
        append_grid_lines(
            scene,
            &grid.id_prefix,
            width,
            height,
            grid.step,
            color_or_transparent(&grid.h_color),
            color_or_transparent(&grid.v_color),
        );
    }

    if let Some(tile) = &layers.tile_sprite {
        if tile.tile_w > 0 && tile.tile_h > 0 {
            if let Some(spr) = biome.sprites.get(&tile.asset) {
                let tw = f64::from(tile.tile_w);
                let th = f64::from(tile.tile_h);
                let mut ty = 0.0;
                let mut row = 0usize;
                while ty < height {
                    let mut tx = 0.0;
                    let mut col = 0usize;
                    while tx < width {
                        scene.push_sprite(
                            SceneSprite::new(
                                format!("{}_{row}_{col}", tile.id_prefix),
                                Rect::new(tx, ty, tw, th),
                                spr.width,
                                spr.height,
                                Arc::clone(&spr.rgba),
                            )
                            .with_z_layer(Z_BACKDROP),
                        );
                        tx += tw;
                        col += 1;
                    }
                    ty += th;
                    row += 1;
                }
            }
        }
    }

    if let Some(scan) = &layers.scanlines {
        if scan.step.is_finite() && scan.step > 0.0 {
            let shimmer = scan.min_shimmer
                + scan.amp_shimmer
                    * ((seeded_linear_phase(
                        now_ms,
                        boot_seed,
                        "arcade_shimmer",
                        scan.period_ms,
                        reduce_motion,
                    ) * TAU)
                        .sin()
                        * 0.5
                        + 0.5);
            let scan_alpha = (scan.base_alpha * shimmer).round().clamp(0.0, 255.0) as u8;
            let mut y = 0.0;
            let mut idx = 0usize;
            while y < height {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_{idx}", scan.id_prefix),
                        "backdrop",
                        0.0,
                        y,
                        width,
                        scan.thickness,
                        rgba(0, 0, 0, scan_alpha),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                y += scan.step;
                idx += 1;
            }
        }
    }

    for particles in layers
        .particles
        .iter()
        .chain(layers.extra_particles.as_deref())
    {
        append_backdrop_particles(
            scene,
            biome,
            particles,
            width,
            height,
            now_ms,
            reduce_motion,
        );
    }

    if !layers.creatures.is_empty() {
        let bounds = Rect::new(0.0, 0.0, width, height);
        for creature in &layers.creatures {
            let kind = match creature.kind {
                BackdropCreatureKind::Jellyfish => OceanCreatureKind::Jellyfish,
                BackdropCreatureKind::BackdropFish => OceanCreatureKind::BackdropFish,
                BackdropCreatureKind::Manta => OceanCreatureKind::Manta,
            };
            let seed = derive_anim_seed(boot_seed, &creature.id);
            if let Some(pose) = ocean_creature_pose(kind, now_ms, seed, bounds, reduce_motion) {
                if let Some(stops) = &creature.glow_stops {
                    scene.push_glow(SceneGlow::new(
                        format!("{}_glow", creature.id),
                        pose.x + creature.glow_dx,
                        pose.y + creature.glow_dy,
                        creature.glow_radius.unwrap_or(20.0),
                        stops3(stops),
                        Z_BACKDROP,
                    ));
                }
                if let Some(spr) = biome.sprites.get(&creature.frames[pose.frame % 2]) {
                    scene.push_sprite(
                        SceneSprite::new(
                            creature.id.clone(),
                            Rect::new(pose.x, pose.y, creature.draw_w, creature.draw_h),
                            spr.width,
                            spr.height,
                            Arc::clone(&spr.rgba),
                        )
                        .with_flip_x(pose.flip_x)
                        .with_z_layer(Z_BACKDROP),
                    );
                }
            }
        }
    }
}

fn append_backdrop_particles(
    scene: &mut RenderScene,
    biome: &RuntimeBiomeArt,
    particles: &BackdropParticlesSpec,
    width: f64,
    height: f64,
    now_ms: u64,
    reduce_motion: bool,
) {
    let boot_seed = scene.anim_seed;
    match particles {
        BackdropParticlesSpec::Embers {
            id_prefix,
            seed_prefix,
            period_ms,
            steps,
            size,
            color,
            glow_color,
            glow_radius,
            alternate_color,
            alternate_glow_color,
            fade_edges,
            points,
            ..
        } => {
            let base_col = color_or_transparent(color);
            let base_glow = color_or_transparent(glow_color);
            let alt_col = alternate_color
                .as_deref()
                .map(color_or_transparent)
                .unwrap_or(base_col);
            let alt_glow = alternate_glow_color
                .as_deref()
                .map(color_or_transparent)
                .unwrap_or(base_glow);
            for (i, [xp, yp]) in points.iter().enumerate() {
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("{seed_prefix}_{i}"),
                    *period_ms,
                    *steps,
                    reduce_motion,
                );
                let ex = width * xp + 12.0 * p;
                let ey = height * yp - 36.0 * p;
                let (core, halo) = if i % 2 == 0 {
                    (base_col, base_glow)
                } else {
                    (alt_col, alt_glow)
                };
                let alpha = if *fade_edges {
                    if p < 0.15 {
                        ((p / 0.15) * f64::from(core.a)) as u8
                    } else if p > 0.85 {
                        (((1.0 - p) / 0.15) * f64::from(core.a)) as u8
                    } else {
                        core.a
                    }
                } else {
                    core.a
                };
                if alpha == 0 {
                    continue;
                }
                let glow_a0 = if *fade_edges { alpha / 2 } else { halo.a };
                let glow_a1 = if *fade_edges {
                    alpha / 5
                } else {
                    (u16::from(halo.a) / 3) as u8
                };
                scene.push_glow(SceneGlow::new(
                    format!("{id_prefix}_glow_{i}"),
                    ex + size * 0.5,
                    ey + size * 0.5,
                    *glow_radius,
                    [
                        rgba(halo.r, halo.g, halo.b, glow_a0),
                        rgba(halo.r, halo.g, halo.b, glow_a1),
                        rgba(halo.r, halo.g, halo.b, 0),
                    ],
                    Z_BACKDROP,
                ));
                scene.push_quad(
                    SceneQuad::new(
                        format!("{id_prefix}_{i}"),
                        "backdrop",
                        ex,
                        ey,
                        *size,
                        *size,
                        rgba(core.r, core.g, core.b, alpha),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        BackdropParticlesSpec::Stars {
            id_prefix,
            seed_prefix,
            period_ms,
            color,
            points,
            ..
        } => {
            let col = color_or_transparent(color);
            for (i, [xp, yp, sz]) in points.iter().enumerate() {
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("{seed_prefix}_{i}"),
                    *period_ms,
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
                        format!("{id_prefix}_{i}"),
                        "backdrop",
                        width * xp,
                        height * yp,
                        *sz,
                        *sz,
                        rgba(col.r, col.g, col.b, alpha),
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        BackdropParticlesSpec::Snow {
            id_prefix,
            seed_prefix,
            color,
            cols,
            base_period_ms,
            step_period_ms,
            ..
        } => {
            let col = color_or_transparent(color);
            for (i, col_pct) in cols.iter().enumerate() {
                let sz = if i % 3 == 0 { 4.0 } else { 2.0 };
                let dur = base_period_ms + ((i % 5) as u64) * step_period_ms;
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("{seed_prefix}_{i}"),
                    dur,
                    reduce_motion,
                );
                let fx = width * (f64::from(*col_pct) / 100.0) + (p * 12.0).sin() * 6.0;
                let fy = -8.0 + p * (height + 16.0);
                scene.push_quad(
                    SceneQuad::new(format!("{id_prefix}_{i}"), "backdrop", fx, fy, sz, sz, col)
                        .with_z_layer(Z_BACKDROP),
                );
            }
        }
        BackdropParticlesSpec::Bubbles {
            id_prefix,
            seed_prefix,
            fill_color,
            border_color,
            cols,
            base_period_ms,
            step_period_ms,
            ..
        } => {
            let fill = color_or_transparent(fill_color);
            let border = color_or_transparent(border_color);
            for (i, col_pct) in cols.iter().enumerate() {
                let sz = if i % 3 == 0 { 6.0 } else { 4.0 };
                let dur = base_period_ms + ((i % 4) as u64) * step_period_ms;
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("{seed_prefix}_{i}"),
                    dur,
                    reduce_motion,
                );
                let bx = width * (f64::from(*col_pct) / 100.0) + p * 10.0;
                let by = height + 10.0 - p * (height + 24.0);
                scene.push_quad(
                    SceneQuad::new(format!("{id_prefix}_{i}"), "backdrop", bx, by, sz, sz, fill)
                        .with_border(border, 1.5)
                        .with_z_layer(Z_BACKDROP),
                );
            }
        }
        BackdropParticlesSpec::Petals {
            id_prefix,
            seed_prefix,
            color,
            shadow_color,
            cols,
            base_period_ms,
            step_period_ms,
            ..
        } => {
            let col = color_or_transparent(color);
            let sh = color_or_transparent(shadow_color);
            for (i, col_pct) in cols.iter().enumerate() {
                let dur = base_period_ms + ((i % 4) as u64) * step_period_ms;
                let p = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("{seed_prefix}_{i}"),
                    dur,
                    reduce_motion,
                );
                let px = width * (f64::from(*col_pct) / 100.0) + (p * TAU).sin() * 18.0;
                let py = -10.0 + p * (height + 20.0);
                scene.push_quad(
                    SceneQuad::new(
                        format!("{id_prefix}_sh_{i}"),
                        "backdrop",
                        px + 2.0,
                        py + 2.0,
                        6.0,
                        4.0,
                        sh,
                    )
                    .with_z_layer(Z_BACKDROP),
                );
                scene.push_quad(
                    SceneQuad::new(
                        format!("{id_prefix}_{i}"),
                        "backdrop",
                        px,
                        py,
                        6.0,
                        4.0,
                        col,
                    )
                    .with_z_layer(Z_BACKDROP),
                );
            }
        }
        BackdropParticlesSpec::Fireworks {
            id_prefix,
            seed_prefix,
            period_ms,
            bursts,
            ..
        } => {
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
            for (bi, b) in bursts.iter().enumerate() {
                let c1 = color_or_transparent(&b.c1);
                let c2 = color_or_transparent(&b.c2);
                let p = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("{seed_prefix}_{bi}"),
                    *period_ms,
                    10,
                    reduce_motion,
                );
                let spread = if reduce_motion { 0.55 } else { p };
                let alpha = ((1.0 - spread * 0.75) * 240.0).clamp(40.0, 240.0) as u8;
                let cx = width * b.x_pct;
                let cy = height * b.y_pct;
                for (di, (dx, dy)) in dirs.iter().enumerate() {
                    let col = if di % 2 == 0 { c1 } else { c2 };
                    scene.push_quad(
                        SceneQuad::new(
                            format!("{id_prefix}_{bi}_{di}"),
                            "backdrop",
                            cx + dx * spread,
                            cy + dy * spread,
                            4.0,
                            4.0,
                            rgba(col.r, col.g, col.b, alpha),
                        )
                        .with_z_layer(Z_BACKDROP),
                    );
                }
            }
        }
        BackdropParticlesSpec::Bats {
            id_prefix,
            seed_prefix,
            asset,
            draw_w,
            draw_h,
            lanes,
            ..
        } => {
            if let Some(spr) = biome.sprites.get(asset) {
                for (i, lane) in lanes.iter().enumerate() {
                    let p = seeded_linear_phase(
                        now_ms,
                        boot_seed,
                        &format!("{seed_prefix}_{i}"),
                        lane.period_ms,
                        reduce_motion,
                    );
                    let bx = -32.0 + p * (width + 64.0);
                    let by = height * lane.y_pct + (p * 2.0 * TAU).sin() * 8.0;
                    scene.push_sprite(
                        SceneSprite::new(
                            format!("{id_prefix}_{i}"),
                            Rect::new(bx, by, *draw_w, *draw_h),
                            spr.width,
                            spr.height,
                            Arc::clone(&spr.rgba),
                        )
                        .with_z_layer(Z_BACKDROP),
                    );
                }
            }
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

// =========================================================================
// 2. INTERIOR FRAME TEXTURES
// =========================================================================

/// Appends the biome's declarative interior frame texture (if declared by the loaded pack).
pub fn append_biome_frame_texture(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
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
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(tex) = biome.frame_texture.as_ref() else {
        return;
    };
    let col = color_or_transparent(&tex.color);
    match tex.kind {
        FrameTextureKind::Dots => {
            if tex.step_x <= 0.0 || tex.step_y <= 0.0 {
                return;
            }
            let mut y = inner.y + tex.offset_y;
            let mut row = 0usize;
            while y + tex.height <= inner.bottom() {
                let mut x = inner.x + tex.offset_x;
                let mut col_idx = 0usize;
                while x + tex.width <= inner.right() {
                    scene.push_quad(
                        SceneQuad::new(
                            format!("{}_{row}_{col_idx}", tex.id_prefix),
                            "decoration",
                            x,
                            y,
                            tex.width,
                            tex.height,
                            col,
                        )
                        .with_z_layer(z_layer),
                    );
                    x += tex.step_x;
                    col_idx += 1;
                }
                y += tex.step_y;
                row += 1;
            }
        }
        FrameTextureKind::HLines => {
            if tex.step_y <= 0.0 {
                return;
            }
            let mut y = inner.y + tex.offset_y;
            let mut idx = 0usize;
            while y < inner.bottom() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_{idx}", tex.id_prefix),
                        "decoration",
                        inner.x,
                        y,
                        inner.width,
                        tex.height,
                        col,
                    )
                    .with_z_layer(z_layer),
                );
                y += tex.step_y;
                idx += 1;
            }
        }
        FrameTextureKind::VLines => {
            if tex.step_x <= 0.0 {
                return;
            }
            let mut x = inner.x + tex.offset_x;
            let mut idx = 0usize;
            while x < inner.right() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_{idx}", tex.id_prefix),
                        "decoration",
                        x,
                        inner.y,
                        tex.width,
                        inner.height,
                        col,
                    )
                    .with_z_layer(z_layer),
                );
                x += tex.step_x;
                idx += 1;
            }
        }
        FrameTextureKind::Grid => {
            if tex.step_x <= 0.0 || tex.step_y <= 0.0 {
                return;
            }
            let mut y = inner.y + tex.offset_y;
            let mut yi = 0usize;
            while y < inner.bottom() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_h_{yi}", tex.id_prefix),
                        "decoration",
                        inner.x,
                        y,
                        inner.width,
                        tex.height,
                        col,
                    )
                    .with_z_layer(z_layer),
                );
                y += tex.step_y;
                yi += 1;
            }
            let mut x = inner.x + tex.offset_x;
            let mut xi = 0usize;
            while x < inner.right() {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_v_{xi}", tex.id_prefix),
                        "decoration",
                        x,
                        inner.y,
                        tex.width,
                        inner.height,
                        col,
                    )
                    .with_z_layer(z_layer),
                );
                x += tex.step_x;
                xi += 1;
            }
        }
    }
}

// =========================================================================
// 3. PRIMARY CHROME, TOP-BAR UNDERLAY & MODAL ORNAMENTS
// =========================================================================

/// Appends any top-bar underlay ornaments declared by the loaded biome pack behind controls.
pub fn append_top_bar_underlay(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    top: Rect,
    z: u8,
) {
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(ornaments) = biome.ornaments.as_ref() else {
        return;
    };
    for p in &ornaments.top_bar_underlay {
        render_ornament_placement(scene, biome, p, top, None, 0, true, z);
    }
}

/// Appends per-biome mounted frame ornaments across the primary chrome panels at `Z_CHROME_ORNAMENT = 20`.
pub fn append_primary_frame_ornaments(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    frames: PrimaryFrameRects,
    now_ms: u64,
    reduce_motion: bool,
) {
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(ornaments) = biome.ornaments.as_ref() else {
        return;
    };
    for p in &ornaments.primary {
        let target_rect = match p.target {
            OrnamentTarget::TopBar => Some(frames.top_bar),
            OrnamentTarget::LeftRail => Some(frames.left_rail),
            OrnamentTarget::MainTerm => Some(frames.main_term),
            OrnamentTarget::RightPanel => frames.right_panel,
            OrnamentTarget::Modal => None,
        };
        if let Some(rect) = target_rect {
            render_ornament_placement(
                scene,
                biome,
                p,
                rect,
                Some(frames),
                now_ms,
                reduce_motion,
                Z_CHROME_ORNAMENT,
            );
        }
    }
}

/// Appends per-biome overgrowth ornaments around a centered modal at `Z_MODAL_ORNAMENT = 60`.
pub fn append_modal_ornaments(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    modal_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
) {
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(ornaments) = biome.ornaments.as_ref() else {
        return;
    };
    for p in &ornaments.modal {
        render_ornament_placement(
            scene,
            biome,
            p,
            modal_rect,
            None,
            now_ms,
            reduce_motion,
            Z_MODAL_ORNAMENT,
        );
    }
}

fn anchor_origin(rect: Rect, anchor: OrnamentAnchor, dx: f64, dy: f64) -> (f64, f64) {
    match anchor {
        OrnamentAnchor::Tl | OrnamentAnchor::TopSpan | OrnamentAnchor::Rect => {
            (rect.x + dx, rect.y + dy)
        }
        OrnamentAnchor::Tr => (rect.right() + dx, rect.y + dy),
        OrnamentAnchor::Bl | OrnamentAnchor::BottomSpan => (rect.x + dx, rect.bottom() + dy),
        OrnamentAnchor::Br => (rect.right() + dx, rect.bottom() + dy),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_ornament_placement(
    scene: &mut RenderScene,
    biome: &RuntimeBiomeArt,
    p: &OrnamentPlacement,
    rect: Rect,
    frames: Option<PrimaryFrameRects>,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    let (ox, oy) = anchor_origin(rect, p.anchor, p.dx, p.dy);

    match &p.spec {
        OrnamentSpec::Sprite {
            frames: sprite_frames,
            draw_w,
            draw_h,
            stretch_to_width,
            width_pad,
            period_ms,
            jitter_pct,
            sway_px,
            sway_period_ms,
            glow,
            ..
        } => {
            let sway = match (sway_px, sway_period_ms) {
                (Some(px), Some(period)) if *px > 0.0 && *period > 0 => {
                    (seeded_linear_phase(now_ms, boot_seed, &p.id, *period, reduce_motion) * TAU)
                        .sin()
                        * px
                }
                _ => 0.0,
            };
            let x = ox + sway;
            let y = oy;

            if let Some(g) = glow {
                push_ornament_glow(scene, &p.id, x, y, g, now_ms, reduce_motion, z);
            }

            let frame_idx = if sprite_frames.len() <= 1 {
                0
            } else if let Some(period) = period_ms {
                let jitter = jitter_pct.unwrap_or(12);
                let anim = OrganicAnim::new(*period, jitter);
                let seed = derive_anim_seed(boot_seed, &p.id);
                (anim.step(now_ms, seed, sprite_frames.len() as u64, reduce_motion) as usize)
                    % sprite_frames.len()
            } else {
                0
            };

            if let Some(asset) = sprite_frames.get(frame_idx) {
                if let Some(spr) = biome.sprites.get(asset) {
                    let w = if *stretch_to_width {
                        rect.width + *width_pad
                    } else {
                        *draw_w
                    };
                    scene.push_sprite(
                        SceneSprite::new(
                            p.id.clone(),
                            Rect::new(x, y, w, *draw_h),
                            spr.width,
                            spr.height,
                            Arc::clone(&spr.rgba),
                        )
                        .with_flip_x(p.flip_x)
                        .with_z_layer(z),
                    );
                }
            }
        }
        OrnamentSpec::FourCornersSprite {
            asset,
            draw_w,
            draw_h,
            inset,
            ..
        } => {
            if let Some(spr) = biome.sprites.get(asset) {
                let corners = [
                    ("tl", rect.x + inset, rect.y + inset),
                    ("tr", rect.right() - inset - draw_w, rect.y + inset),
                    ("bl", rect.x + inset, rect.bottom() - inset - draw_h),
                    (
                        "br",
                        rect.right() - inset - draw_w,
                        rect.bottom() - inset - draw_h,
                    ),
                ];
                for (suffix, sx, sy) in corners {
                    scene.push_sprite(
                        SceneSprite::new(
                            format!("{}_{suffix}", p.id),
                            Rect::new(sx, sy, *draw_w, *draw_h),
                            spr.width,
                            spr.height,
                            Arc::clone(&spr.rgba),
                        )
                        .with_z_layer(z),
                    );
                }
            }
        }
        OrnamentSpec::TiledBanner {
            asset,
            swag_w,
            swag_h,
            bulb_colors,
            bulb_period_ms,
            star_color,
            star_period_ms,
            ..
        } => {
            if let Some(spr) = biome.sprites.get(asset) {
                let width = rect.width;
                let count = ((width / 136.0).round() as usize).clamp(1, 10);
                let step = width / (count as f64);
                let draw_w = swag_w.min(step);
                let bulb_z = z.saturating_add(1);
                let parsed_bulbs: Vec<ColorRgba> = bulb_colors
                    .iter()
                    .map(|c| color_or_transparent(c))
                    .collect();

                for i in 0..count {
                    let sx = ox + (i as f64) * step + (step - draw_w) * 0.5;
                    scene.push_sprite(
                        SceneSprite::new(
                            format!("{}_sw_{i}", p.id),
                            Rect::new(sx, oy, draw_w, *swag_h),
                            spr.width,
                            spr.height,
                            Arc::clone(&spr.rgba),
                        )
                        .with_z_layer(z),
                    );
                    if !parsed_bulbs.is_empty() {
                        let period = bulb_period_ms.unwrap_or(1_300);
                        let c1 = parsed_bulbs[i % parsed_bulbs.len()];
                        let c2 = parsed_bulbs[(i + 2) % parsed_bulbs.len()];
                        let b1_on = seeded_step_phase(
                            now_ms,
                            boot_seed,
                            &format!("{}_garland_bulb_{i}_a", p.id),
                            period,
                            2,
                            reduce_motion,
                        ) < 0.5;
                        let b2_on = seeded_step_phase(
                            now_ms,
                            boot_seed,
                            &format!("{}_garland_bulb_{i}_b", p.id),
                            period,
                            2,
                            reduce_motion,
                        ) < 0.5;
                        let b1x = sx + draw_w * 0.22;
                        let b1y = oy + 11.0;
                        if b1_on {
                            scene.push_glow(SceneGlow::new(
                                format!("{}_b1g_{i}", p.id),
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
                                format!("{}_b1_{i}", p.id),
                                "ornament",
                                b1x,
                                b1y,
                                6.0,
                                6.0,
                                rgba(c1.r, c1.g, c1.b, if b1_on { 255 } else { 110 }),
                            )
                            .with_z_layer(bulb_z),
                        );
                        let b2x = sx + draw_w * 0.66;
                        let b2y = oy + 13.0;
                        if b2x + 6.0 <= ox + width {
                            if b2_on {
                                scene.push_glow(SceneGlow::new(
                                    format!("{}_b2g_{i}", p.id),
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
                                    format!("{}_b2_{i}", p.id),
                                    "ornament",
                                    b2x,
                                    b2y,
                                    6.0,
                                    6.0,
                                    rgba(c2.r, c2.g, c2.b, if b2_on { 255 } else { 110 }),
                                )
                                .with_z_layer(bulb_z),
                            );
                        }
                    }
                    if let Some(sc_raw) = star_color {
                        let sc = color_or_transparent(sc_raw);
                        let period = star_period_ms.unwrap_or(1_200);
                        let on = seeded_step_phase(
                            now_ms,
                            boot_seed,
                            &format!("{}_star_{i}", p.id),
                            period,
                            2,
                            reduce_motion,
                        ) < 0.5;
                        scene.push_quad(
                            SceneQuad::new(
                                format!("{}_star_{i}", p.id),
                                "ornament",
                                sx + draw_w * 0.5 - 3.0,
                                oy + 17.0,
                                6.0,
                                6.0,
                                rgba(sc.r, sc.g, sc.b, if on { 255 } else { 110 }),
                            )
                            .with_z_layer(bulb_z),
                        );
                    }
                }
            }
        }
        OrnamentSpec::LedBank {
            bg, border, leds, ..
        } => {
            scene.push_quad(
                SceneQuad::new(
                    p.id.clone(),
                    "ornament",
                    ox,
                    oy,
                    49.0,
                    14.0,
                    color_or_transparent(bg),
                )
                .with_border(color_or_transparent(border), 1.0)
                .with_z_layer(z),
            );
            let led_z = z.saturating_add(1);
            for (i, led) in leds.iter().enumerate() {
                let col = color_or_transparent(&led.color);
                let on = seeded_step_phase(
                    now_ms,
                    boot_seed,
                    &format!("{}_space_led_{i}", p.id),
                    led.period_ms,
                    2,
                    reduce_motion,
                ) < 0.5;
                let lx = ox + 6.0 + (i as f64) * 11.0;
                let ly = oy + 4.0;
                if on {
                    scene.push_glow(SceneGlow::new(
                        format!("{}_lg_{i}", p.id),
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
                        format!("{}_l_{i}", p.id),
                        "ornament",
                        lx,
                        ly,
                        6.0,
                        6.0,
                        rgba(col.r, col.g, col.b, if on { 255 } else { 64 }),
                    )
                    .with_z_layer(led_z),
                );
            }
        }
        OrnamentSpec::KeycapCharms {
            pin_color,
            border_color,
            charms,
            ..
        } => {
            let pin = color_or_transparent(pin_color);
            let border = color_or_transparent(border_color);
            for (i, ch) in charms.iter().enumerate() {
                let sway = (seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("{}_charm_{i}", p.id),
                    3_200,
                    reduce_motion,
                ) * TAU)
                    .sin()
                    * 1.5;
                let cx = ox + (i as f64) * 26.0 + sway;
                let bg = color_or_transparent(&ch.bg);
                let fg = color_or_transparent(&ch.fg);
                scene.push_quad(
                    SceneQuad::new(format!("{}_pin_{i}", p.id), "ornament", cx + 8.0, oy, 2.0, 6.0, pin)
                        .with_z_layer(z),
                );
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_cap_{i}", p.id),
                        "ornament",
                        cx,
                        oy + 6.0,
                        18.0,
                        18.0,
                        bg,
                    )
                    .with_border(border, 2.0)
                    .with_shadow(2.0, 2.0, 115)
                    .with_z_layer(z),
                );
                if let Some(label) = &ch.label {
                    scene.push_text(
                        SceneText::new(
                            format!("{}_txt_{i}", p.id),
                            Rect::new(cx, oy + 6.0, 18.0, 18.0),
                            label.clone(),
                            10.0,
                            true,
                            fg,
                            TextAlign::Center,
                        )
                        .with_z_layer(z),
                    );
                } else if ch.icon.as_deref() == Some("cmd") {
                    scene.push_sprite(px_icon_sprite(
                        &format!("{}_cmd_{i}", p.id),
                        PxIcon::Cmd,
                        cx + 4.0,
                        oy + 10.0,
                        10.0,
                        Some(fg),
                        z,
                    ));
                }
            }
        }
        OrnamentSpec::SonarBeacon {
            color, period_ms, ..
        } => {
            let col = color_or_transparent(color);
            let phase = seeded_step_phase(now_ms, boot_seed, &p.id, *period_ms, 6, reduce_motion);
            let ring_size = 8.0 + phase * 14.0;
            let ring_alpha = ((1.0 - phase) * 230.0) as u8;
            let cx = ox + 8.0;
            let cy = oy + 8.0;
            scene.push_glow(SceneGlow::new(
                format!("{}_glow", p.id),
                cx,
                cy,
                10.0,
                [
                    rgba(col.r, col.g, col.b, 150),
                    rgba(col.r, col.g, col.b, 50),
                    rgba(col.r, col.g, col.b, 0),
                ],
                z,
            ));
            if ring_alpha > 10 {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_ring", p.id),
                        "ornament",
                        cx - ring_size * 0.5,
                        cy - ring_size * 0.5,
                        ring_size,
                        ring_size,
                        rgba(0, 0, 0, 0),
                    )
                    .with_border(rgba(col.r, col.g, col.b, ring_alpha), 2.0)
                    .with_z_layer(z),
                );
            }
            scene.push_quad(
                SceneQuad::new(
                    format!("{}_core", p.id),
                    "ornament",
                    cx - 3.0,
                    cy - 3.0,
                    6.0,
                    6.0,
                    col,
                )
                .with_z_layer(z),
            );
        }
        OrnamentSpec::ArcadeHud {
            bg,
            border,
            heart_asset,
            coin_asset,
            led_color,
            led_period_ms,
            ..
        } => {
            scene.push_quad(
                SceneQuad::new(
                    p.id.clone(),
                    "ornament",
                    ox,
                    oy,
                    52.0,
                    18.0,
                    color_or_transparent(bg),
                )
                .with_border(color_or_transparent(border), 1.0)
                .with_z_layer(z),
            );
            if let Some(spr) = biome.sprites.get(heart_asset) {
                scene.push_sprite(
                    SceneSprite::new(
                        format!("{}_heart", p.id),
                        Rect::new(ox + 6.0, oy + 3.0, 14.0, 12.0),
                        spr.width,
                        spr.height,
                        Arc::clone(&spr.rgba),
                    )
                    .with_z_layer(z),
                );
            }
            if let Some(spr) = biome.sprites.get(coin_asset) {
                scene.push_sprite(
                    SceneSprite::new(
                        format!("{}_coin", p.id),
                        Rect::new(ox + 25.0, oy + 3.0, 12.0, 12.0),
                        spr.width,
                        spr.height,
                        Arc::clone(&spr.rgba),
                    )
                    .with_z_layer(z),
                );
            }
            let led_col = color_or_transparent(led_color);
            let led_on = seeded_step_phase(
                now_ms,
                boot_seed,
                &format!("{}_led", p.id),
                *led_period_ms,
                2,
                reduce_motion,
            ) < 0.5;
            scene.push_quad(
                SceneQuad::new(
                    format!("{}_led", p.id),
                    "ornament",
                    ox + 42.0,
                    oy + 6.0,
                    6.0,
                    6.0,
                    rgba(led_col.r, led_col.g, led_col.b, if led_on { 255 } else { 80 }),
                )
                .with_z_layer(z),
            );
        }
        OrnamentSpec::RoamingSpider {
            frames: spider_frames,
            corner_flip_x,
            span_x_mode,
            span_x_param,
            span_x_max,
            drop_y,
            sprite_w,
            sprite_h,
            silk_color,
            ..
        } => {
            let max_span = if span_x_max.is_finite() {
                span_x_max.max(0.0)
            } else {
                0.0
            };
            let span_x = match span_x_mode {
                SpanXMode::WidthMinus => (rect.width - *span_x_param).clamp(0.0, max_span),
                SpanXMode::WidthFrac => (rect.width * *span_x_param).clamp(0.0, max_span),
            };
            push_roaming_spider(
                scene,
                biome,
                &p.id,
                spider_frames,
                RoamingSpiderSpec {
                    anchor_x: ox,
                    anchor_y: oy,
                    corner_flip_x: *corner_flip_x,
                    span_x,
                    drop_y: *drop_y,
                    sprite_w: *sprite_w,
                    sprite_h: *sprite_h,
                    silk_color: color_or_transparent(silk_color),
                },
                now_ms,
                reduce_motion,
                z,
            );
        }
        OrnamentSpec::GutterPetals {
            color,
            shadow_color,
            ..
        } => {
            if let Some(f) = frames {
                let col = color_or_transparent(color);
                let sh = color_or_transparent(shadow_color);
                let p0 = (seeded_linear_phase(now_ms, boot_seed, "gutter_petal_0", 5_600, reduce_motion)
                    * TAU)
                    .sin()
                    * 2.5;
                let p1 = (seeded_linear_phase(now_ms, boot_seed, "gutter_petal_1", 6_400, reduce_motion)
                    * TAU)
                    .sin()
                    * 2.5;
                let p2 = (seeded_linear_phase(now_ms, boot_seed, "gutter_petal_2", 5_200, reduce_motion)
                    * TAU)
                    .sin()
                    * 2.0;
                let mut spots = vec![
                    (f.left_rail.x + 56.0 + p0, f.top_bar.bottom() + 2.0),
                    (f.left_rail.right() + 2.0, f.left_rail.y + 168.0 + p1 * 4.0),
                    ((f.left_rail.x - 9.0).max(2.0), f.left_rail.y + 320.0 + p2 * 4.0),
                ];
                if let Some(rp) = f.right_panel {
                    spots.push((f.main_term.right() + 2.0, rp.y + 210.0 + p0 * 4.0));
                    spots.push((rp.x + 72.0 + p2, f.top_bar.bottom() + 2.0));
                }
                for (i, (px, py)) in spots.into_iter().enumerate() {
                    scene.push_quad(
                        SceneQuad::new(
                            format!("{}_sh_{i}", p.id),
                            "ornament",
                            px + 2.0,
                            py + 2.0,
                            6.0,
                            4.0,
                            sh,
                        )
                        .with_z_layer(z),
                    );
                    scene.push_quad(
                        SceneQuad::new(
                            format!("{}_{i}", p.id),
                            "ornament",
                            px,
                            py,
                            6.0,
                            4.0,
                            col,
                        )
                        .with_z_layer(z),
                    );
                }
            }
        }
        OrnamentSpec::ModalPetals {
            color,
            period_ms,
            x_fracs,
            ..
        } => {
            let col = color_or_transparent(color);
            for (i, xp) in x_fracs.iter().enumerate() {
                let phase = seeded_linear_phase(
                    now_ms,
                    boot_seed,
                    &format!("{}_{i}", p.id),
                    *period_ms,
                    reduce_motion,
                );
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_{i}", p.id),
                        "ornament",
                        rect.x + rect.width * xp,
                        rect.y + phase * (rect.height * 0.6),
                        6.0,
                        4.0,
                        col,
                    )
                    .with_z_layer(z),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_ornament_glow(
    scene: &mut RenderScene,
    id: &str,
    x: f64,
    y: f64,
    g: &OrnamentGlowSpec,
    now_ms: u64,
    reduce_motion: bool,
    z: u8,
) {
    let boot_seed = scene.anim_seed;
    let base_stops = stops3(&g.stops);
    let mode = g.pulse_mode.unwrap_or(GlowPulseMode::Static);
    let period = g.pulse_period_ms.unwrap_or(500);

    let (scale, alpha_mult) = match mode {
        GlowPulseMode::Static => (1.0, 1.0),
        GlowPulseMode::Step3 => {
            let p = seeded_step_phase(now_ms, boot_seed, &format!("{id}_glow"), period, 3, reduce_motion);
            let s = g.min_scale.unwrap_or(1.0) + g.amp_scale.unwrap_or(0.0) * p;
            let a = g.min_alpha.unwrap_or(1.0) + g.amp_alpha.unwrap_or(0.0) * p;
            (s, a)
        }
        GlowPulseMode::Sine => {
            let phase = seeded_linear_phase(now_ms, boot_seed, id, period, reduce_motion);
            let wave = (phase * TAU).sin() * 0.5 + 0.5;
            let s = g.min_scale.unwrap_or(1.0) + g.amp_scale.unwrap_or(0.0) * wave;
            let a = g.min_alpha.unwrap_or(1.0) + g.amp_alpha.unwrap_or(0.0) * wave;
            (s, a)
        }
        GlowPulseMode::Wave6 => {
            let phase = seeded_step_phase(now_ms, boot_seed, id, period, 6, reduce_motion);
            let wave = 0.5 + 0.5 * (phase * TAU).sin();
            let s = g.min_scale.unwrap_or(1.0) + g.amp_scale.unwrap_or(0.0) * wave;
            let a = g.min_alpha.unwrap_or(1.0) + g.amp_alpha.unwrap_or(0.0) * wave;
            (s, a)
        }
    };

    let scaled = [
        rgba(
            base_stops[0].r,
            base_stops[0].g,
            base_stops[0].b,
            (f64::from(base_stops[0].a) * alpha_mult).round().clamp(0.0, 255.0) as u8,
        ),
        rgba(
            base_stops[1].r,
            base_stops[1].g,
            base_stops[1].b,
            (f64::from(base_stops[1].a) * alpha_mult).round().clamp(0.0, 255.0) as u8,
        ),
        rgba(base_stops[2].r, base_stops[2].g, base_stops[2].b, 0),
    ];

    scene.push_glow(SceneGlow::new(
        format!("{id}_glow"),
        x + g.dx,
        y + g.dy,
        g.radius * scale,
        scaled,
        z,
    ));
}

// =========================================================================
// 4. HABITAT ROOM DIORAMAS, HELPER HALLWAY & DRESSING ROOM
// =========================================================================

/// Renders the full biome-specific pixel diorama inside the `268x92` habitat stage.
pub fn append_habitat_room_scene(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    stage_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
) {
    append_habitat_room_scene_with_props(
        scene,
        art,
        stage_rect,
        now_ms,
        reduce_motion,
        HabitatPropRenderState::default(),
    );
}

/// Renders the habitat diorama while projecting active Prop FSM states into left/right prop
/// animation cadence and accent glows.
pub fn append_habitat_room_scene_with_props(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    stage_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
    props: HabitatPropRenderState,
) {
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(diorama) = biome.habitat_diorama.as_ref() else {
        return;
    };
    let boot_seed = scene.anim_seed;
    let z = Z_PANEL;

    let left_period = if props.left_active {
        140
    } else {
        diorama.prop_left_period_ms.unwrap_or(360)
    };
    let right_period = if props.right_active {
        140
    } else {
        diorama.prop_right_period_ms.unwrap_or(360)
    };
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

    let [sky_top, sky_mid, sky_bot] = stops3(&diorama.sky_stops);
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

    if let Some(ground) = biome.sprites.get(&diorama.ground_asset) {
        scene.push_sprite(
            SceneSprite::new(
                "hab_ground",
                Rect::new(
                    stage_rect.x,
                    stage_rect.bottom() - 20.0,
                    stage_rect.width,
                    20.0,
                ),
                ground.width,
                ground.height,
                Arc::clone(&ground.rgba),
            )
            .with_z_layer(z),
        );
    }

    for extra in &diorama.extras {
        match extra {
            HabitatExtraSpec::SwayingKelp {
                id,
                anchor,
                dx,
                dy_from_bottom,
                flip_x,
                draw_w,
                draw_h,
                frames,
                period_ms,
                ..
            } if stage_rect.width >= 120.0 && !frames.is_empty() => {
                let anim = OrganicAnim::new(*period_ms, 14);
                let seed = derive_anim_seed(boot_seed, id);
                let frame =
                    (anim.step(now_ms, seed, frames.len() as u64, reduce_motion) as usize)
                        % frames.len();
                if let Some(spr) = biome.sprites.get(&frames[frame]) {
                    let x = match anchor {
                        HorizontalAnchor::Left => stage_rect.x + dx,
                        HorizontalAnchor::Right => stage_rect.right() + dx,
                    };
                    scene.push_sprite(
                        SceneSprite::new(
                            id.clone(),
                            Rect::new(x, stage_rect.bottom() - dy_from_bottom, *draw_w, *draw_h),
                            spr.width,
                            spr.height,
                            Arc::clone(&spr.rgba),
                        )
                        .with_flip_x(*flip_x)
                        .with_z_layer(z),
                    );
                }
            }
            HabitatExtraSpec::SwimmingFish {
                id,
                frames,
                draw_w,
                draw_h,
                ..
            } if stage_rect.width >= 120.0 => {
                let seed = derive_anim_seed(boot_seed, id);
                if let Some(pose) = ocean_creature_pose(
                    OceanCreatureKind::HabitatFish,
                    now_ms,
                    seed,
                    stage_rect,
                    reduce_motion,
                ) {
                    if let Some(spr) = biome.sprites.get(&frames[pose.frame % 2]) {
                        scene.push_sprite(
                            SceneSprite::new(
                                id.clone(),
                                Rect::new(pose.x, pose.y, *draw_w, *draw_h),
                                spr.width,
                                spr.height,
                                Arc::clone(&spr.rgba),
                            )
                            .with_flip_x(pose.flip_x)
                            .with_z_layer(z),
                        );
                    }
                }
            }
            HabitatExtraSpec::SwayingKelp { .. }
            | HabitatExtraSpec::SwimmingFish { .. }
            | HabitatExtraSpec::CornerSpider { .. } => {}
        }
    }

    let prop_y = stage_rect.bottom() - 56.0;
    let left_x = stage_rect.x + 8.0;
    let right_x = stage_rect.right() - 40.0;
    let acc = color_or_transparent(&diorama.accent_color);
    let sub = color_or_transparent(&diorama.sub_color);

    if props.left_active {
        scene.push_glow(SceneGlow::new(
            "hab_prop_left_glow",
            left_x + 16.0,
            prop_y + 18.0,
            24.0,
            [
                rgba(acc.r, acc.g, acc.b, 112),
                rgba(acc.r, acc.g, acc.b, 44),
                rgba(acc.r, acc.g, acc.b, 0),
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
                rgba(sub.r, sub.g, sub.b, 112),
                rgba(sub.r, sub.g, sub.b, 44),
                rgba(sub.r, sub.g, sub.b, 0),
            ],
            z,
        ));
    }

    let left_asset = &diorama.prop_left_frames[usize::from(alt_left)];
    if let Some(spr) = biome.sprites.get(left_asset) {
        scene.push_sprite(
            SceneSprite::new(
                "hab_prop_left",
                Rect::new(left_x, prop_y, 32.0, 40.0),
                spr.width,
                spr.height,
                Arc::clone(&spr.rgba),
            )
            .with_z_layer(z),
        );
    }
    let right_asset = &diorama.prop_right_frames[usize::from(alt_right)];
    if let Some(spr) = biome.sprites.get(right_asset) {
        scene.push_sprite(
            SceneSprite::new(
                "hab_prop_right",
                Rect::new(right_x, prop_y, 32.0, 40.0),
                spr.width,
                spr.height,
                Arc::clone(&spr.rgba),
            )
            .with_z_layer(z),
        );
    }

    for extra in &diorama.extras {
        if let HabitatExtraSpec::CornerSpider {
            web_id,
            web_asset,
            spider_id,
            spider_frames,
            silk_color,
            ..
        } = extra
        {
            if let Some(web) = biome.sprites.get(web_asset) {
                scene.push_sprite(
                    SceneSprite::new(
                        web_id.clone(),
                        Rect::new(stage_rect.right() - 22.0, stage_rect.y, 22.0, 22.0),
                        web.width,
                        web.height,
                        Arc::clone(&web.rgba),
                    )
                    .with_flip_x(true)
                    .with_z_layer(z),
                );
            }
            push_roaming_spider(
                scene,
                biome,
                spider_id,
                spider_frames,
                RoamingSpiderSpec {
                    anchor_x: stage_rect.right() - 14.0,
                    anchor_y: stage_rect.y + 1.0,
                    corner_flip_x: true,
                    span_x: (stage_rect.width * 0.14).clamp(0.0, 36.0),
                    drop_y: (stage_rect.height * 0.26).clamp(0.0, 24.0),
                    sprite_w: 13.5,
                    sprite_h: 10.5,
                    silk_color: color_or_transparent(silk_color),
                },
                now_ms,
                reduce_motion,
                z,
            );
        }
    }
}

/// Maximum number of biome-styled Buddy hearts rendered along the bottom of the habitat diorama.
pub const HABITAT_HEARTS_MAX: u8 = 3;

/// Integer `2x` logical draw width (`9px * 2 = 18px`) of each `9x8` Minecraft-style heart sprite.
pub const HABITAT_HEART_DRAW_W: f64 = 18.0;

/// Integer `2x` logical draw height (`8px * 2 = 16px`) of each `9x8` Minecraft-style heart sprite.
pub const HABITAT_HEART_DRAW_H: f64 = 16.0;

/// Horizontal pixel gap between adjacent hearts.
pub const HABITAT_HEART_GAP: f64 = 3.0;

type FallbackHeartCacheKey = (bool, [u8; 4], [u8; 4]);

fn fallback_heart_cache() -> &'static RwLock<HashMap<FallbackHeartCacheKey, Arc<Vec<u8>>>> {
    static CACHE: OnceLock<RwLock<HashMap<FallbackHeartCacheKey, Arc<Vec<u8>>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn fallback_heart_rgba(filled: bool, accent: ColorRgba, border: ColorRgba) -> Arc<Vec<u8>> {
    let key = (
        filled,
        [accent.r, accent.g, accent.b, accent.a],
        [border.r, border.g, border.b, border.a],
    );
    if let Ok(guard) = fallback_heart_cache().read() {
        if let Some(hit) = guard.get(&key) {
            return Arc::clone(hit);
        }
    }
    const GRID: [&[u8; 9]; 8] = [
        b".OO...OO.",
        b"OHFO.OFFO",
        b"OFFFOFFFO",
        b"OFFFFFFSO",
        b".OFFFFSO.",
        b"..OFFSO..",
        b"...OSO...",
        b"....O....",
    ];
    let mut canvas = PixelCanvas::new(9, 8);
    let outline = if filled {
        ColorRgba::rgb(0x14, 0x10, 0x16)
    } else {
        border
    };
    let highlight = ColorRgba::rgb(0xff, 0xf8, 0xf0);
    let shade = ColorRgba::rgb(
        (u16::from(accent.r) * 7 / 10) as u8,
        (u16::from(accent.g) * 7 / 10) as u8,
        (u16::from(accent.b) * 7 / 10) as u8,
    );
    let empty_fill = ColorRgba::rgba(0x10, 0x12, 0x18, 224);
    for (y, row) in GRID.iter().enumerate() {
        for (x, ch) in row.iter().enumerate() {
            let color = match ch {
                b'.' => continue,
                b'O' => outline,
                b'H' => {
                    if filled {
                        highlight
                    } else {
                        empty_fill
                    }
                }
                b'F' => {
                    if filled {
                        accent
                    } else {
                        empty_fill
                    }
                }
                b'S' => {
                    if filled {
                        shade
                    } else {
                        empty_fill
                    }
                }
                _ => continue,
            };
            canvas.rect(x as i32, y as i32, 1, 1, color);
        }
    }
    let buf = canvas.into_arc();
    if let Ok(mut guard) = fallback_heart_cache().write() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(key, Arc::clone(&buf));
    }
    buf
}

/// Returns `true` when the runtime-loaded biome pack declares and decoded custom `9x8` heart assets.
#[must_use]
pub fn biome_has_custom_hearts(art: Option<&BiomeArtHandle>) -> bool {
    art.is_some_and(BiomeArtHandle::has_custom_hearts)
}

/// Renders 3 crisp nearest-neighbor biome-styled Minecraft hearts at the bottom-left corner of
/// `stage_rect` (`x = stage_rect.x + 4.0`) at `z_layer` (Figma `bf6tRtZXkCbFK4kNMfH9gc` node `5:61`
/// `0px` pixel geometry) and returns the clickable hit rectangle.
///
/// Uses the loaded biome pack's `rooms.habitat_diorama.hearts` assets when present and falls back
/// to a crisp procedural `9x8` [`PixelCanvas`] heart tinted with `accent` / `border` when a custom
/// pack omits `hearts`. Optional biome glow on filled hearts is suppressed under `reduce_motion`.
#[allow(clippy::too_many_arguments)]
pub fn append_habitat_hearts(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    id_prefix: &str,
    stage_rect: Rect,
    hearts: u8,
    accent: ColorRgba,
    border: ColorRgba,
    reduce_motion: bool,
    z_layer: u8,
) -> Rect {
    let filled_count = hearts.min(HABITAT_HEARTS_MAX);
    let count = usize::from(HABITAT_HEARTS_MAX);
    let total_w =
        HABITAT_HEART_DRAW_W * (count as f64) + HABITAT_HEART_GAP * ((count - 1) as f64);
    let pad_x = 4.0;
    let pad_y = 1.0;
    let tray_w = total_w + pad_x * 2.0;
    let tray_h = HABITAT_HEART_DRAW_H + pad_y * 2.0;
    let tray_x = (stage_rect.x + 4.0).floor();
    let tray_y = (stage_rect.bottom() - tray_h - 1.0).floor();

    scene.push_quad(
        SceneQuad::new(
            format!("{id_prefix}_tray"),
            "decoration",
            tray_x,
            tray_y,
            tray_w,
            tray_h,
            ColorRgba::rgba(11, 13, 18, 184),
        )
        .with_border(border, 1.0)
        .with_z_layer(z_layer),
    );

    let biome = art.map(|h| h.inner.as_ref());
    let hearts_spec = biome
        .and_then(|b| b.habitat_diorama.as_ref())
        .and_then(|d| d.hearts.as_ref());
    let custom_filled = biome
        .zip(hearts_spec)
        .and_then(|(b, h)| b.sprites.get(&h.filled_asset));
    let custom_empty = biome
        .zip(hearts_spec)
        .and_then(|(b, h)| b.sprites.get(&h.empty_asset));
    let glow_color = hearts_spec
        .and_then(|h| h.glow_color.as_deref())
        .and_then(|c| parse_color_rgba(c).ok())
        .unwrap_or_else(|| rgba(accent.r, accent.g, accent.b, 84));

    for i in 0..count {
        let is_filled = (i as u8) < filled_count;
        let hx = tray_x + pad_x + (i as f64) * (HABITAT_HEART_DRAW_W + HABITAT_HEART_GAP);
        let hy = tray_y + pad_y;
        if is_filled && !reduce_motion && glow_color.a > 0 {
            let core_a = glow_color.a.min(120);
            let mid_a = core_a / 3;
            scene.push_glow(SceneGlow::new(
                format!("{id_prefix}_{i}_glow"),
                hx + HABITAT_HEART_DRAW_W * 0.5,
                hy + HABITAT_HEART_DRAW_H * 0.5,
                11.0,
                [
                    rgba(glow_color.r, glow_color.g, glow_color.b, core_a),
                    rgba(glow_color.r, glow_color.g, glow_color.b, mid_a),
                    rgba(glow_color.r, glow_color.g, glow_color.b, 0),
                ],
                z_layer,
            ));
        }

        let (sw, sh, rgba_buf) = match if is_filled {
            custom_filled
        } else {
            custom_empty
        } {
            Some(spr) => (spr.width, spr.height, Arc::clone(&spr.rgba)),
            None => (9, 8, fallback_heart_rgba(is_filled, accent, border)),
        };

        scene.push_sprite(
            SceneSprite::new(
                format!(
                    "{id_prefix}_{i}_{}",
                    if is_filled { "filled" } else { "empty" }
                ),
                Rect::new(hx, hy, HABITAT_HEART_DRAW_W, HABITAT_HEART_DRAW_H),
                sw,
                sh,
                rgba_buf,
            )
            .with_z_layer(z_layer),
        );
    }

    Rect::new(tray_x, tray_y, tray_w, tray_h)
}

/// Shared immutable RGBA pixel buffer decoded from a runtime biome pack asset.
pub type SharedRgbaBuffer = Arc<Vec<u8>>;

/// Returns decoded `(left, right)` `16x20` habitat prop RGBA buffers for a loaded biome pack.
#[must_use]
pub fn habitat_prop_sprites(
    art: Option<&BiomeArtHandle>,
    alt: bool,
) -> Option<(SharedRgbaBuffer, SharedRgbaBuffer)> {
    let biome = art.map(|h| h.inner.as_ref())?;
    let diorama = biome.habitat_diorama.as_ref()?;
    let idx = usize::from(alt);
    let left = biome.sprites.get(&diorama.prop_left_frames[idx])?;
    let right = biome.sprites.get(&diorama.prop_right_frames[idx])?;
    Some((Arc::clone(&left.rgba), Arc::clone(&right.rgba)))
}

/// Renders the Master OwO Helper Hallway inside `hallway_rect` from the loaded biome pack.
pub fn append_helper_hallway_scene(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    hallway_rect: Rect,
    now_ms: u64,
    reduce_motion: bool,
) {
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(asset) = biome.hallway_asset.as_ref() else {
        return;
    };
    let Some(spr) = biome.sprites.get(asset) else {
        return;
    };
    let boot_seed = scene.anim_seed;
    let z = Z_MODAL;
    scene.push_sprite(
        SceneSprite::new(
            "helper_hallway_bg",
            hallway_rect,
            spr.width,
            spr.height,
            Arc::clone(&spr.rgba),
        )
        .with_z_layer(z),
    );

    if let Some(sconces) = &biome.hallway_sconces {
        let acc = color_or_transparent(&sconces.color);
        let glow_z = z.saturating_add(1);
        for (i, cx) in sconces.x_positions.iter().enumerate() {
            let pulse = 0.85
                + 0.15
                    * seeded_step_phase(
                        now_ms,
                        boot_seed,
                        &format!("helper_sconce_{i}"),
                        sconces.period_ms,
                        3,
                        reduce_motion,
                    );
            let gx = hallway_rect.x + (*cx / 300.0) * hallway_rect.width;
            let gy = hallway_rect.y + sconces.y_norm * hallway_rect.height;
            scene.push_glow(SceneGlow::new(
                format!("helper_sconce_glow_{i}"),
                gx,
                gy,
                sconces.radius,
                [
                    rgba(acc.r, acc.g, acc.b, (115.0 * pulse) as u8),
                    rgba(acc.r, acc.g, acc.b, (42.0 * pulse) as u8),
                    rgba(acc.r, acc.g, acc.b, 0),
                ],
                glow_z,
            ));
        }
    }
}

/// Renders the Buddy Customizer Dressing Room stage inside `room_rect` from the loaded biome pack.
pub fn append_dressing_room_scene(
    scene: &mut RenderScene,
    art: Option<&BiomeArtHandle>,
    room_rect: Rect,
    z_layer: u8,
) {
    let Some(biome) = art.map(|h| h.inner.as_ref()) else {
        return;
    };
    let Some(asset) = biome.dressing_room_asset.as_ref() else {
        return;
    };
    let Some(spr) = biome.sprites.get(asset) else {
        return;
    };
    scene.push_sprite(
        SceneSprite::new(
            "buddy_dressing_room",
            room_rect,
            spr.width,
            spr.height,
            Arc::clone(&spr.rgba),
        )
        .with_z_layer(z_layer),
    );
}

// =========================================================================
// 5. ANIMATED CREATURE & ROAMING SPIDER MOTION PRIMITIVES
// =========================================================================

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
            (x, start_y + (end_y - start_y) * progress, !even_cycle)
        }
        OceanCreatureKind::BackdropFish => {
            let travel = if even_cycle { progress } else { 1.0 - progress };
            let x = (bounds.x - 20.0) + (bounds.width + 24.0) * travel;
            let min_y = bounds.y + bounds.height * 0.34;
            let max_y = bounds.y + bounds.height * 0.78;
            let y = min_y + (max_y - min_y) * lane_u + (progress * 3.0 * TAU).sin() * 10.0;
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
            let y = min_y + (max_y - min_y) * lane_u + (progress * 1.5 * TAU).sin() * 7.0;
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
    silk_color: ColorRgba,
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
    let anim = OrganicAnim::new(17_000, 18);
    let period = anim.jittered_period_ms(seed).max(1);
    let offset = anim.start_tick_offset_ms(seed);
    let total_ms = now_ms.wrapping_add(offset);
    let parity = splitmix64(seed ^ 0xA5A5_5A5A_1234_5678) & 1;
    let cycle_idx = (total_ms / period).wrapping_add(parity);
    let phase_ms = total_ms % period;
    let u = (phase_ms as f64) / (period as f64);

    if u < 0.55 {
        let twitch = (0.22..0.25).contains(&u) || (0.46..0.49).contains(&u);
        return SpiderPose {
            dx: 0.0,
            dy: 0.0,
            frame: if twitch {
                ((phase_ms / 180) as usize) % 2
            } else {
                0
            },
            flip_x: false,
            silk_len: rest_silk,
        };
    }
    let t = ((u - 0.55) / 0.45).clamp(0.0, 1.0);
    if cycle_idx.is_multiple_of(2) || span_x < 1.0 {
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

#[allow(clippy::too_many_arguments)]
fn push_roaming_spider(
    scene: &mut RenderScene,
    biome: &RuntimeBiomeArt,
    id: &str,
    frames: &[String; 2],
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
            let shimmer = (seeded_linear_phase(
                now_ms,
                scene.anim_seed,
                &format!("{id}_silk"),
                1_400,
                false,
            ) * TAU)
                .sin()
                * 16.0;
            (88.0 + shimmer).round().clamp(64.0, 112.0) as u8
        };
        let silk_h = pose.silk_len + spec.sprite_h / 7.0;
        scene.push_quad(
            SceneQuad::new(
                format!("{id}_silk"),
                "decoration",
                spec.anchor_x.round(),
                spec.anchor_y,
                1.0,
                silk_h,
                rgba(
                    spec.silk_color.r,
                    spec.silk_color.g,
                    spec.silk_color.b,
                    silk_alpha,
                ),
            )
            .with_z_layer(z),
        );
    }

    if let Some(spr) = biome.sprites.get(&frames[pose.frame % 2]) {
        scene.push_sprite(
            SceneSprite::new(
                id.to_owned(),
                Rect::new(
                    spider_cx - spec.sprite_w * 0.5,
                    spider_top_y,
                    spec.sprite_w,
                    spec.sprite_h,
                ),
                spr.width,
                spr.height,
                Arc::clone(&spr.rgba),
            )
            .with_flip_x(spec.corner_flip_x ^ pose.flip_x)
            .with_z_layer(z),
        );
    }
}

// =========================================================================
// 6. HOLD-TO-DELETE FX (`delete_fx`, preset-driven from loaded biome pack)
// =========================================================================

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
/// driven by the loaded biome pack's `delete_fx.preset`, falling back cleanly to the minimal
/// linear bar when `chrome_style == ChromeStyle::Minimal`, `reduce_motion`, or no biome pack is loaded.
#[must_use]
pub fn build_delete_fx_overlay(
    session_id: &str,
    art: Option<&BiomeArtHandle>,
    chrome_style: ChromeStyle,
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

    let preset = if chrome_style == ChromeStyle::Minimal || reduce_motion {
        None
    } else {
        art.and_then(|b| b.inner.delete_fx_preset.as_deref())
    };

    match preset {
        None => {
            let fill_w = (raw_t * f64::from(w)).floor() as i32;
            c.rect(0, 0, fill_w, h, rgba(239, 68, 68, 41));
            c.rect(0, h - 3, fill_w, 3, rgb(0xef, 0x44, 0x44));
            border_override = Some(rgb(0xef, 0x44, 0x44));
        }
        Some(preset_name) => {
            match preset_name {
                "powder_fuse" | "crumble" => {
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
                                let sx = f64::from(
                                    4 + (spawn_t * f64::from(blocks)).floor() as i32 * bw,
                                ) + 1.0;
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
                "airlock_tear" | "vaporize" => {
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
                "frost_freeze" | "frost" => {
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
                "abyssal_flood" | "dissolve" => {
                    border_override = Some(rgb(0x22, 0xd3, 0xee));
                    let water_h = (t * f64::from(h + 4)).floor() as i32;
                    let top_y = h - water_h;
                    let mut x = 0i32;
                    while x < w {
                        let wave_y = top_y
                            + (((f64::from(x) + raw_t * 60.0) * 0.22).sin() * 2.0).round() as i32;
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
                "petal_whirlwind" | "petals" => {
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
                "neon_ko" | "gameover" => {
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
                "moss_overgrow" | "overgrow" => {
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
                "firework_burst" | "firework" => {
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
                            let spawn_raw = ((spawn_tick * 45) as f64
                                / (DELETE_FX_DURATION_MS as f64))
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
                "bat_swarm" | "haunt" => {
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
                    // Warm Brass Paper Shredder Sweep (default custom Fun preset).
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

            if raw_t > 0.62 {
                let amp = if raw_t > 0.85 { 2.5 } else { 1.5 };
                shake_dx =
                    ((hash_unit(seed ^ step_idx.wrapping_mul(17) ^ 0xA1) - 0.5) * amp * 2.0)
                        .round();
                shake_dy =
                    ((hash_unit(seed ^ step_idx.wrapping_mul(29) ^ 0xB2) - 0.5) * amp * 1.4)
                        .round();
            }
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

/// Default biome-dictated Screensaver poof duration in milliseconds (`#404`).
pub const DEFAULT_POOF_DURATION_MS: u64 = 320;

/// Returns the loaded biome's declared `rooms.habitat_diorama.poof.duration_ms`,
/// falling back to [`DEFAULT_POOF_DURATION_MS`] (`320ms`) when omitted or unloaded.
#[must_use]
pub fn biome_poof_duration_ms(art: Option<&BiomeArtHandle>) -> u64 {
    art.map_or(DEFAULT_POOF_DURATION_MS, BiomeArtHandle::poof_duration_ms)
}

/// Returns the loaded biome's declared `rooms.habitat_diorama.poof.style`,
/// falling back to [`HabitatPoofStyle::Puff`] for custom packs omitting `poof`.
#[must_use]
pub fn biome_poof_style(art: Option<&BiomeArtHandle>) -> HabitatPoofStyle {
    art.map_or(HabitatPoofStyle::Puff, BiomeArtHandle::poof_style)
}

fn poof_alpha(color: ColorRgba, alpha_scale: f64) -> ColorRgba {
    let scaled = (f64::from(color.a) * alpha_scale.clamp(0.0, 1.0)).round() as u8;
    ColorRgba::rgba(color.r, color.g, color.b, scaled)
}

/// Parameters for [`append_screensaver_poof_fx`] (`#404`).
#[derive(Debug, Clone, Copy)]
pub struct PoofFxParams<'a> {
    pub biome_art: Option<&'a BiomeArtHandle>,
    pub id_prefix: &'a str,
    pub center: (f64, f64),
    pub progress: f64,
    pub fallback_colors: [ColorRgba; 4],
    pub z_layer: u8,
}

/// Renders a biome-dictated crisp pixel poof burst at `params.center` (`progress` in `0.0..=1.0`,
/// `z_layer` non-interactive visual overlay, zero `hit_rects`, zero hardcoded biome IDs; `#404`).
///
/// Honors Figma `bf6tRtZXkCbFK4kNMfH9gc` (`5:61` crisp square pixel geometry, zero `50%` circles).
/// Falls back cleanly to a palette-tinted [`HabitatPoofStyle::Puff`] burst when a custom pack
/// omits `rooms.habitat_diorama.poof`.
pub fn append_screensaver_poof_fx(scene: &mut RenderScene, params: PoofFxParams<'_>) {
    let PoofFxParams {
        biome_art,
        id_prefix,
        center,
        progress,
        fallback_colors,
        z_layer,
    } = params;
    if !progress.is_finite()
        || !center.0.is_finite()
        || !center.1.is_finite()
        || !(0.0..=1.0).contains(&progress)
    {
        return;
    }

    let biome = biome_art.map(|h| h.inner.as_ref());
    let poof_spec = biome
        .and_then(|b| b.habitat_diorama.as_ref())
        .and_then(|d| d.poof.as_ref());
    let style = poof_spec.map_or(HabitatPoofStyle::Puff, |p| p.style);

    let mut colors: Vec<ColorRgba> = poof_spec
        .map(|p| {
            p.colors
                .iter()
                .filter_map(|c| parse_color_rgba(c).ok())
                .collect()
        })
        .unwrap_or_default();
    if colors.len() < 2 {
        colors = fallback_colors.to_vec();
    }
    let pick_color = |idx: usize| -> ColorRgba { colors[idx % colors.len()] };

    let ease_out = 1.0 - (1.0 - progress).powi(2);
    let fade = if progress < 0.2 {
        (progress / 0.2).clamp(0.25, 1.0)
    } else {
        (1.0 - (progress - 0.2) / 0.8).clamp(0.0, 1.0)
    };
    let (cx, cy) = center;

    let c0 = pick_color(0);
    let c1 = pick_color(1);
    let glow_radius = 10.0 + ease_out * 28.0;
    let core_alpha = (135.0 * fade).round() as u8;
    let mid_alpha = (54.0 * fade).round() as u8;
    if core_alpha > 0 {
        scene.push_glow(SceneGlow::new(
            format!("{id_prefix}_glow"),
            cx,
            cy,
            glow_radius,
            [
                ColorRgba::rgba(c0.r, c0.g, c0.b, core_alpha),
                ColorRgba::rgba(c1.r, c1.g, c1.b, mid_alpha),
                ColorRgba::rgba(c1.r, c1.g, c1.b, 0),
            ],
            z_layer,
        ));
    }

    if let (Some(b), Some(spec)) = (biome.as_ref(), poof_spec) {
        if let Some(frames) = spec.frames.as_ref().filter(|f| !f.is_empty()) {
            let idx = ((progress * (frames.len() as f64)).floor() as usize).min(frames.len() - 1);
            if let Some(spr) = b.sprites.get(&frames[idx]) {
                let draw_w = 48.0;
                let draw_h = 48.0;
                scene.push_sprite(
                    SceneSprite::new(
                        format!("{id_prefix}_frame"),
                        Rect::new(
                            (cx - draw_w * 0.5).round(),
                            (cy - draw_h * 0.5).round(),
                            draw_w,
                            draw_h,
                        ),
                        spr.width,
                        spr.height,
                        Arc::clone(&spr.rgba),
                    )
                    .with_z_layer(z_layer),
                );
            }
        }
    }

    let seed = derive_anim_seed(scene.anim_seed, id_prefix);
    let push_px = |scene: &mut RenderScene, id: String, x: f64, y: f64, w: f64, h: f64, fill: ColorRgba, border: Option<ColorRgba>| {
        if fill.a == 0 && border.is_none_or(|b| b.a == 0) {
            return;
        }
        let mut q = SceneQuad::new(id, "decoration", x.round(), y.round(), w, h, fill)
            .with_z_layer(z_layer);
        if let Some(bc) = border {
            q = q.with_border(bc, 1.0);
        }
        scene.push_quad(q);
    };

    // Crisp multi-lobe pixel puff-of-smoke cloud (`#446`) rendered beneath biome-specific accent
    // particles. Uses snapped square pixel geometry (`5:61`, zero `50%` circles) so vanish and
    // reappear beats read unmistakably as a smoke puff across both dark and light themes.
    let smoke_fade = if progress < 0.18 {
        0.55 + (progress / 0.18) * 0.45
    } else if progress < 0.52 {
        1.0
    } else {
        (1.0 - (progress - 0.52) / 0.48).clamp(0.0, 1.0)
    };
    if smoke_fade > 0.0 {
        let smoke_hi = lerp_color(rgba(241, 245, 249, 235), c0, 0.22);
        let smoke_mid = lerp_color(rgba(203, 213, 225, 215), c1, 0.28);
        let smoke_edge = lerp_color(rgba(100, 116, 139, 170), c1, 0.35);
        let expand = 0.45 + 0.65 * ease_out;
        let shrink = (1.0 - ((progress - 0.50).max(0.0) / 0.50) * 0.42).clamp(0.55, 1.0);
        let drift_y = -progress * 8.0;

        // Center clears slightly earlier so the cloud breaks into drifting pixel wisps.
        let core_fade = if progress < 0.42 {
            smoke_fade
        } else {
            (1.0 - (progress - 0.42) / 0.43).clamp(0.0, 1.0)
        };
        if core_fade > 0.0 {
            let core_w = (26.0 * expand * shrink).clamp(8.0, 32.0).round();
            let core_h = (22.0 * expand * shrink).clamp(6.0, 28.0).round();
            push_px(
                scene,
                format!("{id_prefix}_smoke_core"),
                cx - core_w * 0.5,
                cy - core_h * 0.5 + drift_y * 0.5,
                core_w,
                core_h,
                poof_alpha(smoke_mid, core_fade * 0.94),
                Some(poof_alpha(smoke_edge, core_fade * 0.85)),
            );
            let hi_w = (12.0 * expand * shrink).clamp(4.0, 16.0).round();
            let hi_h = (8.0 * expand * shrink).clamp(4.0, 12.0).round();
            push_px(
                scene,
                format!("{id_prefix}_smoke_hi"),
                cx - core_w * 0.35,
                cy - core_h * 0.38 + drift_y * 0.5,
                hi_w,
                hi_h,
                poof_alpha(smoke_hi, core_fade),
                None,
            );
        }

        const SMOKE_LOBES: [(f64, f64, f64, f64, bool); 6] = [
            (-1.57, 15.0, 18.0, 14.0, true),
            (-2.55, 17.0, 16.0, 14.0, true),
            (-0.59, 17.0, 16.0, 14.0, false),
            (3.05, 18.0, 14.0, 12.0, false),
            (0.10, 18.0, 14.0, 12.0, false),
            (1.57, 14.0, 18.0, 12.0, false),
        ];
        for (i, (angle, base_dist, base_w, base_h, is_hi)) in SMOKE_LOBES.iter().enumerate() {
            let dist = base_dist * expand + progress * 8.0;
            let lw = (base_w * shrink).clamp(6.0, 22.0).round();
            let lh = (base_h * shrink).clamp(4.0, 18.0).round();
            let lx = cx + angle.cos() * dist - lw * 0.5;
            let ly = cy + angle.sin() * dist * 0.85 + drift_y - lh * 0.5;
            let fill = if *is_hi { smoke_hi } else { smoke_mid };
            push_px(
                scene,
                format!("{id_prefix}_smoke_{i}"),
                lx,
                ly,
                lw,
                lh,
                poof_alpha(fill, smoke_fade * 0.92),
                Some(poof_alpha(smoke_edge, smoke_fade * 0.78)),
            );
        }
    }

    match style {
        HabitatPoofStyle::Embers => {
            for i in 0..12usize {
                let h = splitmix64(seed ^ (i as u64).wrapping_mul(0x9E37_79B9));
                let angle = ((i as f64) / 12.0) * TAU + ((h & 0xFF) as f64 / 255.0 - 0.5) * 0.35;
                let dist = (8.0 + ((h >> 8) & 0x1F) as f64) * ease_out;
                let rise = progress * (14.0 + ((h >> 16) & 0xF) as f64);
                let px = cx + angle.cos() * dist;
                let py = cy + angle.sin() * dist * 0.65 - rise;
                let size = if i % 3 == 0 { 5.0 } else { 3.0 };
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    px - size * 0.5,
                    py - size * 0.5,
                    size,
                    size,
                    poof_alpha(pick_color(i), fade),
                    None,
                );
            }
        }
        HabitatPoofStyle::Petals => {
            for i in 0..12usize {
                let h = splitmix64(seed ^ (i as u64).wrapping_mul(0x517C_C1B7));
                let angle = ((i as f64) / 12.0) * TAU;
                let spread = (12.0 + ((h & 0x1F) as f64) * 0.8) * ease_out;
                let sway = (progress * TAU + (i as f64)).sin() * 5.0;
                let drift_y = progress * 8.0;
                let px = cx + angle.cos() * spread + sway;
                let py = cy + angle.sin() * spread * 0.75 + drift_y;
                let (w, h_px) = if i % 2 == 0 { (4.0, 2.0) } else { (3.0, 3.0) };
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    px - w * 0.5,
                    py - h_px * 0.5,
                    w,
                    h_px,
                    poof_alpha(pick_color(i), fade),
                    None,
                );
            }
        }
        HabitatPoofStyle::Glitch => {
            let step = (progress * 6.0).floor() as u64;
            for i in 0..10usize {
                let h = splitmix64(seed ^ (i as u64).wrapping_mul(0x2545_F491) ^ step);
                let dir = if i % 2 == 0 { 1.0 } else { -1.0 };
                let dx = dir * (4.0 + ((h & 0x1F) as f64) * 0.9) * ease_out;
                let dy = ((i as f64) - 4.5) * 4.5;
                let w = 6.0 + ((h >> 8) & 0x07) as f64 * 2.0;
                let h_px = if i % 3 == 0 { 3.0 } else { 2.0 };
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    cx + dx - w * 0.5,
                    cy + dy,
                    w,
                    h_px,
                    poof_alpha(pick_color(i), fade),
                    None,
                );
            }
        }
        HabitatPoofStyle::Bubbles => {
            for i in 0..10usize {
                let h = splitmix64(seed ^ (i as u64).wrapping_mul(0x632B_E59B));
                let spread_x = (((i as f64) / 9.0) - 0.5) * 44.0 * ease_out
                    + (progress * 8.0 + i as f64).sin() * 3.0;
                let rise = progress * (18.0 + ((h & 0xF) as f64) * 1.4);
                let size = if i % 3 == 0 { 6.0 } else { 4.0 };
                let fill = poof_alpha(pick_color(i), fade * 0.35);
                let border = poof_alpha(pick_color(i + 1), fade);
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    cx + spread_x - size * 0.5,
                    cy + ((h >> 8) & 0xF) as f64 - 8.0 - rise,
                    size,
                    size,
                    fill,
                    Some(border),
                );
            }
        }
        HabitatPoofStyle::Starlight => {
            for i in 0..8usize {
                let angle = ((i as f64) / 8.0) * TAU + 0.25;
                let dist = (10.0 + (i % 2) as f64 * 8.0) * ease_out + progress * 14.0;
                let px = cx + angle.cos() * dist;
                let py = cy + angle.sin() * dist;
                let col = poof_alpha(pick_color(i), fade);
                push_px(scene, format!("{id_prefix}_p_{i}_h"), px - 3.0, py - 1.0, 6.0, 2.0, col, None);
                push_px(scene, format!("{id_prefix}_p_{i}_v"), px - 1.0, py - 3.0, 2.0, 6.0, col, None);
            }
        }
        HabitatPoofStyle::Snowflakes => {
            for i in 0..10usize {
                let angle = ((i as f64) / 10.0) * TAU;
                let dist = (10.0 + ((i % 3) as f64) * 7.0) * ease_out;
                let px = cx + angle.cos() * dist;
                let py = cy + angle.sin() * dist * 0.8 + progress * 6.0;
                let col = poof_alpha(pick_color(i), fade);
                if i % 2 == 0 {
                    push_px(scene, format!("{id_prefix}_p_{i}_h"), px - 2.0, py - 1.0, 4.0, 2.0, col, None);
                    push_px(scene, format!("{id_prefix}_p_{i}_v"), px - 1.0, py - 2.0, 2.0, 4.0, col, None);
                } else {
                    push_px(scene, format!("{id_prefix}_p_{i}"), px - 1.5, py - 1.5, 3.0, 3.0, col, None);
                }
            }
        }
        HabitatPoofStyle::Ectoplasm => {
            for i in 0..10usize {
                let angle = ((i as f64) / 10.0) * TAU + progress * 1.4;
                let dist = (8.0 + ((i % 3) as f64) * 7.0) * ease_out;
                let px = cx + angle.cos() * dist;
                let py = cy + angle.sin() * dist * 0.75 - progress * 8.0;
                let size = if i % 2 == 0 { 5.0 } else { 3.0 };
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    px - size * 0.5,
                    py - size * 0.5,
                    size,
                    size,
                    poof_alpha(pick_color(i), fade),
                    None,
                );
            }
        }
        HabitatPoofStyle::Sparks => {
            for i in 0..12usize {
                let h = splitmix64(seed ^ (i as u64).wrapping_mul(0x94D0_49BB));
                let angle = ((i as f64) / 12.0) * TAU + 0.15;
                let speed = 14.0 + ((h & 0x0F) as f64);
                let px = cx + angle.cos() * speed * ease_out;
                let py = cy + angle.sin() * speed * ease_out + progress * progress * 9.0;
                let (w, h_px) = if i % 3 == 0 { (4.0, 2.0) } else { (3.0, 3.0) };
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    px - w * 0.5,
                    py - h_px * 0.5,
                    w,
                    h_px,
                    poof_alpha(pick_color(i), fade),
                    None,
                );
            }
        }
        HabitatPoofStyle::Spores => {
            for i in 0..12usize {
                let angle = ((i as f64) / 12.0) * TAU + progress * 1.1;
                let dist = (7.0 + ((i % 4) as f64) * 5.5) * ease_out;
                let pulse = 0.65 + 0.35 * (progress * TAU * 2.0 + i as f64).sin().abs();
                let px = cx + angle.cos() * dist;
                let py = cy + angle.sin() * dist * 0.85 - progress * 5.0;
                let size = if i % 3 == 0 { 4.0 } else { 3.0 };
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    px - size * 0.5,
                    py - size * 0.5,
                    size,
                    size,
                    poof_alpha(pick_color(i), fade * pulse),
                    None,
                );
            }
        }
        HabitatPoofStyle::Fireworks => {
            for i in 0..8usize {
                let angle = ((i as f64) / 8.0) * TAU;
                let outer = 28.0 * ease_out;
                let inner = 14.0 * ease_out;
                let drop = progress * progress * 7.0;
                let ox = cx + angle.cos() * outer;
                let oy = cy + angle.sin() * outer + drop;
                let ix = cx + angle.cos() * inner;
                let iy = cy + angle.sin() * inner + drop * 0.5;
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}_o"),
                    ox - 2.0,
                    oy - 2.0,
                    4.0,
                    4.0,
                    poof_alpha(pick_color(i), fade),
                    None,
                );
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}_i"),
                    ix - 1.5,
                    iy - 1.5,
                    3.0,
                    3.0,
                    poof_alpha(pick_color(i + 2), fade * 0.85),
                    None,
                );
            }
        }
        HabitatPoofStyle::Puff => {
            for i in 0..10usize {
                let angle = ((i as f64) / 10.0) * TAU;
                let dist = (12.0 + ((i % 2) as f64) * 8.0) * ease_out + progress * 6.0;
                let size = (6.0 - progress * 3.0).max(2.0).round();
                let px = cx + angle.cos() * dist;
                let py = cy + angle.sin() * dist * 0.85 - progress * 10.0;
                push_px(
                    scene,
                    format!("{id_prefix}_p_{i}"),
                    px - size * 0.5,
                    py - size * 0.5,
                    size,
                    size,
                    poof_alpha(pick_color(i), fade),
                    None,
                );
            }
        }
    }

    // Optional pack-provided accent sprite (`rooms.habitat_diorama.poof.asset`), honored across
    // all poof styles (e.g. fluttering bats in Halloween or custom star sprites in Starlight).
    if let (Some(b), Some(asset)) = (
        biome.as_ref(),
        poof_spec.and_then(|p| p.asset.as_deref()),
    ) {
        if let Some(spr) = b.sprites.get(asset) {
            let max_dim = f64::from(spr.width.max(spr.height).max(1));
            let scale = (18.0 / max_dim).min(2.0);
            let draw_w = (f64::from(spr.width) * scale).clamp(6.0, 24.0).round();
            let draw_h = (f64::from(spr.height) * scale).clamp(6.0, 24.0).round();
            for ai in 0..3usize {
                let sign = match ai {
                    0 => -1.0,
                    1 => 0.25,
                    _ => 1.0,
                };
                let ax = cx + sign * (10.0 + ease_out * 22.0) - draw_w * 0.5;
                let ay = cy - draw_h * 0.5 - ease_out * (14.0 + (ai as f64) * 5.0)
                    + ((progress * 10.0 + ai as f64).sin() * 2.0);
                scene.push_sprite(
                    SceneSprite::new(
                        format!("{id_prefix}_asset_{ai}"),
                        Rect::new(ax.round(), ay.round(), draw_w, draw_h),
                        spr.width,
                        spr.height,
                        Arc::clone(&spr.rgba),
                    )
                    .with_flip_x(sign < 0.0)
                    .with_z_layer(z_layer),
                );
            }
        }
    }
}

#[cfg(test)]
mod poof_tests {
    use super::*;
    use std::fs;

    #[test]
    fn poof_frames_and_asset_render_for_any_style() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = std::env::temp_dir().join(format!("owo-poof-test-{}", std::process::id()));
        let assets_dir = tmp.join("assets");
        fs::create_dir_all(&assets_dir)?;
        let png = owo_packs::encode_rgba_png(8, 8, &vec![255u8; 8 * 8 * 4])?;
        for name in ["ground.png", "la.png", "lb.png", "ra.png", "rb.png", "f0.png", "star.png"] {
            fs::write(assets_dir.join(name), &png)?;
        }
        let manifest_json = r##"{
            "schema": "owo.biome-pack.v2",
            "id": "unit-star-poof",
            "name": "Unit Star Poof",
            "mode": "pixel",
            "palette": {
                "bg": "#0b1020", "surface": "#121a30", "chrome": "#192440",
                "border": "#334770", "accent": "#38bdf8", "glow": "#38bdf878",
                "text": "#f1f5f9", "muted": "#94a3b8"
            },
            "rooms": {
                "habitat_diorama": {
                    "sky_stops": ["#060a14", "#0b1326", "#111d36"],
                    "ground_asset": "assets/ground.png",
                    "prop_left_frames": ["assets/la.png", "assets/lb.png"],
                    "prop_right_frames": ["assets/ra.png", "assets/rb.png"],
                    "accent_color": "#38bdf8",
                    "sub_color": "#818cf8",
                    "poof": {
                        "style": "starlight",
                        "colors": ["#38bdf8", "#e0f2fe"],
                        "duration_ms": 300,
                        "frames": ["assets/f0.png"],
                        "asset": "assets/star.png"
                    }
                }
            }
        }"##;
        fs::write(tmp.join("biome.json"), manifest_json)?;
        let validated = owo_packs::validate_pack(&tmp, true)?;
        let owo_packs::PackManifest::Biome(biome) = validated.manifest else {
            let _ = fs::remove_dir_all(&tmp);
            return Err("expected biome manifest".into());
        };
        let art = BiomeArtHandle::load(&tmp, &biome)?;
        let _ = fs::remove_dir_all(&tmp);

        let mut scene = RenderScene::new(
            1_440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        append_screensaver_poof_fx(
            &mut scene,
            PoofFxParams {
                biome_art: Some(&art),
                id_prefix: "test_poof",
                center: (200.0, 200.0),
                progress: 0.4,
                fallback_colors: [ColorRgba::rgb(255, 255, 255); 4],
                z_layer: 25,
            },
        );
        assert!(scene.sprites.iter().any(|s| s.id == "test_poof_frame"));
        assert_eq!(
            scene
                .sprites
                .iter()
                .filter(|s| s.id.starts_with("test_poof_asset_"))
                .count(),
            3
        );
        Ok(())
    }

    #[test]
    fn poof_fx_renders_crisp_pixel_smoke_puff_cloud_on_vanish_and_reappear() {
        let mut scene = RenderScene::new(
            1_440,
            900,
            1.0,
            ColorRgba::rgb(12, 16, 24),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        append_screensaver_poof_fx(
            &mut scene,
            PoofFxParams {
                biome_art: None,
                id_prefix: "smoke_check",
                center: (320.0, 240.0),
                progress: 0.35,
                fallback_colors: [
                    ColorRgba::rgb(255, 160, 40),
                    ColorRgba::rgb(251, 191, 36),
                    ColorRgba::rgb(248, 250, 252),
                    ColorRgba::rgb(148, 163, 184),
                ],
                z_layer: 25,
            },
        );
        let smoke_quads: Vec<_> = scene
            .quads
            .iter()
            .filter(|q| q.id.starts_with("smoke_check_smoke_"))
            .collect();
        assert!(
            smoke_quads.len() >= 6,
            "expected crisp multi-lobe pixel smoke cloud quads, got {}",
            smoke_quads.len()
        );
        for q in &smoke_quads {
            assert_eq!(q.z_layer, 25);
            assert_eq!(q.corner_radius, 0.0, "smoke puff must use crisp square pixel geometry");
            assert!(q.width >= 6.0 && q.height >= 4.0);
        }

        // At progress == 1.0, smoke cloud fades out completely (zero visible smoke quads).
        let mut end_scene = RenderScene::new(
            1_440,
            900,
            1.0,
            ColorRgba::rgb(12, 16, 24),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        append_screensaver_poof_fx(
            &mut end_scene,
            PoofFxParams {
                biome_art: None,
                id_prefix: "smoke_end",
                center: (320.0, 240.0),
                progress: 1.0,
                fallback_colors: [ColorRgba::rgb(255, 255, 255); 4],
                z_layer: 25,
            },
        );
        assert!(
            !end_scene
                .quads
                .iter()
                .any(|q| q.id.starts_with("smoke_end_smoke_")),
            "smoke cloud must fully fade out at progress == 1.0"
        );
    }
}
