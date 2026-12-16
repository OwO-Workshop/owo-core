//! Shared RGBA8 CPU + CoreText (`0xProto` UI + configurable terminal font) rasterizer implementing [`MuxRenderTarget`].
//!
//! Renders Variant `#16` scenes in strict ascending `z_layer` order (`0..=255`), and within each
//! `z_layer`:
//! 1. `scene.glows`: radial glow halos via cached premultiplied RGBA8 stamps (and LUT fallback for
//!    oversized backdrop halos baked into the static `Z_BACKDROP` cache)
//! 2. `scene.quads`: soft drop shadows, hard pixel shadows, outer outlines, alpha-blended fills
//!    (with optional `corner_radius`), crisp borders (square or rounded), and TL/BR inset bevels
//! 3. `scene.sprites`: nearest-neighbor RGBA8 alpha-blended blits (supporting `flip_x`)
//! 4. `scene.texts`: clipped, aligned `0xProto` UI text and CoreText `CTLine`/`CTRun`-shaped
//!    terminal cell-grid runs (with programming ligatures & gamma-1.8 smoothing) via bounded LRU
//!    tight-bitmap cache

use std::collections::HashMap;
use std::time::Instant;

use crate::render_target::{
    ActivationPolicy, ColorRgba, MuxRenderTarget, RenderBackendInfo, RenderError, RenderScene,
    RenderedFrame, SceneGlow, SceneQuad, SceneSprite, SceneText, TextAlign, Z_BACKDROP,
};

#[cfg(target_os = "macos")]
const FONT_REGULAR_BYTES: &[u8] = include_bytes!("../assets/fonts/0xProto-Regular.ttf");
#[cfg(target_os = "macos")]
const FONT_BOLD_BYTES: &[u8] = include_bytes!("../assets/fonts/0xProto-Bold.ttf");
#[cfg(target_os = "macos")]
const FONT_ITALIC_BYTES: &[u8] = include_bytes!("../../../spec/fonts/0xProto-Italic.ttf");

/// Default bundled monospace font family for OwO Mux (`OFL-1.1 0xProto`).
pub const DEFAULT_TERMINAL_FONT_FAMILY: &str = "0xProto";
/// Default terminal font size in logical points (`Variant #16`).
pub const DEFAULT_TERMINAL_FONT_SIZE: f64 = 13.0;
/// Minimum allowed terminal font size in logical points.
pub const MIN_TERMINAL_FONT_SIZE: f64 = 8.0;
/// Maximum allowed terminal font size in logical points.
pub const MAX_TERMINAL_FONT_SIZE: f64 = 36.0;

/// Physical-pixel-aligned terminal cell grid metrics measured from CoreText.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerminalCellMetrics {
    pub font_size: f64,
    pub cell_width: f64,
    pub line_height: f64,
    pub scale: f64,
}

impl Default for TerminalCellMetrics {
    fn default() -> Self {
        Self {
            font_size: DEFAULT_TERMINAL_FONT_SIZE,
            cell_width: 8.0,
            line_height: 21.0,
            scale: 2.0,
        }
    }
}

/// Clamps a terminal font size in logical points into `8.0..=36.0` (defaulting to `13.0` on NaN/inf).
#[must_use]
pub fn clamp_terminal_font_size(size: f64) -> f64 {
    if !size.is_finite() {
        return DEFAULT_TERMINAL_FONT_SIZE;
    }
    ((size * 2.0).round() / 2.0).clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE)
}

/// Normalizes a user-configured `mux.font_family` string, mapping legacy `"0xProto (Locked)"`
/// or blank values to `"0xProto"`.
#[must_use]
pub fn normalize_terminal_font_family(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(DEFAULT_TERMINAL_FONT_FAMILY)
        || trimmed.eq_ignore_ascii_case("0xProto (Locked)")
    {
        return DEFAULT_TERMINAL_FONT_FAMILY.to_owned();
    }
    trimmed.chars().take(128).collect()
}

/// Computes a stable style-key hash for a normalized terminal font family (`0` reserved for
/// bundled `0xProto` so UI chrome and default terminal caches share zero-overhead keys).
// shortcut: 64-bit FNV-1a family hash, upgrade to interned family ID if custom font catalog grows large.
#[must_use]
pub(crate) fn font_family_style_hash(family: &str) -> u64 {
    if family.eq_ignore_ascii_case(DEFAULT_TERMINAL_FONT_FAMILY) {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in family.bytes() {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    if h == 0 { 1 } else { h }
}

/// Computes horizontal italic overhang allowance in physical pixels shared identically by
/// `MetalSceneRenderer` and `SceneRasterTarget` so run-edge italic strokes never clip.
#[must_use]
pub(crate) fn italic_overhang_px(italic: bool, phys_font_size: f64) -> i64 {
    if italic && phys_font_size.is_finite() && phys_font_size > 0.0 {
        (phys_font_size * 0.35).ceil() as i64
    } else {
        0
    }
}

/// Measures physical-pixel-aligned `(cell_width, line_height)` for `font_family` at `font_size`
/// and display `scale`, falling back cleanly to bundled `0xProto` if `font_family` is unavailable.
#[must_use]
pub fn measure_terminal_font_metrics(
    font_family: &str,
    font_size: f64,
    scale: f64,
) -> TerminalCellMetrics {
    let clamped_size = clamp_terminal_font_size(font_size);
    let eff_scale = if scale.is_finite() && scale > 0.0 {
        scale.clamp(1.0, 4.0)
    } else {
        2.0
    };
    #[cfg(target_os = "macos")]
    {
        if let Ok(metrics) = macos_text::measure_font_cell_metrics(font_family, clamped_size, eff_scale) {
            return metrics;
        }
    }
    let raw_cell_w = clamped_size * 0.62;
    let cell_width = (raw_cell_w * eff_scale).round().max(1.0) / eff_scale;
    let raw_line_h = (clamped_size * 1.56).ceil().max((clamped_size * 1.25).ceil());
    let line_height = (raw_line_h * eff_scale).round().max(1.0) / eff_scale;
    TerminalCellMetrics {
        font_size: clamped_size,
        cell_width,
        line_height,
        scale: eff_scale,
    }
}

/// Maximum cached radial glow radius in physical pixels (`513x513` stamp ≈ 1 MiB).
const MAX_CACHED_GLOW_RADIUS_PX: u32 = 256;
/// Hard entry cap for the bounded LRU radial glow stamp cache.
const MAX_GLOW_CACHE_ENTRIES: usize = 64;
/// Hard byte cap for the bounded LRU radial glow stamp cache (`16 MiB`).
const MAX_GLOW_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Logical dimension threshold separating static `Z_BACKDROP` halos/courses from tiny particles.
const STATIC_BACKDROP_MIN_LOGICAL_PX: f64 = 48.0;

/// Timing and physical dimensions returned by [`SceneRasterTarget::render_frame_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderTimings {
    pub width: u32,
    pub height: u32,
    pub render_us: u64,
    pub render_ms: u64,
}

/// Read-only snapshot of bounded cache residency inside [`SceneRasterTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RasterCacheStats {
    pub text_entries: usize,
    pub text_bytes: usize,
    pub glow_entries: usize,
    pub glow_bytes: usize,
    pub backdrop_cached: bool,
}

/// Shared CoreText + software RGBA8 [`MuxRenderTarget`] for Variant `#16` scenes.
#[derive(Debug)]
pub struct SceneRasterTarget {
    #[cfg(target_os = "macos")]
    text_cache: macos_text::CoreTextCache,
    glow_cache: GlowStampCache,
    backdrop_cache: Option<CachedBackdrop>,
    scratch_rgba: Vec<u8>,
    sprite_sx_scratch: Vec<usize>,
    backend_name: &'static str,
}

impl SceneRasterTarget {
    /// Initializes the shared CoreText (`0xProto` + configurable terminal font) rasterizer without creating any window or dock icon.
    pub fn new() -> Result<Self, RenderError> {
        #[cfg(target_os = "macos")]
        {
            let text_cache = macos_text::CoreTextCache::new()?;
            Ok(Self {
                text_cache,
                glow_cache: GlowStampCache::new(),
                backdrop_cache: None,
                scratch_rgba: Vec::new(),
                sprite_sx_scratch: Vec::new(),
                backend_name: "CoreText+RGBA8",
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(RenderError::MetalUnavailable(
                "SceneRasterTarget CoreText backend requires macOS".into(),
            ))
        }
    }

    /// Returns bounded cache residency counts for telemetry and tests.
    #[must_use]
    pub fn cache_stats(&self) -> RasterCacheStats {
        #[cfg(target_os = "macos")]
        let (text_entries, text_bytes) = self.text_cache.stats();
        #[cfg(not(target_os = "macos"))]
        let (text_entries, text_bytes) = (0, 0);
        RasterCacheStats {
            text_entries,
            text_bytes,
            glow_entries: self.glow_cache.entries.len(),
            glow_bytes: self.glow_cache.total_bytes,
            backdrop_cached: self.backdrop_cache.is_some(),
        }
    }

    /// Renders `scene` into `self.scratch_rgba` with zero per-frame framebuffer allocation on
    /// steady-state dimensions, returning the RGBA slice and render timings.
    pub fn render_frame_in_place(
        &mut self,
        scene: &RenderScene,
    ) -> Result<(&[u8], RenderTimings), RenderError> {
        let mut buf = std::mem::take(&mut self.scratch_rgba);
        let result = self.render_frame_into(scene, &mut buf);
        self.scratch_rgba = buf;
        let timings = result?;
        Ok((&self.scratch_rgba, timings))
    }

    /// Renders `scene` directly into a caller-owned reusable RGBA8 buffer `dst`.
    ///
    /// When `dst.len()` already equals `phys_w * phys_h * 4`, zero heap allocation occurs for the
    /// framebuffer.
    pub fn render_frame_into(
        &mut self,
        scene: &RenderScene,
        dst: &mut Vec<u8>,
    ) -> Result<RenderTimings, RenderError> {
        let started = Instant::now();
        let (phys_w, phys_h) = scene.physical_dimensions()?;
        let total_bytes = (phys_w as usize)
            .checked_mul(phys_h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(RenderError::InvalidDimensions {
                width: scene.logical_width,
                height: scene.logical_height,
                scale: scene.scale,
            })?;

        let scale = scene.scale;
        let opaque_dst = scene.clear_color.a == 255;
        let has_static_backdrop = scene.glows.iter().any(is_static_backdrop_glow)
            || scene.quads.iter().any(is_static_backdrop_quad);

        if has_static_backdrop {
            let cache_hit = self.backdrop_cache.as_ref().is_some_and(|cached| {
                cached.matches(
                    phys_w,
                    phys_h,
                    scale,
                    scene.clear_color,
                    &scene.glows,
                    &scene.quads,
                )
            });
            if !cache_hit {
                let mut cached_rgba = self
                    .backdrop_cache
                    .take()
                    .map(|c| c.rgba)
                    .unwrap_or_default();
                if cached_rgba.len() != total_bytes {
                    cached_rgba = vec![0u8; total_bytes];
                }
                fill_clear_color(&mut cached_rgba, scene.clear_color);
                let mut surface = FrameSurface {
                    buf: &mut cached_rgba,
                    phys_w,
                    phys_h,
                    opaque_dst,
                };
                let mut static_glows = Vec::new();
                for glow in scene.glows.iter().filter(|g| is_static_backdrop_glow(g)) {
                    self.glow_cache.draw_glow(&mut surface, scale, glow);
                    static_glows.push(StaticGlowKey::from_glow(glow));
                }
                let mut static_quads = Vec::new();
                for quad in scene.quads.iter().filter(|q| is_static_backdrop_quad(q)) {
                    draw_quad(&mut surface, scale, quad);
                    static_quads.push(StaticQuadKey::from_quad(quad));
                }
                self.backdrop_cache = Some(CachedBackdrop {
                    phys_w,
                    phys_h,
                    scale_bits: scale.to_bits(),
                    clear_color: scene.clear_color,
                    glows: static_glows,
                    quads: static_quads,
                    rgba: cached_rgba,
                });
            }
            if let Some(cached) = self.backdrop_cache.as_ref() {
                if dst.len() == total_bytes {
                    dst.copy_from_slice(&cached.rgba);
                } else {
                    dst.clear();
                    dst.reserve_exact(total_bytes);
                    dst.extend_from_slice(&cached.rgba);
                }
            }
        } else {
            self.backdrop_cache = None;
            if dst.len() != total_bytes {
                *dst = vec![0u8; total_bytes];
            }
            fill_clear_color(dst, scene.clear_color);
        }

        let mut active_layers = [false; 256];
        for g in &scene.glows {
            if !(has_static_backdrop && is_static_backdrop_glow(g)) {
                active_layers[usize::from(g.z_layer)] = true;
            }
        }
        for q in &scene.quads {
            if !(has_static_backdrop && is_static_backdrop_quad(q)) {
                active_layers[usize::from(q.z_layer)] = true;
            }
        }
        for s in &scene.sprites {
            active_layers[usize::from(s.z_layer)] = true;
        }
        for t in &scene.texts {
            active_layers[usize::from(t.z_layer)] = true;
        }

        let mut surface = FrameSurface {
            buf: dst.as_mut_slice(),
            phys_w,
            phys_h,
            opaque_dst,
        };
        for (layer_idx, &is_active) in active_layers.iter().enumerate() {
            if !is_active {
                continue;
            }
            let z = layer_idx as u8;

            for glow in scene.glows.iter().filter(|g| g.z_layer == z) {
                if has_static_backdrop && is_static_backdrop_glow(glow) {
                    continue;
                }
                self.glow_cache.draw_glow(&mut surface, scale, glow);
            }

            for quad in scene.quads.iter().filter(|q| q.z_layer == z) {
                if has_static_backdrop && is_static_backdrop_quad(quad) {
                    continue;
                }
                draw_quad(&mut surface, scale, quad);
            }

            for sprite in scene.sprites.iter().filter(|s| s.z_layer == z) {
                draw_sprite(&mut surface, scale, sprite, &mut self.sprite_sx_scratch);
            }

            #[cfg(target_os = "macos")]
            if scene.texts.iter().any(|t| t.z_layer == z) {
                self.text_cache.draw_texts_for_layer(
                    &mut surface,
                    scale,
                    scene.terminal_font_family.as_deref(),
                    &scene.texts,
                    z,
                )?;
            }
        }

        let elapsed = started.elapsed();
        let render_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        let render_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        Ok(RenderTimings {
            width: phys_w,
            height: phys_h,
            render_us,
            render_ms,
        })
    }
}

impl MuxRenderTarget for SceneRasterTarget {
    fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
        let mut rgba = Vec::new();
        let timings = self.render_frame_into(scene, &mut rgba)?;
        Ok(RenderedFrame {
            width: timings.width,
            height: timings.height,
            logical_width: scene.logical_width,
            logical_height: scene.logical_height,
            scale: scene.scale,
            rgba_pixels: rgba,
            render_ms: timings.render_ms,
            backend: RenderBackendInfo {
                device_name: self.backend_name.to_owned(),
                activation_policy: ActivationPolicy::Prohibited,
            },
        })
    }

    fn backend_name(&self) -> &str {
        self.backend_name
    }
}

/// Zero-cost view of the target RGBA8 framebuffer passed to raster helpers.
struct FrameSurface<'a> {
    buf: &'a mut [u8],
    phys_w: u32,
    phys_h: u32,
    opaque_dst: bool,
}

#[inline]
fn is_static_backdrop_glow(glow: &SceneGlow) -> bool {
    glow.z_layer == Z_BACKDROP
        && glow.radius.is_finite()
        && glow.radius >= STATIC_BACKDROP_MIN_LOGICAL_PX
}

#[inline]
fn is_static_backdrop_quad(quad: &SceneQuad) -> bool {
    quad.z_layer == Z_BACKDROP
        && quad.width.is_finite()
        && quad.height.is_finite()
        && (quad.width >= STATIC_BACKDROP_MIN_LOGICAL_PX
            || quad.height >= STATIC_BACKDROP_MIN_LOGICAL_PX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StaticGlowKey {
    x_bits: u64,
    y_bits: u64,
    radius_bits: u64,
    inner: ColorRgba,
    mid: ColorRgba,
    outer: ColorRgba,
}

impl StaticGlowKey {
    #[inline]
    fn from_glow(g: &SceneGlow) -> Self {
        Self {
            x_bits: g.x.to_bits(),
            y_bits: g.y.to_bits(),
            radius_bits: g.radius.to_bits(),
            inner: g.inner_color,
            mid: g.mid_color,
            outer: g.outer_color,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StaticQuadKey {
    x_bits: u64,
    y_bits: u64,
    w_bits: u64,
    h_bits: u64,
    color: ColorRgba,
    border_color: Option<ColorRgba>,
    border_width_bits: u64,
    shadow_dx_bits: u64,
    shadow_dy_bits: u64,
    shadow_alpha: u8,
    corner_radius_bits: u64,
    outer_outline_color: Option<ColorRgba>,
    outer_outline_width_bits: u64,
    bevel_top_left: Option<ColorRgba>,
    bevel_bottom_right: Option<ColorRgba>,
    soft_shadow_blur_bits: u64,
    soft_shadow_color: Option<ColorRgba>,
}

impl StaticQuadKey {
    #[inline]
    fn from_quad(q: &SceneQuad) -> Self {
        Self {
            x_bits: q.x.to_bits(),
            y_bits: q.y.to_bits(),
            w_bits: q.width.to_bits(),
            h_bits: q.height.to_bits(),
            color: q.color,
            border_color: q.border_color,
            border_width_bits: q.border_width.to_bits(),
            shadow_dx_bits: q.shadow_dx.to_bits(),
            shadow_dy_bits: q.shadow_dy.to_bits(),
            shadow_alpha: q.shadow_alpha,
            corner_radius_bits: q.corner_radius.to_bits(),
            outer_outline_color: q.outer_outline_color,
            outer_outline_width_bits: q.outer_outline_width.to_bits(),
            bevel_top_left: q.bevel_top_left,
            bevel_bottom_right: q.bevel_bottom_right,
            soft_shadow_blur_bits: q.soft_shadow_blur.to_bits(),
            soft_shadow_color: q.soft_shadow_color,
        }
    }
}

#[derive(Debug)]
struct CachedBackdrop {
    phys_w: u32,
    phys_h: u32,
    scale_bits: u64,
    clear_color: ColorRgba,
    glows: Vec<StaticGlowKey>,
    quads: Vec<StaticQuadKey>,
    rgba: Vec<u8>,
}

impl CachedBackdrop {
    fn matches(
        &self,
        phys_w: u32,
        phys_h: u32,
        scale: f64,
        clear_color: ColorRgba,
        scene_glows: &[SceneGlow],
        scene_quads: &[SceneQuad],
    ) -> bool {
        if self.phys_w != phys_w
            || self.phys_h != phys_h
            || self.scale_bits != scale.to_bits()
            || self.clear_color != clear_color
        {
            return false;
        }
        let mut g_idx = 0usize;
        for g in scene_glows.iter().filter(|g| is_static_backdrop_glow(g)) {
            if self.glows.get(g_idx) != Some(&StaticGlowKey::from_glow(g)) {
                return false;
            }
            g_idx += 1;
        }
        if g_idx != self.glows.len() {
            return false;
        }
        let mut q_idx = 0usize;
        for q in scene_quads.iter().filter(|q| is_static_backdrop_quad(q)) {
            if self.quads.get(q_idx) != Some(&StaticQuadKey::from_quad(q)) {
                return false;
            }
            q_idx += 1;
        }
        q_idx == self.quads.len()
    }
}

#[inline]
const fn pack_rgba(c: ColorRgba) -> u32 {
    u32::from_ne_bytes([c.r, c.g, c.b, c.a])
}

/// Exact round-to-nearest `x / 255` for all `x` in `0..=65_025` (identical to `(x + 127) / 255`).
#[inline(always)]
const fn div255_round(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

#[inline]
fn fill_clear_color(buf: &mut [u8], color: ColorRgba) {
    if buf.len() < 4 {
        return;
    }
    if color.r == color.g && color.g == color.b && color.b == color.a {
        buf.fill(color.r);
        return;
    }
    buf[0] = color.r;
    buf[1] = color.g;
    buf[2] = color.b;
    buf[3] = color.a;
    let mut filled = 4usize;
    while filled < buf.len() {
        let step = filled.min(buf.len() - filled);
        buf.copy_within(0..step, filled);
        filled += step;
    }
}

#[inline]
fn build_radial_lut(inner: ColorRgba, mid: ColorRgba, outer: ColorRgba) -> [[u8; 4]; 257] {
    let lerp = |a: ColorRgba, b: ColorRgba, t: f64| -> [u8; 4] {
        let r = f64::from(a.r) + (f64::from(b.r) - f64::from(a.r)) * t;
        let g = f64::from(a.g) + (f64::from(b.g) - f64::from(a.g)) * t;
        let bl = f64::from(a.b) + (f64::from(b.b) - f64::from(a.b)) * t;
        let al = f64::from(a.a) + (f64::from(b.a) - f64::from(a.a)) * t;
        let a_u8 = al.round().clamp(0.0, 255.0) as u8;
        let af = f64::from(a_u8) / 255.0;
        [
            (r * af).round().clamp(0.0, 255.0) as u8,
            (g * af).round().clamp(0.0, 255.0) as u8,
            (bl * af).round().clamp(0.0, 255.0) as u8,
            a_u8,
        ]
    };
    let mut lut = [[0u8; 4]; 257];
    for (idx, slot) in lut.iter_mut().enumerate() {
        let t = (idx as f64) / 256.0;
        *slot = if t < 0.5 {
            lerp(inner, mid, t * 2.0)
        } else {
            lerp(mid, outer, (t - 0.5) * 2.0)
        };
    }
    lut
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlowStampKey {
    radius_px: u16,
    inner: u32,
    mid: u32,
    outer: u32,
}

#[derive(Debug)]
struct GlowStamp {
    size: u32,
    radius_px: i32,
    /// Premultiplied RGBA8 pixels (`[pr, pg, pb, sa]`).
    pixels: Vec<u8>,
    /// Active horizontal `[x_start, x_end)` span per row with `sa > 0`.
    row_spans: Vec<(u16, u16)>,
    last_used: u64,
}

#[derive(Debug)]
struct GlowStampCache {
    entries: HashMap<GlowStampKey, GlowStamp>,
    total_bytes: usize,
    tick: u64,
}

impl GlowStampCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            tick: 0,
        }
    }

    fn build_stamp(
        radius_px: u16,
        inner: ColorRgba,
        mid: ColorRgba,
        outer: ColorRgba,
    ) -> GlowStamp {
        let r = i32::from(radius_px);
        let size = (u32::from(radius_px) * 2) + 1;
        let size_usize = size as usize;
        let mut pixels = vec![0u8; size_usize * size_usize * 4];
        let mut row_spans = vec![(0u16, 0u16); size_usize];
        let lut = build_radial_lut(inner, mid, outer);
        let rad_f = f32::from(radius_px);
        let inv_rad_256 = 256.0f32 / rad_f;
        let r2_f = rad_f * rad_f;

        for (sy, span_slot) in row_spans.iter_mut().enumerate() {
            let dy = (sy as i32 - r) as f32;
            let dy2 = dy * dy;
            if dy2 >= r2_f {
                continue;
            }
            let max_dx = (r2_f - dy2).sqrt().floor() as i32;
            let sx_start = (r - max_dx).max(0) as usize;
            let sx_end = (r + max_dx + 1).min(size as i32) as usize;
            let row_base = sy * size_usize * 4;
            let mut active_lo = size_usize;
            let mut active_hi = 0usize;
            for sx in sx_start..sx_end {
                let dx = (sx as i32 - r) as f32;
                let dist = (dx * dx + dy2).sqrt();
                if dist >= rad_f {
                    continue;
                }
                let lut_idx = ((dist * inv_rad_256 + 0.5) as usize).min(256);
                let col = lut[lut_idx];
                if col[3] == 0 {
                    continue;
                }
                let off = row_base + sx * 4;
                pixels[off..off + 4].copy_from_slice(&col);
                if sx < active_lo {
                    active_lo = sx;
                }
                active_hi = sx + 1;
            }
            if active_hi > active_lo {
                *span_slot = (active_lo as u16, active_hi as u16);
            }
        }

        GlowStamp {
            size,
            radius_px: r,
            pixels,
            row_spans,
            last_used: 0,
        }
    }

    fn get_or_insert(
        &mut self,
        key: GlowStampKey,
        inner: ColorRgba,
        mid: ColorRgba,
        outer: ColorRgba,
    ) -> Option<&GlowStamp> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if self.entries.contains_key(&key) {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.last_used = tick;
            }
            return self.entries.get(&key);
        }

        let mut stamp = Self::build_stamp(key.radius_px, inner, mid, outer);
        stamp.last_used = tick;
        let entry_bytes = stamp.pixels.len() + stamp.row_spans.len() * 4;

        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_GLOW_CACHE_ENTRIES
                || self.total_bytes.saturating_add(entry_bytes) > MAX_GLOW_CACHE_BYTES)
        {
            let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&lru_key) {
                let removed_bytes = removed.pixels.len() + removed.row_spans.len() * 4;
                self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.entries.insert(key, stamp);
        self.entries.get(&key)
    }

    fn draw_glow(&mut self, surface: &mut FrameSurface<'_>, scale: f64, glow: &SceneGlow) {
        if !glow.x.is_finite()
            || !glow.y.is_finite()
            || !glow.radius.is_finite()
            || glow.radius <= 0.0
        {
            return;
        }
        if glow.inner_color.a == 0 && glow.mid_color.a == 0 && glow.outer_color.a == 0 {
            return;
        }
        let cx = glow.x * scale;
        let cy = glow.y * scale;
        let rad = glow.radius * scale;
        if !cx.is_finite() || !cy.is_finite() || !rad.is_finite() || rad < 0.5 {
            return;
        }
        let pw_f = f64::from(surface.phys_w);
        let ph_f = f64::from(surface.phys_h);
        if cx + rad <= 0.0 || cy + rad <= 0.0 || cx - rad >= pw_f || cy - rad >= ph_f {
            return;
        }

        let rad_px = rad.round().clamp(1.0, f64::from(u32::MAX)) as u32;
        if rad_px <= MAX_CACHED_GLOW_RADIUS_PX {
            let key = GlowStampKey {
                radius_px: rad_px as u16,
                inner: pack_rgba(glow.inner_color),
                mid: pack_rgba(glow.mid_color),
                outer: pack_rgba(glow.outer_color),
            };
            if let Some(stamp) =
                self.get_or_insert(key, glow.inner_color, glow.mid_color, glow.outer_color)
            {
                blit_glow_stamp(surface, stamp, cx.round() as i64, cy.round() as i64);
            }
            return;
        }

        draw_large_glow_lut(surface, cx, cy, rad, glow);
    }
}

fn blit_glow_stamp(surface: &mut FrameSurface<'_>, stamp: &GlowStamp, cx: i64, cy: i64) {
    let origin_x = cx - i64::from(stamp.radius_px);
    let origin_y = cy - i64::from(stamp.radius_px);
    let stamp_size = i64::from(stamp.size);
    let y0 = origin_y.max(0);
    let y1 = (origin_y + stamp_size).min(i64::from(surface.phys_h));
    if y1 <= y0 {
        return;
    }
    let stride = (surface.phys_w as usize) * 4;
    let stamp_stride = (stamp.size as usize) * 4;
    let phys_w_i64 = i64::from(surface.phys_w);

    for dy in y0..y1 {
        let sy = (dy - origin_y) as usize;
        let (span_lo, span_hi) = stamp.row_spans[sy];
        if span_hi <= span_lo {
            continue;
        }
        let x0 = (origin_x + i64::from(span_lo)).max(0);
        let x1 = (origin_x + i64::from(span_hi)).min(phys_w_i64);
        if x1 <= x0 {
            continue;
        }
        let sx_start = (x0 - origin_x) as usize;
        let count = (x1 - x0) as usize;
        let src_row = &stamp.pixels[sy * stamp_stride + sx_start * 4..][..count * 4];
        let dst_row = &mut surface.buf[(dy as usize) * stride + (x0 as usize) * 4..][..count * 4];
        blend_premul_span(dst_row, src_row, surface.opaque_dst);
    }
}

fn draw_large_glow_lut(
    surface: &mut FrameSurface<'_>,
    cx: f64,
    cy: f64,
    rad: f64,
    glow: &SceneGlow,
) {
    let x0_clip = ((cx - rad).floor() as i64).clamp(0, i64::from(surface.phys_w)) as i32;
    let y0_clip = ((cy - rad).floor() as i64).clamp(0, i64::from(surface.phys_h)) as i32;
    let x1_clip = ((cx + rad).ceil() as i64).clamp(0, i64::from(surface.phys_w)) as i32;
    let y1_clip = ((cy + rad).ceil() as i64).clamp(0, i64::from(surface.phys_h)) as i32;
    if x1_clip <= x0_clip || y1_clip <= y0_clip {
        return;
    }

    let lut = build_radial_lut(glow.inner_color, glow.mid_color, glow.outer_color);
    let stride = (surface.phys_w as usize) * 4;
    let cx_f = cx as f32;
    let cy_f = cy as f32;
    let rad_f = rad as f32;
    let r2_f = rad_f * rad_f;
    let inv_rad_256 = 256.0f32 / rad_f;

    for y in y0_clip..y1_clip {
        let dy = (y as f32) + 0.5 - cy_f;
        let dy2 = dy * dy;
        if dy2 >= r2_f {
            continue;
        }
        let max_dx = (r2_f - dy2).sqrt();
        let row_x0 = ((cx_f - max_dx).floor() as i32).max(x0_clip);
        let row_x1 = ((cx_f + max_dx).ceil() as i32).min(x1_clip);
        if row_x1 <= row_x0 {
            continue;
        }
        let row_base = (y as usize) * stride;
        let count = (row_x1 - row_x0) as usize;
        let dst_span = &mut surface.buf[row_base + (row_x0 as usize) * 4..][..count * 4];
        let mut dx = (row_x0 as f32) + 0.5 - cx_f;
        for dp in dst_span.as_chunks_mut::<4>().0 {
            let d2 = dx * dx + dy2;
            dx += 1.0;
            if d2 >= r2_f {
                continue;
            }
            let lut_idx = ((d2.sqrt() * inv_rad_256 + 0.5) as usize).min(256);
            let sp = lut[lut_idx];
            let sa = sp[3];
            if sa == 0 {
                continue;
            }
            blend_premul_pixel(dp, sp, surface.opaque_dst);
        }
    }
}

#[inline(always)]
fn blend_premul_pixel(dp: &mut [u8; 4], sp: [u8; 4], opaque_dst: bool) {
    let sa = sp[3];
    if sa == 255 {
        *dp = sp;
        return;
    }
    let inv_a = 255 - u32::from(sa);
    dp[0] = (u32::from(sp[0]) + div255_round(u32::from(dp[0]) * inv_a)).min(255) as u8;
    dp[1] = (u32::from(sp[1]) + div255_round(u32::from(dp[1]) * inv_a)).min(255) as u8;
    dp[2] = (u32::from(sp[2]) + div255_round(u32::from(dp[2]) * inv_a)).min(255) as u8;
    if !opaque_dst {
        dp[3] = (u32::from(sa) + div255_round(u32::from(dp[3]) * inv_a)).min(255) as u8;
    }
}

#[inline]
fn blend_premul_span(dst_row: &mut [u8], src_row: &[u8], opaque_dst: bool) {
    let dst_chunks = dst_row.as_chunks_mut::<4>().0;
    let src_chunks = src_row.as_chunks::<4>().0;
    let len = dst_chunks.len().min(src_chunks.len());
    if opaque_dst {
        let mut i = 0usize;
        while i < len {
            let sp = src_chunks[i];
            let sa = sp[3];
            if sa != 0 {
                if sa == 255 {
                    dst_chunks[i] = sp;
                } else {
                    let dp = &mut dst_chunks[i];
                    let inv_a = 255 - u32::from(sa);
                    dp[0] =
                        (u32::from(sp[0]) + div255_round(u32::from(dp[0]) * inv_a)).min(255) as u8;
                    dp[1] =
                        (u32::from(sp[1]) + div255_round(u32::from(dp[1]) * inv_a)).min(255) as u8;
                    dp[2] =
                        (u32::from(sp[2]) + div255_round(u32::from(dp[2]) * inv_a)).min(255) as u8;
                }
            }
            i += 1;
        }
    } else {
        let mut i = 0usize;
        while i < len {
            let sp = src_chunks[i];
            if sp[3] != 0 {
                blend_premul_pixel(&mut dst_chunks[i], sp, false);
            }
            i += 1;
        }
    }
}

fn scale_rect_to_pixels(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
    phys_w: u32,
    phys_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
    {
        return None;
    }
    let rx0 = (x * scale).round() as i64;
    let ry0 = (y * scale).round() as i64;
    let rx1 = ((x + width) * scale).round() as i64;
    let ry1 = ((y + height) * scale).round() as i64;
    let x0 = rx0.clamp(0, i64::from(phys_w)) as i32;
    let y0 = ry0.clamp(0, i64::from(phys_h)) as i32;
    let x1 = rx1.clamp(0, i64::from(phys_w)) as i32;
    let y1 = ry1.clamp(0, i64::from(phys_h)) as i32;
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((x0, y0, x1, y1))
    }
}

fn draw_quad(surface: &mut FrameSurface<'_>, scale: f64, quad: &SceneQuad) {
    let phys_w = surface.phys_w;
    let phys_h = surface.phys_h;
    let opaque_dst = surface.opaque_dst;
    let quad_px = scale_rect_to_pixels(
        quad.x,
        quad.y,
        quad.width,
        quad.height,
        scale,
        phys_w,
        phys_h,
    );

    // 1. Soft diffused drop shadow (feathered rings behind the panel).
    if quad.soft_shadow_blur > 0.0 && quad.soft_shadow_blur.is_finite() {
        if let Some(sc) = quad.soft_shadow_color {
            if sc.a > 0 {
                draw_soft_shadow(surface, scale, quad, sc, quad_px);
            }
        }
    }

    let buf = &mut *surface.buf;
    // 2. Hard pixel offset shadow (`3px 3px 0 rgba(0,0,0,0.55)`).
    if quad.shadow_alpha > 0 && (quad.shadow_dx != 0.0 || quad.shadow_dy != 0.0) {
        if let Some(srect) = scale_rect_to_pixels(
            quad.x + quad.shadow_dx,
            quad.y + quad.shadow_dy,
            quad.width,
            quad.height,
            scale,
            phys_w,
            phys_h,
        ) {
            let shadow_color = ColorRgba::rgba(0, 0, 0, quad.shadow_alpha);
            if quad.color.a == 255 && (quad.corner_radius <= 0.0 || !quad.corner_radius.is_finite())
            {
                if let Some(qrect) = quad_px {
                    draw_shadow_outside_opaque_quad(
                        buf,
                        phys_w,
                        srect,
                        qrect,
                        shadow_color,
                        opaque_dst,
                    );
                } else {
                    fill_rect_solid(buf, phys_w, srect, shadow_color, opaque_dst);
                }
            } else {
                fill_rect_solid(buf, phys_w, srect, shadow_color, opaque_dst);
            }
        }
    }

    // 3. Outer outline (`0 0 0 2px #120d0a` around `.v16-frame`).
    if quad.outer_outline_width > 0.0 && quad.outer_outline_width.is_finite() {
        if let Some(oc) = quad.outer_outline_color {
            if oc.a > 0 {
                let ow = quad.outer_outline_width;
                if let Some(outer_rect) = scale_rect_to_pixels(
                    quad.x - ow,
                    quad.y - ow,
                    quad.width + ow * 2.0,
                    quad.height + ow * 2.0,
                    scale,
                    phys_w,
                    phys_h,
                ) {
                    if let Some(qrect) = quad_px {
                        draw_shadow_outside_opaque_quad(
                            buf, phys_w, outer_rect, qrect, oc, opaque_dst,
                        );
                    } else {
                        fill_rect_solid(buf, phys_w, outer_rect, oc, opaque_dst);
                    }
                }
            }
        }
    }

    let Some((x0, y0, x1, y1)) = quad_px else {
        return;
    };

    let r_px = if quad.corner_radius > 0.0 && quad.corner_radius.is_finite() {
        (quad.corner_radius * scale).round().max(0.0) as i32
    } else {
        0
    };

    // 4. Fill.
    if quad.color.a > 0 {
        if r_px > 0 {
            fill_rounded_rect(buf, phys_w, (x0, y0, x1, y1), r_px, quad.color, opaque_dst);
        } else {
            fill_rect_solid(buf, phys_w, (x0, y0, x1, y1), quad.color, opaque_dst);
        }
    }

    // 5. Border.
    let mut bw = 0i32;
    let max_bw = (x1 - x0).max(y1 - y0).max(0);
    if quad.border_width > 0.0 && quad.border_width.is_finite() {
        if let Some(bc) = quad.border_color {
            if bc.a > 0 {
                bw = ((quad.border_width * scale).round() as i32).clamp(1, max_bw.max(1));
                if r_px > 0 {
                    stroke_rounded_rect_border(
                        buf,
                        phys_w,
                        (x0, y0, x1, y1),
                        r_px,
                        bw,
                        bc,
                        opaque_dst,
                    );
                } else {
                    stroke_rect_border(buf, phys_w, (x0, y0, x1, y1), bw, bc, opaque_dst);
                }
            }
        }
    }

    // 6. Inset top-left highlight & bottom-right shadow bevels (inside the border).
    let ix0 = x0.saturating_add(bw);
    let iy0 = y0.saturating_add(bw);
    let ix1 = x1.saturating_sub(bw);
    let iy1 = y1.saturating_sub(bw);
    if ix1 > ix0 && iy1 > iy0 {
        let bevel_px = ((2.0 * scale).round() as i32).max(1);
        let bx = bevel_px.min((ix1 - ix0) / 2);
        let by = bevel_px.min((iy1 - iy0) / 2);
        if let Some(tl) = quad.bevel_top_left {
            if tl.a > 0 && bx > 0 && by > 0 {
                fill_rect_solid(buf, phys_w, (ix0, iy0, ix1, iy0 + by), tl, opaque_dst);
                if iy1 > iy0 + by {
                    fill_rect_solid(buf, phys_w, (ix0, iy0 + by, ix0 + bx, iy1), tl, opaque_dst);
                }
            }
        }
        if let Some(br) = quad.bevel_bottom_right {
            if br.a > 0 && bx > 0 && by > 0 {
                fill_rect_solid(buf, phys_w, (ix0, iy1 - by, ix1, iy1), br, opaque_dst);
                if iy1 - by > iy0 {
                    fill_rect_solid(buf, phys_w, (ix1 - bx, iy0, ix1, iy1 - by), br, opaque_dst);
                }
            }
        }
    }
}

fn draw_soft_shadow(
    surface: &mut FrameSurface<'_>,
    scale: f64,
    quad: &SceneQuad,
    color: ColorRgba,
    quad_px: Option<(i32, i32, i32, i32)>,
) {
    let phys_w = surface.phys_w;
    let phys_h = surface.phys_h;
    let opaque_dst = surface.opaque_dst;
    let buf = &mut *surface.buf;
    let blur = quad.soft_shadow_blur.min(32.0);
    let y_off = (blur * 0.3).min(6.0);
    let rings: [(f64, u16); 4] = [(1.0, 22), (0.72, 34), (0.45, 48), (0.22, 60)];
    let base_a = u16::from(color.a);
    let opaque_square =
        quad.color.a == 255 && (quad.corner_radius <= 0.0 || !quad.corner_radius.is_finite());

    for (frac, weight) in rings {
        let pad = blur * frac * 0.55;
        let ring_alpha = ((base_a * weight) / 255).min(255) as u8;
        if ring_alpha == 0 {
            continue;
        }
        if let Some(srect) = scale_rect_to_pixels(
            quad.x - pad,
            quad.y + y_off - pad,
            quad.width + pad * 2.0,
            quad.height + pad * 2.0,
            scale,
            phys_w,
            phys_h,
        ) {
            let rc = ColorRgba::rgba(color.r, color.g, color.b, ring_alpha);
            if opaque_square {
                if let Some(qrect) = quad_px {
                    draw_shadow_outside_opaque_quad(buf, phys_w, srect, qrect, rc, opaque_dst);
                } else {
                    fill_rect_solid(buf, phys_w, srect, rc, opaque_dst);
                }
            } else {
                fill_rect_solid(buf, phys_w, srect, rc, opaque_dst);
            }
        }
    }
}

#[inline]
fn corner_inset(r: i32, oy: i32) -> i32 {
    let r2 = i64::from(r) * i64::from(r);
    let oy2 = i64::from(oy) * i64::from(oy);
    if oy2 >= r2 {
        return r;
    }
    let max_ox = ((r2 - oy2) as f64).sqrt().floor() as i32;
    (r - max_ox).max(0)
}

fn stroke_rounded_rect_border(
    buf: &mut [u8],
    phys_w: u32,
    rect: (i32, i32, i32, i32),
    radius: i32,
    bw: i32,
    color: ColorRgba,
    opaque_dst: bool,
) {
    let (x0, y0, x1, y1) = rect;
    let w = x1 - x0;
    let h = y1 - y0;
    let r = radius.min(w / 2).min(h / 2);
    if r <= 0 {
        stroke_rect_border(buf, phys_w, rect, bw, color, opaque_dst);
        return;
    }
    let inner_r = (r - bw).max(0);
    let iw = w - 2 * bw;
    let ih = h - 2 * bw;

    for y in y0..y1 {
        let dy = y - y0;
        let outer_inset = if dy < r {
            corner_inset(r, r - dy)
        } else if dy >= h - r {
            corner_inset(r, dy - (h - r - 1))
        } else {
            0
        };
        let ox0 = x0 + outer_inset;
        let ox1 = x1 - outer_inset;
        if ox1 <= ox0 {
            continue;
        }
        if dy < bw || dy >= h - bw || iw <= 0 || ih <= 0 {
            fill_row_span(buf, phys_w, y, ox0, ox1, color, opaque_dst);
            continue;
        }
        let inner_inset = if inner_r > 0 {
            let idx_y = dy - bw;
            if idx_y < inner_r {
                corner_inset(inner_r, inner_r - idx_y)
            } else if idx_y >= ih - inner_r {
                corner_inset(inner_r, idx_y - (ih - inner_r - 1))
            } else {
                0
            }
        } else {
            0
        };
        let ix0 = x0 + bw + inner_inset;
        let ix1 = x1 - bw - inner_inset;
        if ix1 <= ix0 {
            fill_row_span(buf, phys_w, y, ox0, ox1, color, opaque_dst);
        } else {
            if ix0 > ox0 {
                fill_row_span(buf, phys_w, y, ox0, ix0, color, opaque_dst);
            }
            if ox1 > ix1 {
                fill_row_span(buf, phys_w, y, ix1, ox1, color, opaque_dst);
            }
        }
    }
}

fn draw_shadow_outside_opaque_quad(
    buf: &mut [u8],
    phys_w: u32,
    shadow: (i32, i32, i32, i32),
    opaque: (i32, i32, i32, i32),
    color: ColorRgba,
    opaque_dst: bool,
) {
    let (sx0, sy0, sx1, sy1) = shadow;
    let (qx0, qy0, qx1, qy1) = opaque;
    if sy0 < qy0 {
        let top_y1 = sy1.min(qy0);
        if top_y1 > sy0 {
            fill_rect_solid(buf, phys_w, (sx0, sy0, sx1, top_y1), color, opaque_dst);
        }
    }
    if sy1 > qy1 {
        let bot_y0 = sy0.max(qy1);
        if sy1 > bot_y0 {
            fill_rect_solid(buf, phys_w, (sx0, bot_y0, sx1, sy1), color, opaque_dst);
        }
    }
    let my0 = sy0.max(qy0);
    let my1 = sy1.min(qy1);
    if my1 > my0 {
        if sx0 < qx0 {
            let left_x1 = sx1.min(qx0);
            if left_x1 > sx0 {
                fill_rect_solid(buf, phys_w, (sx0, my0, left_x1, my1), color, opaque_dst);
            }
        }
        if sx1 > qx1 {
            let right_x0 = sx0.max(qx1);
            if sx1 > right_x0 {
                fill_rect_solid(buf, phys_w, (right_x0, my0, sx1, my1), color, opaque_dst);
            }
        }
    }
}

#[inline]
fn fill_row_span(
    buf: &mut [u8],
    phys_w: u32,
    y: i32,
    x0: i32,
    x1: i32,
    color: ColorRgba,
    opaque_dst: bool,
) {
    if color.a == 0 || x1 <= x0 {
        return;
    }
    let stride = (phys_w as usize) * 4;
    let start = (y as usize) * stride + (x0 as usize) * 4;
    let row_bytes = ((x1 - x0) as usize) * 4;
    let row = &mut buf[start..start + row_bytes];
    if color.a == 255 {
        fill_clear_color(row, color);
        return;
    }
    let sa = u32::from(color.a);
    let inv_a = 255 - sa;
    let sr = u32::from(color.r) * sa;
    let sg = u32::from(color.g) * sa;
    let sb = u32::from(color.b) * sa;
    if opaque_dst {
        for px in row.as_chunks_mut::<4>().0 {
            px[0] = div255_round(sr + u32::from(px[0]) * inv_a) as u8;
            px[1] = div255_round(sg + u32::from(px[1]) * inv_a) as u8;
            px[2] = div255_round(sb + u32::from(px[2]) * inv_a) as u8;
        }
    } else {
        for px in row.as_chunks_mut::<4>().0 {
            if px[3] == 0 {
                *px = [color.r, color.g, color.b, color.a];
            } else {
                px[0] = div255_round(sr + u32::from(px[0]) * inv_a) as u8;
                px[1] = div255_round(sg + u32::from(px[1]) * inv_a) as u8;
                px[2] = div255_round(sb + u32::from(px[2]) * inv_a) as u8;
                px[3] = (sa + div255_round(u32::from(px[3]) * inv_a)).min(255) as u8;
            }
        }
    }
}

fn fill_rect_solid(
    buf: &mut [u8],
    phys_w: u32,
    rect: (i32, i32, i32, i32),
    color: ColorRgba,
    opaque_dst: bool,
) {
    if color.a == 0 {
        return;
    }
    let (x0, y0, x1, y1) = rect;
    let stride = (phys_w as usize) * 4;
    let x0_u = x0 as usize;
    let x1_u = x1 as usize;
    let row_bytes = (x1_u - x0_u) * 4;
    if row_bytes == 0 || y1 <= y0 {
        return;
    }

    if color.a == 255 {
        let first_start = (y0 as usize) * stride + x0_u * 4;
        fill_clear_color(&mut buf[first_start..first_start + row_bytes], color);
        for y in (y0 + 1)..y1 {
            let dst_start = (y as usize) * stride + x0_u * 4;
            buf.copy_within(first_start..first_start + row_bytes, dst_start);
        }
        return;
    }

    let sa = u32::from(color.a);
    let inv_a = 255 - sa;
    let sr = u32::from(color.r) * sa;
    let sg = u32::from(color.g) * sa;
    let sb = u32::from(color.b) * sa;

    if opaque_dst {
        for y in y0..y1 {
            let start = (y as usize) * stride + x0_u * 4;
            let row = &mut buf[start..start + row_bytes];
            for px in row.as_chunks_mut::<4>().0 {
                px[0] = div255_round(sr + u32::from(px[0]) * inv_a) as u8;
                px[1] = div255_round(sg + u32::from(px[1]) * inv_a) as u8;
                px[2] = div255_round(sb + u32::from(px[2]) * inv_a) as u8;
            }
        }
    } else {
        for y in y0..y1 {
            let start = (y as usize) * stride + x0_u * 4;
            let row = &mut buf[start..start + row_bytes];
            for px in row.as_chunks_mut::<4>().0 {
                if px[3] == 0 {
                    *px = [color.r, color.g, color.b, color.a];
                } else {
                    px[0] = div255_round(sr + u32::from(px[0]) * inv_a) as u8;
                    px[1] = div255_round(sg + u32::from(px[1]) * inv_a) as u8;
                    px[2] = div255_round(sb + u32::from(px[2]) * inv_a) as u8;
                    px[3] = (sa + div255_round(u32::from(px[3]) * inv_a)).min(255) as u8;
                }
            }
        }
    }
}

fn fill_rounded_rect(
    buf: &mut [u8],
    phys_w: u32,
    rect: (i32, i32, i32, i32),
    radius: i32,
    color: ColorRgba,
    opaque_dst: bool,
) {
    let (x0, y0, x1, y1) = rect;
    let w = x1 - x0;
    let h = y1 - y0;
    let r = radius.min(w / 2).min(h / 2);
    if r <= 0 {
        fill_rect_solid(buf, phys_w, rect, color, opaque_dst);
        return;
    }
    // Top rounded rows.
    for dy in 0..r {
        let inset = corner_inset(r, r - dy);
        fill_row_span(
            buf,
            phys_w,
            y0 + dy,
            x0 + inset,
            x1 - inset,
            color,
            opaque_dst,
        );
    }
    // Middle full-width rectangle.
    if y1 - r > y0 + r {
        fill_rect_solid(buf, phys_w, (x0, y0 + r, x1, y1 - r), color, opaque_dst);
    }
    // Bottom rounded rows.
    for dy in (h - r).max(r)..h {
        let inset = corner_inset(r, dy - (h - r - 1));
        fill_row_span(
            buf,
            phys_w,
            y0 + dy,
            x0 + inset,
            x1 - inset,
            color,
            opaque_dst,
        );
    }
}

fn stroke_rect_border(
    buf: &mut [u8],
    phys_w: u32,
    rect: (i32, i32, i32, i32),
    bw: i32,
    color: ColorRgba,
    opaque_dst: bool,
) {
    let (x0, y0, x1, y1) = rect;
    let bx = bw.min((x1 - x0 + 1) / 2);
    let by = bw.min((y1 - y0 + 1) / 2);
    if bx <= 0 || by <= 0 {
        return;
    }
    // Top and bottom full-width border strips.
    fill_rect_solid(buf, phys_w, (x0, y0, x1, y0 + by), color, opaque_dst);
    if y1 - by > y0 + by {
        fill_rect_solid(buf, phys_w, (x0, y1 - by, x1, y1), color, opaque_dst);
    } else if y1 > y0 + by {
        fill_rect_solid(buf, phys_w, (x0, y0 + by, x1, y1), color, opaque_dst);
        return;
    }
    // Left and right inner vertical strips between top and bottom borders.
    let mid_y0 = y0 + by;
    let mid_y1 = y1 - by;
    if mid_y1 > mid_y0 {
        fill_rect_solid(
            buf,
            phys_w,
            (x0, mid_y0, x0 + bx, mid_y1),
            color,
            opaque_dst,
        );
        if x1 - bx > x0 + bx {
            fill_rect_solid(
                buf,
                phys_w,
                (x1 - bx, mid_y0, x1, mid_y1),
                color,
                opaque_dst,
            );
        } else if x1 > x0 + bx {
            fill_rect_solid(
                buf,
                phys_w,
                (x0 + bx, mid_y0, x1, mid_y1),
                color,
                opaque_dst,
            );
        }
    }
}

fn draw_sprite(
    surface: &mut FrameSurface<'_>,
    scale: f64,
    sprite: &SceneSprite,
    sx_scratch: &mut Vec<usize>,
) {
    let phys_w = surface.phys_w;
    let phys_h = surface.phys_h;
    let opaque_dst = surface.opaque_dst;
    let buf = &mut *surface.buf;
    if sprite.tex_w == 0 || sprite.tex_h == 0 {
        return;
    }
    let expected_len = (sprite.tex_w as usize)
        .saturating_mul(sprite.tex_h as usize)
        .saturating_mul(4);
    if sprite.rgba_pixels.len() < expected_len {
        return;
    }
    if !sprite.x.is_finite()
        || !sprite.y.is_finite()
        || !sprite.width.is_finite()
        || !sprite.height.is_finite()
        || sprite.width <= 0.0
        || sprite.height <= 0.0
    {
        return;
    }

    let raw_x0 = i128::from((sprite.x * scale).round() as i64);
    let raw_y0 = i128::from((sprite.y * scale).round() as i64);
    let raw_x1 = i128::from(((sprite.x + sprite.width) * scale).round() as i64);
    let raw_y1 = i128::from(((sprite.y + sprite.height) * scale).round() as i64);
    let dst_w = raw_x1 - raw_x0;
    let dst_h = raw_y1 - raw_y0;
    if dst_w <= 0 || dst_h <= 0 {
        return;
    }

    let x0 = raw_x0.clamp(0, i128::from(phys_w));
    let y0 = raw_y0.clamp(0, i128::from(phys_h));
    let x1 = raw_x1.clamp(0, i128::from(phys_w));
    let y1 = raw_y1.clamp(0, i128::from(phys_h));
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    let tex_wf = f64::from(sprite.tex_w);
    let tex_hf = f64::from(sprite.tex_h);
    let (src_x0, src_y0, src_w, src_h) = match sprite.src_rect {
        Some([sx, sy, sw, sh]) => {
            if !sx.is_finite() || !sy.is_finite() || !sw.is_finite() || !sh.is_finite() {
                return;
            }
            let x0_f = f64::from(sx).clamp(0.0, tex_wf);
            let y0_f = f64::from(sy).clamp(0.0, tex_hf);
            let x1_f = (f64::from(sx) + f64::from(sw)).clamp(x0_f, tex_wf);
            let y1_f = (f64::from(sy) + f64::from(sh)).clamp(y0_f, tex_hf);
            let cw = x1_f - x0_f;
            let ch = y1_f - y0_f;
            if cw <= 0.0 || ch <= 0.0 {
                return;
            }
            (x0_f, y0_f, cw, ch)
        }
        None => (0.0, 0.0, tex_wf, tex_hf),
    };
    let sx_min_i = (src_x0.floor() as i64).clamp(0, i64::from(sprite.tex_w - 1));
    let sx_max_i = (((src_x0 + src_w - 0.01).max(src_x0)).floor() as i64)
        .clamp(sx_min_i, i64::from(sprite.tex_w - 1));
    let sy_min_i = (src_y0.floor() as i64).clamp(0, i64::from(sprite.tex_h - 1));
    let sy_max_i = (((src_y0 + src_h - 0.01).max(src_y0)).floor() as i64)
        .clamp(sy_min_i, i64::from(sprite.tex_h - 1));

    let stride = (phys_w as usize) * 4;
    let tex_stride = (sprite.tex_w as usize) * 4;
    let dst_wf = dst_w as f64;
    let dst_hf = dst_h as f64;

    // Precompute source column byte offsets once per sprite matching Metal's `nearest_sampler` UVs.
    sx_scratch.clear();
    let span_w = (x1 - x0) as usize;
    sx_scratch.reserve(span_w);
    for dx in x0..x1 {
        let t = ((((dx - raw_x0) as f64) + 0.5) / dst_wf).clamp(0.0, 1.0);
        let t_eff = if sprite.flip_x { 1.0 - t } else { t };
        let sx = ((src_x0 + t_eff * src_w).floor() as i64).clamp(sx_min_i, sx_max_i) as usize;
        sx_scratch.push(sx * 4);
    }

    let x0_bytes = (x0 as usize) * 4;
    for dy in y0..y1 {
        let ty = ((((dy - raw_y0) as f64) + 0.5) / dst_hf).clamp(0.0, 1.0);
        let sy = ((src_y0 + ty * src_h).floor() as i64).clamp(sy_min_i, sy_max_i) as usize;
        let src_row = &sprite.rgba_pixels[sy * tex_stride..(sy + 1) * tex_stride];
        let dst_span = &mut buf[(dy as usize) * stride + x0_bytes..][..span_w * 4];
        for (dp, &s_off) in dst_span
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(sx_scratch.iter())
        {
            let sa = src_row[s_off + 3];
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                *dp = [src_row[s_off], src_row[s_off + 1], src_row[s_off + 2], 255];
            } else if opaque_dst {
                let sa_u = u32::from(sa);
                let inv_a = 255 - sa_u;
                dp[0] =
                    div255_round(u32::from(src_row[s_off]) * sa_u + u32::from(dp[0]) * inv_a) as u8;
                dp[1] =
                    div255_round(u32::from(src_row[s_off + 1]) * sa_u + u32::from(dp[1]) * inv_a)
                        as u8;
                dp[2] =
                    div255_round(u32::from(src_row[s_off + 2]) * sa_u + u32::from(dp[2]) * inv_a)
                        as u8;
            } else {
                blend_pixel(
                    dp,
                    [src_row[s_off], src_row[s_off + 1], src_row[s_off + 2], sa],
                );
            }
        }
    }
}

#[inline]
fn blend_pixel(dst: &mut [u8; 4], src: [u8; 4]) {
    let sa = u32::from(src[3]);
    if sa == 0 {
        return;
    }
    if sa == 255 || dst[3] == 0 {
        *dst = src;
        return;
    }
    let inv_a = 255 - sa;
    dst[0] = div255_round(u32::from(src[0]) * sa + u32::from(dst[0]) * inv_a) as u8;
    dst[1] = div255_round(u32::from(src[1]) * sa + u32::from(dst[1]) * inv_a) as u8;
    dst[2] = div255_round(u32::from(src[2]) * sa + u32::from(dst[2]) * inv_a) as u8;
    dst[3] = (sa + div255_round(u32::from(dst[3]) * inv_a)).min(255) as u8;
}

#[cfg(target_os = "macos")]
pub(crate) use macos_text::{
    CoreTextCache, GlyphBitmap, RasterizedGlyphRun, ShapedCellGlyph, MAX_PHYS_FONT_SIZE,
};

#[cfg(target_os = "macos")]
mod macos_text {
    use std::collections::HashMap;
    use std::ffi::{c_char, c_void, CStr};
    use std::fmt::Write as _;
    use std::ptr::{null, null_mut, NonNull};
    use std::sync::OnceLock;

    use crate::render_target::{
        compute_cell_decorations, effective_cell_color, eval_undercurl_coverage,
        gamma_correct_text_mask, is_procedural_sprite_char, iter_cell_grid_clusters,
        rasterize_procedural_sprite, CellDecorationParams, ColorRgba,
        UndercurlGeometry,
    };

    use super::{
        blend_pixel, blend_premul_span, div255_round, fill_rect_solid, font_family_style_hash,
        italic_overhang_px, normalize_terminal_font_family, FrameSurface, RenderError, SceneText,
        TerminalCellMetrics, TextAlign, DEFAULT_TERMINAL_FONT_FAMILY, FONT_BOLD_BYTES,
        FONT_ITALIC_BYTES, FONT_REGULAR_BYTES,
    };

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_IMAGE_BYTE_ORDER_32_BIG: u32 = 4 << 12;
    const RGBA_PREMUL_BITMAP_INFO: u32 =
        K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_IMAGE_BYTE_ORDER_32_BIG;
    const K_CT_FONT_TRAIT_ITALIC: u32 = 1 << 0;
    const K_CT_FONT_TRAIT_BOLD: u32 = 1 << 1;
    /// `kCTFontTraitColorGlyphs` (`1 << 13`): marks `'sbix'`, `'COLR'`, or `'SVG '` color fonts.
    const K_CT_FONT_TRAIT_COLOR_GLYPHS: u32 = 1 << 13;
    /// `kCTFontOrientationHorizontal` (`1`).
    const K_CT_FONT_ORIENTATION_HORIZONTAL: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CFRange {
        location: isize,
        length: isize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    /// Hard entry cap for the bounded LRU CoreText tight-bitmap cache.
    const MAX_TEXT_CACHE_ENTRIES: usize = 1024;
    /// Hard byte cap for the bounded LRU CoreText tight-bitmap cache (`16 MiB`).
    const MAX_TEXT_CACHE_BYTES: usize = 16 * 1024 * 1024;
    const MAX_TEXT_BITMAP_WIDTH: i32 = 4096;
    const MAX_TEXT_BITMAP_HEIGHT: i32 = 512;
    pub(crate) const MAX_PHYS_FONT_SIZE: f64 = 256.0;
    const GLYPH_PAD_PX: i32 = 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGAffineTransform {
        a: f64,
        b: f64,
        c: f64,
        d: f64,
        tx: f64,
        ty: f64,
    }

    impl CGAffineTransform {
        const IDENTITY: Self = Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        /// ~12-degree forward oblique shear used for bold+italic (`0xProto` ships Regular/Bold/Italic).
        const OBLIQUE: Self = Self {
            a: 1.0,
            b: 0.0,
            c: 0.21,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
        fn CFArrayGetCount(the_array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
        fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFAttributedStringCreate(
            alloc: *const c_void,
            str_ref: *const c_void,
            attributes: *const c_void,
        ) -> *const c_void;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> *const c_void;
        fn CGColorCreate(space: *const c_void, components: *const f64) -> *const c_void;
        fn CGDataProviderCreateWithData(
            info: *mut c_void,
            data: *const c_void,
            size: usize,
            release_data: *const c_void,
        ) -> *const c_void;
        fn CGFontCreateWithDataProvider(provider: *const c_void) -> *const c_void;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *const c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextSetTextMatrix(c: *mut c_void, t: CGAffineTransform);
        fn CGContextSetTextPosition(c: *mut c_void, x: f64, y: f64);
        fn CGContextSetAlpha(c: *mut c_void, alpha: f64);
        fn CGContextSetRGBFillColor(c: *mut c_void, r: f64, g: f64, b: f64, a: f64);
    }

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        static kCTFontAttributeName: *const c_void;
        static kCTFontFamilyNameAttribute: *const c_void;
        static kCTForegroundColorAttributeName: *const c_void;
        fn CTFontCreateWithGraphicsFont(
            graphics_font: *const c_void,
            size: f64,
            matrix: *const CGAffineTransform,
            attributes: *const c_void,
        ) -> *const c_void;
        fn CTFontDescriptorCreateWithAttributes(attributes: *const c_void) -> *const c_void;
        fn CTFontCreateWithFontDescriptor(
            descriptor: *const c_void,
            size: f64,
            matrix: *const CGAffineTransform,
        ) -> *const c_void;
        fn CTFontCreateCopyWithSymbolicTraits(
            font: *const c_void,
            size: f64,
            matrix: *const CGAffineTransform,
            sym_trait_value: u32,
            sym_trait_mask: u32,
        ) -> *const c_void;
        fn CTFontGetAscent(font: *const c_void) -> f64;
        fn CTFontGetDescent(font: *const c_void) -> f64;
        fn CTFontGetLeading(font: *const c_void) -> f64;
        fn CTFontGetSymbolicTraits(font: *const c_void) -> u32;
        fn CTFontCopyPostScriptName(font: *const c_void) -> *const c_void;
        fn CTFontCopyFamilyName(font: *const c_void) -> *const c_void;
        fn CTFontGetGlyphsForCharacters(
            font: *const c_void,
            characters: *const u16,
            glyphs: *mut u16,
            count: isize,
        ) -> bool;
        fn CTFontGetAdvancesForGlyphs(
            font: *const c_void,
            orientation: u32,
            glyphs: *const u16,
            advances: *mut CGSize,
            count: isize,
        ) -> f64;
        fn CTFontGetBoundingRectsForGlyphs(
            font: *const c_void,
            orientation: u32,
            glyphs: *const u16,
            bounding_rects: *mut CGRect,
            count: isize,
        ) -> CGRect;
        fn CTFontDrawGlyphs(
            font: *const c_void,
            glyphs: *const u16,
            positions: *const CGPoint,
            count: usize,
            context: *mut c_void,
        );
        fn CTFontManagerCopyAvailableFontFamilyNames() -> *const c_void;
        fn CTLineCreateWithAttributedString(attr_string: *const c_void) -> *const c_void;
        fn CTLineGetGlyphRuns(line: *const c_void) -> *const c_void;
        fn CTRunGetGlyphCount(run: *const c_void) -> isize;
        fn CTRunGetAttributes(run: *const c_void) -> *const c_void;
        fn CTRunGetGlyphs(run: *const c_void, range: CFRange, buffer: *mut u16);
        fn CTRunGetPositions(run: *const c_void, range: CFRange, buffer: *mut CGPoint);
        fn CTRunGetStringIndices(run: *const c_void, range: CFRange, buffer: *mut isize);
        fn CTLineGetTypographicBounds(
            line: *const c_void,
            ascent: *mut f64,
            descent: *mut f64,
            leading: *mut f64,
        ) -> f64;
        fn CTLineDraw(line: *const c_void, context: *mut c_void);
    }

    /// RAII wrapper releasing any retained CoreFoundation/CoreGraphics/CoreText object on drop.
    #[derive(Debug)]
    pub(crate) struct CfRef(NonNull<c_void>);

    // SAFETY: Cached immutable CTFont / CGFont / CGColorSpace references are thread-safe per Apple docs.
    unsafe impl Send for CfRef {}
    // SAFETY: Cached immutable CTFont / CGFont / CGColorSpace references are thread-safe per Apple docs.
    unsafe impl Sync for CfRef {}

    impl CfRef {
        fn from_raw(ptr: *const c_void, label: &str) -> Result<Self, RenderError> {
            NonNull::new(ptr.cast_mut()).map(Self).ok_or_else(|| {
                RenderError::CommandExecution(format!(
                    "CoreText/CoreGraphics returned null for {label}"
                ))
            })
        }

        fn retain_raw(ptr: *const c_void, label: &str) -> Result<Self, RenderError> {
            if ptr.is_null() {
                return Err(RenderError::CommandExecution(format!(
                    "CoreText/CoreGraphics null pointer for retain({label})"
                )));
            }
            // SAFETY: `ptr` is a valid non-null CF object; `CFRetain` increments refcount (+1).
            let retained = unsafe { CFRetain(ptr) };
            Self::from_raw(retained, label)
        }

        const fn as_ptr(&self) -> *const c_void {
            self.0.as_ptr().cast_const()
        }

        const fn as_mut_ptr(&self) -> *mut c_void {
            self.0.as_ptr()
        }
    }

    impl Drop for CfRef {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned CF/CG/CT object retained by a `Create` API.
            unsafe { CFRelease(self.0.as_ptr().cast_const()) };
        }
    }

    struct GlobalFontAssets {
        regular_cg: CfRef,
        bold_cg: CfRef,
        italic_cg: CfRef,
        rgb_space: CfRef,
        /// Discovered installed Nerd Font / Powerline / Symbols families probed when primary
        /// `0xProto` + macOS system cascade returns `.notdef` for a PUA code point.
        pua_families: Vec<String>,
    }

    const fn is_pua_char(ch: char) -> bool {
        matches!(ch as u32, 0xE000..=0xF8FF | 0x000F_0000..=0x0010_FFFD)
    }

    fn discover_pua_fallback_families() -> Vec<String> {
        // SAFETY: `CTFontManagerCopyAvailableFontFamilyNames` takes no args and returns +1 CFArrayRef.
        let arr_ptr = unsafe { CTFontManagerCopyAvailableFontFamilyNames() };
        let Ok(arr) = CfRef::from_raw(arr_ptr, "CTFontManagerCopyAvailableFontFamilyNames") else {
            return Vec::new();
        };
        // SAFETY: `arr` is a valid CFArrayRef of CFStringRef family names.
        let count = unsafe { CFArrayGetCount(arr.as_ptr()) }.max(0);
        let mut tier0 = Vec::new();
        let mut tier1 = Vec::new();
        let mut tier2 = Vec::new();
        let mut buf = [0 as c_char; 256];
        for idx in 0..count {
            // SAFETY: `idx` is strictly within `0..count`.
            let s_ptr = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
            if s_ptr.is_null() {
                continue;
            }
            // SAFETY: `s_ptr` is a CFStringRef, `buf` is a 256-byte writable buffer.
            let ok = unsafe {
                CFStringGetCString(
                    s_ptr,
                    buf.as_mut_ptr(),
                    buf.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                )
            };
            if ok == 0 {
                continue;
            }
            // SAFETY: `CFStringGetCString` NUL-terminates `buf` on success.
            let Ok(name) = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str() else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.contains("symbols") && lower.contains("nerd") {
                tier0.push(name.to_owned());
            } else if lower.contains("0xproto")
                && (lower.contains("nerd") || lower.ends_with(" nf") || lower.ends_with(" nfm"))
            {
                tier1.push(name.to_owned());
            } else if lower.contains("nerd")
                || lower.contains("powerline")
                || lower.contains("meslo")
                || lower.ends_with(" nf")
                || lower.ends_with(" nfm")
                || lower.ends_with(" nfp")
            {
                tier2.push(name.to_owned());
            }
        }
        tier0.sort();
        tier1.sort();
        tier2.sort();
        let mut out = Vec::with_capacity(8);
        for name in tier0.into_iter().chain(tier1).chain(tier2) {
            if !out.contains(&name) {
                out.push(name);
                if out.len() >= 8 {
                    break;
                }
            }
        }
        out
    }

    fn global_font_assets() -> Result<&'static GlobalFontAssets, RenderError> {
        static ASSETS: OnceLock<Result<GlobalFontAssets, String>> = OnceLock::new();
        let res = ASSETS.get_or_init(|| {
            let load_cg_font = |bytes: &'static [u8], name: &str| -> Result<CfRef, String> {
                // SAFETY: `bytes` is `'static`, so `release_data` can be null.
                let provider_ptr = unsafe {
                    CGDataProviderCreateWithData(
                        null_mut(),
                        bytes.as_ptr().cast::<c_void>(),
                        bytes.len(),
                        null(),
                    )
                };
                let provider = CfRef::from_raw(provider_ptr, name).map_err(|e| e.to_string())?;
                // SAFETY: `provider` is a valid CGDataProviderRef.
                let cg_font_ptr = unsafe { CGFontCreateWithDataProvider(provider.as_ptr()) };
                CfRef::from_raw(cg_font_ptr, name).map_err(|e| e.to_string())
            };
            let regular_cg = load_cg_font(FONT_REGULAR_BYTES, "0xProto-Regular.ttf")?;
            let bold_cg = load_cg_font(FONT_BOLD_BYTES, "0xProto-Bold.ttf")?;
            let italic_cg = load_cg_font(FONT_ITALIC_BYTES, "0xProto-Italic.ttf")?;
            // SAFETY: `CGColorSpaceCreateDeviceRGB` takes no arguments and returns +1 ref.
            let space_ptr = unsafe { CGColorSpaceCreateDeviceRGB() };
            let rgb_space =
                CfRef::from_raw(space_ptr, "CGColorSpaceDeviceRGB").map_err(|e| e.to_string())?;
            let pua_families = discover_pua_fallback_families();
            Ok(GlobalFontAssets {
                regular_cg,
                bold_cg,
                italic_cg,
                rgb_space,
                pua_families,
            })
        });
        res.as_ref()
            .map_err(|msg| RenderError::CommandExecution(msg.clone()))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct TextStyleKey {
        family_hash: u64,
        phys_size_tenths: u32,
        bold: bool,
        italic: bool,
    }

    #[derive(Debug)]
    enum CachedGlyphPixels {
        /// Tightly cropped `R8` coverage mask (`width * height` bytes), tinted via gamma-1.8 LUT.
        AlphaMask(Vec<u8>),
        /// Tightly cropped premultiplied RGBA8 color emoji (`width * height * 4` bytes).
        ColorRgba8(Vec<u8>),
    }

    impl CachedGlyphPixels {
        fn byte_len(&self) -> usize {
            match self {
                Self::AlphaMask(v) | Self::ColorRgba8(v) => v.len(),
            }
        }
    }

    #[derive(Debug)]
    struct CachedTextRun {
        width: u32,
        height: u32,
        pad_x: i32,
        baseline_from_top: i32,
        line_width: f64,
        pixels: CachedGlyphPixels,
        last_used: u64,
    }

    /// Tightly cropped glyph payload ready for either the `R8Unorm` or `BGRA8Unorm` GPU atlas.
    #[derive(Debug)]
    pub(crate) enum GlyphBitmap {
        AlphaMask(Vec<u8>),
        /// Premultiplied `BGRA8Unorm` pixels (`width * height * 4`) from `kCTFontTraitColorGlyphs`.
        ColorBgra8(Vec<u8>),
    }

    /// Tightly cropped glyph bitmap and typographic metrics for GPU glyph-atlas upload.
    #[derive(Debug)]
    pub(crate) struct RasterizedGlyphRun {
        pub width: u32,
        pub height: u32,
        pub pad_x: i32,
        pub baseline_from_top: i32,
        pub line_width: f64,
        pub bitmap: GlyphBitmap,
    }

    /// Source payload for rasterizing a shaped cell-grid glyph on cache miss.
    #[derive(Debug)]
    pub(crate) enum ShapedGlyphSource {
        /// Primary resolved font glyph (`run_font == primary_font`), zero `CFRetain` needed.
        PrimaryGlyph { glyph_id: u16, is_color: bool },
        /// Direct `CTFontDrawGlyphs` for a fallback `(CTFontRef, CGGlyph)` from `CTLine`/`CTRun`.
        Glyph {
            font: CfRef,
            glyph_id: u16,
            is_color: bool,
        },
        /// Single grapheme cluster routed through full PUA/Nerd Font/fallback shaping.
        Cluster(String),
        /// Pixel-snapped 2D procedural sprite anchored to the exact physical cell rectangle.
        ProceduralSprite { ch: char, cell_w: u32, cell_h: u32 },
    }

    #[derive(Debug, Clone)]
    struct CachedPrimaryShapedGlyph {
        col_delta: usize,
        x_offset_px: f64,
        y_offset_px: f64,
        cache_key: String,
        glyph_id: u16,
        is_color: bool,
    }

    /// One cell-anchored glyph produced by shared CoreText `CTLine`/`CTRun` shaping or the
    /// pixel-snapped procedural 2D sprite engine.
    #[derive(Debug)]
    pub(crate) struct ShapedCellGlyph {
        pub col: usize,
        pub span_width: u16,
        pub x_offset_px: f64,
        pub y_offset_px: f64,
        /// When `true`, anchors vertically to the snapped cell top `ry.round()` instead of font baseline.
        pub cell_anchored: bool,
        pub cache_key: String,
        pub source: ShapedGlyphSource,
    }

    #[inline]
    fn single_procedural_char(grapheme: &str) -> Option<char> {
        let mut chars = grapheme.chars();
        let ch = chars.next()?;
        (chars.next().is_none() && is_procedural_sprite_char(ch)).then_some(ch)
    }

    fn rasterize_procedural_sprite_run(ch: char, cell_w: u32, cell_h: u32) -> CachedTextRun {
        let Some(mask) = rasterize_procedural_sprite(ch, cell_w, cell_h) else {
            return CachedTextRun {
                width: 0,
                height: 0,
                pad_x: 0,
                baseline_from_top: 0,
                line_width: f64::from(cell_w),
                pixels: CachedGlyphPixels::AlphaMask(Vec::new()),
                last_used: 0,
            };
        };
        CachedTextRun {
            width: mask.width,
            height: mask.height,
            pad_x: -mask.crop_x,
            baseline_from_top: -mask.crop_y,
            line_width: f64::from(cell_w),
            pixels: CachedGlyphPixels::AlphaMask(mask.alpha),
            last_used: 0,
        }
    }

    fn cf_string_to_rust(cf_str: *const c_void) -> Option<String> {
        if cf_str.is_null() {
            return None;
        }
        let mut buf = [0 as c_char; 256];
        // SAFETY: `cf_str` is a valid `CFStringRef`, `buf` is a 256-byte writable buffer.
        let ok = unsafe {
            CFStringGetCString(
                cf_str,
                buf.as_mut_ptr(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: `CFStringGetCString` NUL-terminates `buf` on success.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .ok()
            .map(str::to_owned)
    }

    fn fnv1a_64(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    fn font_postscript_hash(ct_font: *const c_void) -> u64 {
        // SAFETY: `ct_font` is a valid `CTFontRef`; returns +1 `CFStringRef`.
        let ps_ptr = unsafe { CTFontCopyPostScriptName(ct_font) };
        let Ok(ps_ref) = CfRef::from_raw(ps_ptr, "CTFontCopyPostScriptName") else {
            return 0;
        };
        cf_string_to_rust(ps_ref.as_ptr()).map_or(0, |s| fnv1a_64(s.as_bytes()))
    }

    fn resolve_bundled_0xproto_ct_font(
        bold: bool,
        italic: bool,
        size: f64,
    ) -> Result<CfRef, RenderError> {
        let assets = global_font_assets()?;
        let oblique = CGAffineTransform::OBLIQUE;
        let (cg_font, matrix) = match (bold, italic) {
            (false, false) => (assets.regular_cg.as_ptr(), null()),
            (true, false) => (assets.bold_cg.as_ptr(), null()),
            (false, true) => (assets.italic_cg.as_ptr(), null()),
            (true, true) => (assets.bold_cg.as_ptr(), &raw const oblique),
        };
        // SAFETY: Valid `CGFontRef`, positive `size`, and optional static matrix pointer.
        let ct_ptr = unsafe { CTFontCreateWithGraphicsFont(cg_font, size, matrix, null()) };
        CfRef::from_raw(ct_ptr, "CTFontCreateWithGraphicsFont")
    }

    /// Resolves a `CTFont` for `(family, bold, italic, size)`, honoring native Bold/Italic/Bold+Italic
    /// faces on installed system fonts and falling back cleanly to bundled `0xProto` if missing.
    fn resolve_ct_font_uncached(
        family: &str,
        bold: bool,
        italic: bool,
        size: f64,
    ) -> Result<CfRef, RenderError> {
        let norm = normalize_terminal_font_family(family);
        if norm.eq_ignore_ascii_case(DEFAULT_TERMINAL_FONT_FAMILY) {
            return resolve_bundled_0xproto_ct_font(bold, italic, size);
        }
        let cf_name = create_cf_string(&norm)?;
        let keys = unsafe { [kCTFontFamilyNameAttribute] };
        let values = [cf_name.as_ptr()];
        // SAFETY: Single-entry CFDictionary mapping `kCTFontFamilyNameAttribute` to `cf_name`.
        let attrs_ptr = unsafe {
            CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                (&raw const kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
            )
        };
        let Ok(attrs) = CfRef::from_raw(attrs_ptr, "CFDictionaryCreate(user_family)") else {
            return resolve_bundled_0xproto_ct_font(bold, italic, size);
        };
        // SAFETY: `attrs` is a valid CFDictionaryRef of font descriptor attributes.
        let desc_ptr = unsafe { CTFontDescriptorCreateWithAttributes(attrs.as_ptr()) };
        let Ok(desc) = CfRef::from_raw(desc_ptr, "CTFontDescriptorCreateWithAttributes(user)")
        else {
            return resolve_bundled_0xproto_ct_font(bold, italic, size);
        };
        // SAFETY: `desc` is a valid CTFontDescriptorRef and `size` is positive.
        let base_ptr = unsafe { CTFontCreateWithFontDescriptor(desc.as_ptr(), size, null()) };
        let Ok(base_font) = CfRef::from_raw(base_ptr, "CTFontCreateWithFontDescriptor(user)")
        else {
            return resolve_bundled_0xproto_ct_font(bold, italic, size);
        };

        // Verify macOS did not silently substitute Helvetica for an uninstalled font family name.
        // SAFETY: `base_font` is a valid `CTFontRef`; returns +1 `CFStringRef`.
        let resolved_fam_ptr = unsafe { CTFontCopyFamilyName(base_font.as_ptr()) };
        let matched = CfRef::from_raw(resolved_fam_ptr, "CTFontCopyFamilyName")
            .ok()
            .and_then(|s| cf_string_to_rust(s.as_ptr()))
            .is_some_and(|actual| actual.eq_ignore_ascii_case(&norm));
        if !matched {
            return resolve_bundled_0xproto_ct_font(bold, italic, size);
        }

        if !bold && !italic {
            return Ok(base_font);
        }

        let mut want_traits = 0u32;
        if bold {
            want_traits |= K_CT_FONT_TRAIT_BOLD;
        }
        if italic {
            want_traits |= K_CT_FONT_TRAIT_ITALIC;
        }
        // SAFETY: `base_font` is a valid `CTFontRef`; returns native Bold/Italic/Bold+Italic or null.
        let styled_ptr = unsafe {
            CTFontCreateCopyWithSymbolicTraits(
                base_font.as_ptr(),
                0.0,
                null(),
                want_traits,
                want_traits,
            )
        };
        if let Ok(native_styled) = CfRef::from_raw(styled_ptr, "CTFontCreateCopyWithSymbolicTraits")
        {
            return Ok(native_styled);
        }

        // If native Bold+Italic is absent, prefer native Bold + oblique shear over raw Regular.
        let oblique = CGAffineTransform::OBLIQUE;
        if bold && italic {
            // SAFETY: Valid `CTFontRef` querying native Bold trait.
            let bold_ptr = unsafe {
                CTFontCreateCopyWithSymbolicTraits(
                    base_font.as_ptr(),
                    0.0,
                    &raw const oblique,
                    K_CT_FONT_TRAIT_BOLD,
                    K_CT_FONT_TRAIT_BOLD,
                )
            };
            if let Ok(bold_oblique) =
                CfRef::from_raw(bold_ptr, "CTFontCreateCopyWithSymbolicTraits(bold_oblique)")
            {
                return Ok(bold_oblique);
            }
        }
        if italic {
            // SAFETY: Valid `desc` and static `oblique` transform matrix.
            let obl_ptr =
                unsafe { CTFontCreateWithFontDescriptor(desc.as_ptr(), size, &raw const oblique) };
            if let Ok(oblique_font) =
                CfRef::from_raw(obl_ptr, "CTFontCreateWithFontDescriptor(oblique)")
            {
                return Ok(oblique_font);
            }
        }
        Ok(base_font)
    }

    pub(super) fn measure_font_cell_metrics(
        font_family: &str,
        font_size: f64,
        scale: f64,
    ) -> Result<TerminalCellMetrics, RenderError> {
        let ct_font = resolve_ct_font_uncached(font_family, false, false, font_size)?;
        // SAFETY: `ct_font` is a valid retained `CTFontRef`.
        let (ascent, descent, leading) = unsafe {
            (
                CTFontGetAscent(ct_font.as_ptr()),
                CTFontGetDescent(ct_font.as_ptr()),
                CTFontGetLeading(ct_font.as_ptr()),
            )
        };
        let mut advance = font_size * 0.62;
        for sample_ch in ['M', '0', 'W'] {
            let utf16 = [sample_ch as u16];
            let mut glyph = [0u16];
            // SAFETY: Valid `CTFontRef` and 1-element UTF-16/glyph buffers.
            let ok = unsafe {
                CTFontGetGlyphsForCharacters(
                    ct_font.as_ptr(),
                    utf16.as_ptr(),
                    glyph.as_mut_ptr(),
                    1,
                )
            };
            if ok && glyph[0] != 0 {
                // SAFETY: Valid `CTFontRef` and 1-element glyph buffer.
                let adv = unsafe {
                    CTFontGetAdvancesForGlyphs(
                        ct_font.as_ptr(),
                        K_CT_FONT_ORIENTATION_HORIZONTAL,
                        glyph.as_ptr(),
                        null_mut(),
                        1,
                    )
                };
                if adv.is_finite() && adv > 0.0 {
                    advance = adv;
                    break;
                }
            }
        }
        let cell_width = (advance * scale).round().max(1.0) / scale;
        let raw_line_h = (ascent + descent + leading.max(0.0))
            .ceil()
            .max((font_size * 1.25).ceil());
        let line_height = (raw_line_h * scale).round().max(1.0) / scale;
        Ok(TerminalCellMetrics {
            font_size,
            cell_width,
            line_height,
            scale,
        })
    }

    fn build_gamma_lut(fg: ColorRgba) -> [[u8; 4]; 256] {
        let mut lut = [[0u8; 4]; 256];
        let fg_a = f32::from(fg.a) / 255.0;
        let fg_r = f32::from(fg.r);
        let fg_g = f32::from(fg.g);
        let fg_b = f32::from(fg.b);
        for (mask_u8, slot) in lut.iter_mut().enumerate().skip(1) {
            let corrected = gamma_correct_text_mask((mask_u8 as f32) / 255.0, fg);
            let a = fg_a * corrected;
            if a <= 0.0001 {
                continue;
            }
            let a_u8 = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            let r_u8 = (fg_r * a).round().clamp(0.0, 255.0) as u8;
            let g_u8 = (fg_g * a).round().clamp(0.0, 255.0) as u8;
            let b_u8 = (fg_b * a).round().clamp(0.0, 255.0) as u8;
            *slot = [r_u8, g_u8, b_u8, a_u8];
        }
        lut
    }

    struct BlitGlyphParams<'a> {
        dst_origin_x: i64,
        dst_origin_y: i64,
        clip: (i64, i64, i64, i64),
        fg: ColorRgba,
        gamma_lut: &'a [[u8; 4]; 256],
    }

    fn blit_cached_run(
        rgba: &mut [u8],
        dst_stride: usize,
        opaque_dst: bool,
        run: &CachedTextRun,
        params: BlitGlyphParams<'_>,
        row_scratch: &mut Vec<u8>,
    ) {
        if run.width == 0 || run.height == 0 {
            return;
        }
        let BlitGlyphParams {
            dst_origin_x,
            dst_origin_y,
            clip: (clip_x0, clip_y0, clip_x1, clip_y1),
            fg,
            gamma_lut,
        } = params;
        let x_start = dst_origin_x.max(clip_x0);
        let x_end = (dst_origin_x + i64::from(run.width)).min(clip_x1);
        let y_start = dst_origin_y.max(clip_y0);
        let y_end = (dst_origin_y + i64::from(run.height)).min(clip_y1);
        if x_end <= x_start || y_end <= y_start {
            return;
        }
        let sx_start = (x_start - dst_origin_x) as usize;
        let count = (x_end - x_start) as usize;
        let dst_x_off = (x_start as usize) * 4;
        let row_bytes = count * 4;
        row_scratch.resize(row_bytes, 0);

        match &run.pixels {
            CachedGlyphPixels::AlphaMask(alpha) => {
                let src_stride = run.width as usize;
                for dy in y_start..y_end {
                    let sy = (dy - dst_origin_y) as usize;
                    let src_alpha = &alpha[sy * src_stride + sx_start..][..count];
                    for (px_out, &mask) in row_scratch.as_chunks_mut::<4>().0.iter_mut().zip(src_alpha) {
                        *px_out = gamma_lut[usize::from(mask)];
                    }
                    let dst_row = &mut rgba[(dy as usize) * dst_stride + dst_x_off..][..row_bytes];
                    blend_premul_span(dst_row, &row_scratch[..row_bytes], opaque_dst);
                }
            }
            CachedGlyphPixels::ColorRgba8(src_rgba) => {
                let src_stride = (run.width as usize) * 4;
                let src_x_off = sx_start * 4;
                if fg.a == 255 {
                    for dy in y_start..y_end {
                        let sy = (dy - dst_origin_y) as usize;
                        let src_row = &src_rgba[sy * src_stride + src_x_off..][..row_bytes];
                        let dst_row =
                            &mut rgba[(dy as usize) * dst_stride + dst_x_off..][..row_bytes];
                        blend_premul_span(dst_row, src_row, opaque_dst);
                    }
                } else {
                    let fa = u32::from(fg.a);
                    for dy in y_start..y_end {
                        let sy = (dy - dst_origin_y) as usize;
                        let src_row = &src_rgba[sy * src_stride + src_x_off..][..row_bytes];
                        for (dst_c, &src_c) in row_scratch[..row_bytes].iter_mut().zip(src_row) {
                            *dst_c = div255_round(u32::from(src_c) * fa) as u8;
                        }
                        let dst_row =
                            &mut rgba[(dy as usize) * dst_stride + dst_x_off..][..row_bytes];
                        blend_premul_span(dst_row, &row_scratch[..row_bytes], opaque_dst);
                    }
                }
            }
        }
    }

    #[derive(Debug)]
    pub(crate) struct CoreTextCache {
        /// Two-level font cache keyed by normalized family -> `(bold, italic, phys_size_tenths)`.
        fonts: HashMap<String, HashMap<(bool, bool, u32), CfRef>>,
        font_entries: usize,
        pua_fonts: HashMap<(usize, u32, u32), CfRef>,
        /// Two-level map enables zero-allocation `&str` lookups on cache hits.
        runs: HashMap<TextStyleKey, HashMap<String, CachedTextRun>>,
        /// Bounded cache of primary-font ASCII `CTLine` shaping results to eliminate per-frame FFI on warm lines.
        shape_cache: HashMap<TextStyleKey, HashMap<String, Vec<CachedPrimaryShapedGlyph>>>,
        shape_cache_entries: usize,
        run_entries: usize,
        run_bytes: usize,
        tick: u64,
        row_scratch: Vec<u8>,
        last_gamma_lut: Option<(ColorRgba, [[u8; 4]; 256])>,
    }

    impl CoreTextCache {
        pub(crate) fn new() -> Result<Self, RenderError> {
            let _ = global_font_assets()?;
            Ok(Self {
                fonts: HashMap::new(),
                font_entries: 0,
                pua_fonts: HashMap::new(),
                runs: HashMap::new(),
                shape_cache: HashMap::new(),
                shape_cache_entries: 0,
                run_entries: 0,
                run_bytes: 0,
                tick: 0,
                row_scratch: Vec::new(),
                last_gamma_lut: None,
            })
        }

        fn gamma_lut_for(&mut self, fg: ColorRgba) -> [[u8; 4]; 256] {
            if let Some((cached_fg, lut)) = self.last_gamma_lut {
                if cached_fg == fg {
                    return lut;
                }
            }
            let lut = build_gamma_lut(fg);
            self.last_gamma_lut = Some((fg, lut));
            lut
        }

        /// Returns primary `0xProto` `(ascent, descent)` in physical pixels for a font style.
        pub(crate) fn font_metrics(
            &mut self,
            bold: bool,
            italic: bool,
            phys_size_tenths: u32,
        ) -> Result<(f64, f64), RenderError> {
            self.font_metrics_for_family(
                DEFAULT_TERMINAL_FONT_FAMILY,
                bold,
                italic,
                phys_size_tenths,
            )
        }

        /// Returns resolved `(ascent, descent)` in physical pixels for `(family, bold, italic, size)`.
        pub(crate) fn font_metrics_for_family(
            &mut self,
            family: &str,
            bold: bool,
            italic: bool,
            phys_size_tenths: u32,
        ) -> Result<(f64, f64), RenderError> {
            let ct_font = self.ct_font_for_family(family, bold, italic, phys_size_tenths)?;
            // SAFETY: `ct_font` is a valid retained `CTFontRef`.
            Ok(unsafe { (CTFontGetAscent(ct_font), CTFontGetDescent(ct_font)) })
        }

        /// Shapes all cell-grid spans of `item` via CoreText `CTLine`/`CTRun` (for text/ligatures)
        /// and pixel-snapped procedural 2D sprites (for box-drawing/block/Powerline/Braille/sextants),
        /// preserving exact VT-authoritative `CellGridSpan` columns. Shared identically by Metal and CPU.
        pub(crate) fn shape_cell_grid_item(
            &mut self,
            family: &str,
            phys_size_tenths: u32,
            cell_box: (f64, f64, f64, f64),
            item: &SceneText,
        ) -> Result<(Vec<ShapedCellGlyph>, usize), RenderError> {
            let bold = item.bold;
            let (italic, disable_ligatures) = item
                .cell_grid_style()
                .map_or((false, false), |s| (s.italic, s.disable_ligatures));
            let (rx, ry, rh, cell_advance_px) = cell_box;
            let cell_y0 = ry.round() as i64;
            let cell_y1 = (ry + rh).round() as i64;
            let cell_h = cell_y1
                .saturating_sub(cell_y0)
                .clamp(1, i64::from(u32::MAX)) as u32;

            let mut raw_spans: Vec<(usize, u16, &str)> = Vec::new();
            let mut total_cols = 0usize;
            if let Some(spans) = item.iter_cell_grid_spans() {
                for (span, grapheme) in spans {
                    let col = usize::from(span.col);
                    total_cols = total_cols.max(col.saturating_add(usize::from(span.width)));
                    raw_spans.push((col, span.width, grapheme));
                }
            } else {
                for cluster in iter_cell_grid_clusters(&item.text) {
                    total_cols =
                        total_cols.max(cluster.col.saturating_add(usize::from(cluster.width)));
                    raw_spans.push((cluster.col, cluster.width, cluster.grapheme));
                }
            }

            let mut out = Vec::with_capacity(raw_spans.len());
            let mut idx = 0usize;
            while idx < raw_spans.len() {
                let (col, width, grapheme) = raw_spans[idx];
                if grapheme.is_empty() || grapheme == " " {
                    idx += 1;
                    continue;
                }
                if let Some(ch) = single_procedural_char(grapheme) {
                    let cell_x0 = (rx + (col as f64) * cell_advance_px).round() as i64;
                    let cell_x1 = (rx
                        + ((col + usize::from(width.max(1))) as f64) * cell_advance_px)
                        .round() as i64;
                    let cell_w = cell_x1
                        .saturating_sub(cell_x0)
                        .clamp(1, i64::from(u32::MAX)) as u32;
                    out.push(ShapedCellGlyph {
                        col,
                        span_width: width,
                        x_offset_px: 0.0,
                        y_offset_px: 0.0,
                        cell_anchored: true,
                        cache_key: format!("\x02p{:x}_{cell_w}_{cell_h}", ch as u32),
                        source: ShapedGlyphSource::ProceduralSprite { ch, cell_w, cell_h },
                    });
                    idx += 1;
                    continue;
                }
                if disable_ligatures {
                    out.push(ShapedCellGlyph {
                        col,
                        span_width: width,
                        x_offset_px: 0.0,
                        y_offset_px: 0.0,
                        cell_anchored: false,
                        cache_key: grapheme.to_owned(),
                        source: ShapedGlyphSource::Cluster(grapheme.to_owned()),
                    });
                    idx += 1;
                    continue;
                }

                // Collect maximal contiguous non-space, non-procedural column segment.
                let seg_start = idx;
                let mut prev_end_col = col.saturating_add(usize::from(width));
                idx += 1;
                while idx < raw_spans.len() {
                    let (ncol, nwidth, ng) = raw_spans[idx];
                    if ng.is_empty()
                        || ng == " "
                        || ncol != prev_end_col
                        || single_procedural_char(ng).is_some()
                    {
                        break;
                    }
                    prev_end_col = ncol.saturating_add(usize::from(nwidth));
                    idx += 1;
                }
                let seg = &raw_spans[seg_start..idx];
                if seg.len() == 1 {
                    out.push(ShapedCellGlyph {
                        col,
                        span_width: width,
                        x_offset_px: 0.0,
                        y_offset_px: 0.0,
                        cell_anchored: false,
                        cache_key: grapheme.to_owned(),
                        source: ShapedGlyphSource::Cluster(grapheme.to_owned()),
                    });
                    continue;
                }

                self.shape_contiguous_segment(
                    family,
                    bold,
                    italic,
                    phys_size_tenths,
                    seg,
                    &mut out,
                )?;
            }
            Ok((out, total_cols))
        }

        fn shape_contiguous_segment(
            &mut self,
            family: &str,
            bold: bool,
            italic: bool,
            phys_size_tenths: u32,
            seg: &[(usize, u16, &str)],
            out: &mut Vec<ShapedCellGlyph>,
        ) -> Result<(), RenderError> {
            let base_col = seg[0].0;
            let all_unit_width = seg.iter().all(|&(_, w, _)| w == 1);
            let mut seg_text = String::with_capacity(seg.len() * 2);
            for &(_, _, grapheme) in seg {
                seg_text.push_str(grapheme);
            }

            let style_key = TextStyleKey {
                family_hash: font_family_style_hash(family),
                phys_size_tenths,
                bold,
                italic,
            };
            let is_ascii_unit = all_unit_width && seg_text.is_ascii();
            if is_ascii_unit {
                if let Some(cached) = self
                    .shape_cache
                    .get(&style_key)
                    .and_then(|bucket| bucket.get(seg_text.as_str()))
                {
                    for entry in cached {
                        out.push(ShapedCellGlyph {
                            col: base_col.saturating_add(entry.col_delta),
                            span_width: 1,
                            x_offset_px: entry.x_offset_px,
                            y_offset_px: entry.y_offset_px,
                            cell_anchored: false,
                            cache_key: entry.cache_key.clone(),
                            source: ShapedGlyphSource::PrimaryGlyph {
                                glyph_id: entry.glyph_id,
                                is_color: entry.is_color,
                            },
                        });
                    }
                    return Ok(());
                }
            }

            // Maps each span's starting UTF-16 code-unit index -> `(col, width, grapheme)`.
            let mut utf16_map: Vec<(isize, usize, u16, &str)> = Vec::with_capacity(seg.len());
            let mut utf16_cursor = 0isize;
            for &(col, width, grapheme) in seg {
                utf16_map.push((utf16_cursor, col, width, grapheme));
                utf16_cursor += grapheme.encode_utf16().count() as isize;
            }

            let assets = global_font_assets()?;
            let primary_font = self.ct_font_for_family(family, bold, italic, phys_size_tenths)?;

            let white = [1.0f64, 1.0, 1.0, 1.0];
            // SAFETY: `assets.rgb_space` is valid DeviceRGB and `white` has 4 `CGFloat`s.
            let color_ptr = unsafe { CGColorCreate(assets.rgb_space.as_ptr(), white.as_ptr()) };
            let cg_color = CfRef::from_raw(color_ptr, "CGColorCreate(shape)")?;
            let line = build_ct_line(primary_font, cg_color.as_ptr(), &seg_text)?;

            // SAFETY: `line` is a valid `CTLineRef`; returned `CFArrayRef` is borrowed.
            let runs_arr = unsafe { CTLineGetGlyphRuns(line.as_ptr()) };
            if runs_arr.is_null() {
                for &(col, width, grapheme) in seg {
                    out.push(ShapedCellGlyph {
                        col,
                        span_width: width,
                        x_offset_px: 0.0,
                        y_offset_px: 0.0,
                        cell_anchored: false,
                        cache_key: grapheme.to_owned(),
                        source: ShapedGlyphSource::Cluster(grapheme.to_owned()),
                    });
                }
                return Ok(());
            }

            // SAFETY: `runs_arr` is a valid non-null `CFArrayRef`.
            let run_count = unsafe { CFArrayGetCount(runs_arr) }.max(0);
            let mut glyphs_buf: Vec<u16> = Vec::new();
            let mut pos_buf: Vec<CGPoint> = Vec::new();
            let mut idx_buf: Vec<isize> = Vec::new();
            let mut key_buf = String::with_capacity(32);
            let mut cacheable = is_ascii_unit && seg_text.len() <= 256;
            let mut cached_entries: Vec<CachedPrimaryShapedGlyph> = if cacheable {
                Vec::with_capacity(seg.len())
            } else {
                Vec::new()
            };
            let seg_out_start = out.len();
            let mut col_origin: Vec<Option<CGPoint>> = vec![None; seg.len()];
            let mut col_fallback: Vec<bool> = vec![false; seg.len()];

            for r_idx in 0..run_count {
                // SAFETY: `r_idx` is strictly within `0..run_count`.
                let run = unsafe { CFArrayGetValueAtIndex(runs_arr, r_idx) };
                if run.is_null() {
                    continue;
                }
                // SAFETY: `run` is a valid `CTRunRef`.
                let g_count = unsafe { CTRunGetGlyphCount(run) }.max(0) as usize;
                if g_count == 0 {
                    continue;
                }
                // SAFETY: `run` is a valid `CTRunRef`; attributes dictionary is borrowed.
                let attrs = unsafe { CTRunGetAttributes(run) };
                let run_font = if attrs.is_null() {
                    primary_font
                } else {
                    // SAFETY: `kCTFontAttributeName` is a valid CFStringRef key.
                    let ptr = unsafe { CFDictionaryGetValue(attrs, kCTFontAttributeName) };
                    if ptr.is_null() { primary_font } else { ptr }
                };
                // SAFETY: `run_font` is a valid `CTFontRef`.
                let traits = unsafe { CTFontGetSymbolicTraits(run_font) };
                let is_color = (traits & K_CT_FONT_TRAIT_COLOR_GLYPHS) != 0;
                let is_primary_run = run_font == primary_font;
                let run_is_last_resort = !is_primary_run && is_last_resort_font(run_font);
                if !is_primary_run {
                    cacheable = false;
                }
                let font_hash = if is_primary_run {
                    0u64
                } else {
                    let h = font_postscript_hash(run_font);
                    if h == 0 {
                        (run_font as usize as u64) | 1
                    } else {
                        h
                    }
                };

                glyphs_buf.resize(g_count, 0);
                pos_buf.resize(g_count, CGPoint::default());
                idx_buf.resize(g_count, 0);
                let range = CFRange {
                    location: 0,
                    length: g_count as isize,
                };
                // SAFETY: Buffers have exact length `g_count` matching `range`.
                unsafe {
                    CTRunGetGlyphs(run, range, glyphs_buf.as_mut_ptr());
                    CTRunGetPositions(run, range, pos_buf.as_mut_ptr());
                    CTRunGetStringIndices(run, range, idx_buf.as_mut_ptr());
                }

                for k in 0..g_count {
                    let glyph_id = glyphs_buf[k];
                    let str_idx = idx_buf[k];
                    let map_pos = utf16_map
                        .partition_point(|&(start, _, _, _)| start <= str_idx)
                        .saturating_sub(1);
                    let Some(&(_, col, span_width, grapheme)) = utf16_map.get(map_pos) else {
                        continue;
                    };

                    if col_fallback[map_pos] {
                        continue;
                    }
                    if glyph_id == 0 || run_is_last_resort {
                        cacheable = false;
                        col_fallback[map_pos] = true;
                        // Drop any partial glyphs emitted in an earlier CTRun for this column
                        // before falling back to the full single-cluster path (PUA + geometric).
                        let mut write_idx = seg_out_start;
                        for read_idx in seg_out_start..out.len() {
                            if out[read_idx].col != col {
                                if write_idx != read_idx {
                                    out.swap(write_idx, read_idx);
                                }
                                write_idx += 1;
                            }
                        }
                        out.truncate(write_idx);
                        out.push(ShapedCellGlyph {
                            col,
                            span_width,
                            x_offset_px: 0.0,
                            y_offset_px: 0.0,
                            cell_anchored: false,
                            cache_key: grapheme.to_owned(),
                            source: ShapedGlyphSource::Cluster(grapheme.to_owned()),
                        });
                        continue;
                    }

                    let pos = pos_buf[k];
                    let (x_offset_px, y_offset_px) = if let Some(origin) = col_origin[map_pos] {
                        (pos.x - origin.x, pos.y - origin.y)
                    } else {
                        col_origin[map_pos] = Some(pos);
                        (0.0, 0.0)
                    };

                    key_buf.clear();
                    let _ = write!(key_buf, "\x01g{font_hash:x}_{glyph_id:x}");
                    let source = if is_primary_run {
                        if cacheable {
                            cached_entries.push(CachedPrimaryShapedGlyph {
                                col_delta: col.saturating_sub(base_col),
                                x_offset_px,
                                y_offset_px,
                                cache_key: key_buf.clone(),
                                glyph_id,
                                is_color,
                            });
                        }
                        ShapedGlyphSource::PrimaryGlyph { glyph_id, is_color }
                    } else {
                        let retained_font = CfRef::retain_raw(run_font, "CTRunFont")?;
                        ShapedGlyphSource::Glyph {
                            font: retained_font,
                            glyph_id,
                            is_color,
                        }
                    };
                    out.push(ShapedCellGlyph {
                        col,
                        span_width,
                        x_offset_px,
                        y_offset_px,
                        cell_anchored: false,
                        cache_key: key_buf.clone(),
                        source,
                    });
                }
            }

            if cacheable && !cached_entries.is_empty() {
                // shortcut: clear-all cap at 4096 shaped ASCII runs, upgrade to LRU if multi-pane unique lines exceed 4096.
                if self.shape_cache_entries >= 4096 {
                    self.shape_cache.clear();
                    self.shape_cache_entries = 0;
                }
                self.shape_cache
                    .entry(style_key)
                    .or_default()
                    .insert(seg_text, cached_entries);
                self.shape_cache_entries = self.shape_cache_entries.saturating_add(1);
            }
            Ok(())
        }

        /// Rasterizes a tightly cropped glyph via CoreText without inserting into the CPU cache,
        /// preserving full premultiplied `BGRA8` pixels for color emoji (`sbix`/`COLR`).
        pub(crate) fn rasterize_glyph(
            &mut self,
            bold: bool,
            italic: bool,
            phys_size_tenths: u32,
            text: &str,
        ) -> Result<RasterizedGlyphRun, RenderError> {
            let style = TextStyleKey {
                family_hash: 0,
                phys_size_tenths,
                bold,
                italic,
            };
            let run = self.rasterize_text_run(DEFAULT_TERMINAL_FONT_FAMILY, style, text)?;
            Ok(cached_run_to_gpu_glyph(run))
        }

        /// Rasterizes a shaped cell-grid glyph source (`CTFontDrawGlyphs` or cluster fallback)
        /// into a GPU-uploadable `RasterizedGlyphRun`.
        pub(crate) fn rasterize_shaped_glyph(
            &mut self,
            family: &str,
            bold: bool,
            italic: bool,
            phys_size_tenths: u32,
            source: &ShapedGlyphSource,
        ) -> Result<RasterizedGlyphRun, RenderError> {
            let style = TextStyleKey {
                family_hash: font_family_style_hash(family),
                phys_size_tenths,
                bold,
                italic,
            };
            let run = self.rasterize_shaped_source(family, style, source)?;
            Ok(cached_run_to_gpu_glyph(run))
        }

        pub(super) fn stats(&self) -> (usize, usize) {
            (self.run_entries, self.run_bytes)
        }

        fn pua_ct_font(
            &mut self,
            family_idx: usize,
            phys_size_tenths: u32,
            primary_line_h: f64,
        ) -> Result<Option<*const c_void>, RenderError> {
            let line_h_tenths = (primary_line_h.max(0.0) * 10.0).round() as u32;
            let key = (family_idx, phys_size_tenths, line_h_tenths);
            if let Some(existing) = self.pua_fonts.get(&key) {
                return Ok(Some(existing.as_ptr()));
            }
            let assets = global_font_assets()?;
            let Some(family) = assets.pua_families.get(family_idx) else {
                return Ok(None);
            };
            let cf_name = create_cf_string(family)?;
            let keys = unsafe { [kCTFontFamilyNameAttribute] };
            let values = [cf_name.as_ptr()];
            // SAFETY: Single-entry CFDictionary mapping `kCTFontFamilyNameAttribute` to `cf_name`.
            let attrs_ptr = unsafe {
                CFDictionaryCreate(
                    null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    1,
                    (&raw const kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
                    (&raw const kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
                )
            };
            let Ok(attrs) = CfRef::from_raw(attrs_ptr, "CFDictionaryCreate(pua_family)") else {
                return Ok(None);
            };
            // SAFETY: `attrs` is a valid CFDictionaryRef of font descriptor attributes.
            let desc_ptr = unsafe { CTFontDescriptorCreateWithAttributes(attrs.as_ptr()) };
            let Ok(desc) = CfRef::from_raw(desc_ptr, "CTFontDescriptorCreateWithAttributes") else {
                return Ok(None);
            };
            let phys_size = f64::from(phys_size_tenths) / 10.0;
            // SAFETY: `desc` is a valid CTFontDescriptorRef and `phys_size` is positive.
            let probe_ptr =
                unsafe { CTFontCreateWithFontDescriptor(desc.as_ptr(), phys_size, null()) };
            let Ok(probe_ref) = CfRef::from_raw(probe_ptr, "CTFontCreateWithFontDescriptor") else {
                return Ok(None);
            };
            // Nerd Font aspect scaling: shrink oversized PUA symbol fonts to fit primary cell height.
            // SAFETY: `probe_ref` is a valid `CTFontRef`.
            let pua_h =
                unsafe { CTFontGetAscent(probe_ref.as_ptr()) + CTFontGetDescent(probe_ref.as_ptr()) };
            let ct_ref = if primary_line_h > 1.0 && pua_h > primary_line_h * 1.15 {
                let scaled_size = (phys_size * (primary_line_h / pua_h)).max(4.0);
                // SAFETY: Valid descriptor and positive scaled font size.
                let scaled_ptr =
                    unsafe { CTFontCreateWithFontDescriptor(desc.as_ptr(), scaled_size, null()) };
                CfRef::from_raw(scaled_ptr, "CTFontCreateWithFontDescriptor(pua_scaled)")
                    .unwrap_or(probe_ref)
            } else {
                probe_ref
            };
            let raw = ct_ref.as_ptr();
            if self.pua_fonts.len() >= 64 {
                self.pua_fonts.clear();
            }
            self.pua_fonts.insert(key, ct_ref);
            Ok(Some(raw))
        }

        fn ct_font_for_family(
            &mut self,
            family: &str,
            bold: bool,
            italic: bool,
            phys_size_tenths: u32,
        ) -> Result<*const c_void, RenderError> {
            let inner_key = (bold, italic, phys_size_tenths);
            if let Some(existing) = self.fonts.get(family).and_then(|m| m.get(&inner_key)) {
                return Ok(existing.as_ptr());
            }
            let norm = normalize_terminal_font_family(family);
            if let Some(existing) = self.fonts.get(&norm).and_then(|m| m.get(&inner_key)) {
                return Ok(existing.as_ptr());
            }
            let phys_size = f64::from(phys_size_tenths) / 10.0;
            let ct_ref = resolve_ct_font_uncached(&norm, bold, italic, phys_size)?;
            let raw = ct_ref.as_ptr();
            if self.font_entries >= 256 {
                self.fonts.clear();
                self.font_entries = 0;
            }
            self.fonts.entry(norm).or_default().insert(inner_key, ct_ref);
            self.font_entries = self.font_entries.saturating_add(1);
            Ok(raw)
        }

        fn rasterize_shaped_source(
            &mut self,
            family: &str,
            style: TextStyleKey,
            source: &ShapedGlyphSource,
        ) -> Result<CachedTextRun, RenderError> {
            match source {
                ShapedGlyphSource::Cluster(text) => self.rasterize_text_run(family, style, text),
                ShapedGlyphSource::PrimaryGlyph { glyph_id, is_color } => {
                    let primary = self.ct_font_for_family(
                        family,
                        style.bold,
                        style.italic,
                        style.phys_size_tenths,
                    )?;
                    self.rasterize_single_glyph_id(primary, *glyph_id, *is_color)
                }
                ShapedGlyphSource::Glyph {
                    font,
                    glyph_id,
                    is_color,
                } => self.rasterize_single_glyph_id(font.as_ptr(), *glyph_id, *is_color),
                ShapedGlyphSource::ProceduralSprite { ch, cell_w, cell_h } => {
                    Ok(rasterize_procedural_sprite_run(*ch, *cell_w, *cell_h))
                }
            }
        }

        fn rasterize_single_glyph_id(
            &mut self,
            ct_font: *const c_void,
            glyph_id: u16,
            is_color: bool,
        ) -> Result<CachedTextRun, RenderError> {
            let assets = global_font_assets()?;
            let mut bbox = CGRect::default();
            // SAFETY: Valid `CTFontRef` and 1-element glyph/rect buffers.
            unsafe {
                CTFontGetBoundingRectsForGlyphs(
                    ct_font,
                    K_CT_FONT_ORIENTATION_HORIZONTAL,
                    &glyph_id,
                    &raw mut bbox,
                    1,
                );
            }
            // SAFETY: Valid `CTFontRef` and 1-element glyph buffer.
            let advance = unsafe {
                CTFontGetAdvancesForGlyphs(
                    ct_font,
                    K_CT_FONT_ORIENTATION_HORIZONTAL,
                    &glyph_id,
                    null_mut(),
                    1,
                )
            };
            let safe_advance = if advance.is_finite() {
                advance.max(0.0)
            } else {
                0.0
            };
            if !bbox.origin.x.is_finite()
                || !bbox.origin.y.is_finite()
                || !bbox.size.width.is_finite()
                || !bbox.size.height.is_finite()
                || bbox.size.width <= 0.0
                || bbox.size.height <= 0.0
            {
                return Ok(CachedTextRun {
                    width: 0,
                    height: 0,
                    pad_x: 0,
                    baseline_from_top: 0,
                    line_width: safe_advance,
                    pixels: CachedGlyphPixels::AlphaMask(Vec::new()),
                    last_used: 0,
                });
            }

            let min_bound = f64::from(i32::MIN / 4);
            let max_bound = f64::from(i32::MAX / 4);
            let left_px = bbox.origin.x.floor().clamp(min_bound, max_bound) as i32;
            let right_px = (bbox.origin.x + bbox.size.width)
                .ceil()
                .clamp(min_bound, max_bound) as i32;
            let bottom_px = bbox.origin.y.floor().clamp(min_bound, max_bound) as i32;
            let top_px = (bbox.origin.y + bbox.size.height)
                .ceil()
                .clamp(min_bound, max_bound) as i32;

            let bmp_w = right_px
                .saturating_sub(left_px)
                .saturating_add(GLYPH_PAD_PX * 2)
                .clamp(1, MAX_TEXT_BITMAP_WIDTH) as usize;
            let bmp_h = top_px
                .saturating_sub(bottom_px)
                .saturating_add(GLYPH_PAD_PX * 2)
                .clamp(1, MAX_TEXT_BITMAP_HEIGHT) as usize;
            let origin_x = GLYPH_PAD_PX.saturating_sub(left_px);
            let pad_minus_bottom = GLYPH_PAD_PX.saturating_sub(bottom_px);
            let cg_baseline_y = f64::from(pad_minus_bottom);
            let baseline_from_top = (bmp_h as i32).saturating_sub(pad_minus_bottom);

            let stride = bmp_w * 4;
            let mut rgba = vec![0u8; stride * bmp_h];
            // SAFETY: `rgba` is a valid mutable slice of `bmp_w * bmp_h * 4` bytes alive for `ctx`.
            let ctx_ptr = unsafe {
                CGBitmapContextCreate(
                    rgba.as_mut_ptr().cast::<c_void>(),
                    bmp_w,
                    bmp_h,
                    8,
                    stride,
                    assets.rgb_space.as_ptr(),
                    RGBA_PREMUL_BITMAP_INFO,
                )
            };
            let ctx =
                CfRef::from_raw(ctx_ptr.cast_const(), "CGBitmapContextCreate(shaped_glyph)")?;
            let draw_pt = CGPoint {
                x: f64::from(origin_x),
                y: cg_baseline_y,
            };
            // SAFETY: Valid CoreGraphics context, valid `CTFontRef`, and 1-element glyph/position slices.
            unsafe {
                CGContextSetRGBFillColor(ctx.as_mut_ptr(), 1.0, 1.0, 1.0, 1.0);
                CGContextSetTextMatrix(ctx.as_mut_ptr(), CGAffineTransform::IDENTITY);
                CTFontDrawGlyphs(ct_font, &glyph_id, &draw_pt, 1, ctx.as_mut_ptr());
            }

            Ok(crop_bitmap_to_cached_run(
                &rgba,
                bmp_w,
                bmp_h,
                origin_x,
                baseline_from_top,
                safe_advance,
                is_color,
            ))
        }

        fn rasterize_text_run(
            &mut self,
            family: &str,
            style: TextStyleKey,
            text: &str,
        ) -> Result<CachedTextRun, RenderError> {
            let assets = global_font_assets()?;
            let ct_font = self.ct_font_for_family(
                family,
                style.bold,
                style.italic,
                style.phys_size_tenths,
            )?;

            let components = [1.0f64, 1.0, 1.0, 1.0];
            // SAFETY: `assets.rgb_space` is DeviceRGB and `components` has 4 `CGFloat`s.
            let color_ptr =
                unsafe { CGColorCreate(assets.rgb_space.as_ptr(), components.as_ptr()) };
            let cg_color = CfRef::from_raw(color_ptr, "CGColorCreate")?;

            let mut line = build_ct_line(ct_font, cg_color.as_ptr(), text)?;
            let mut info = inspect_ct_line(line.as_ptr(), ct_font);

            // SAFETY: `ct_font` is a valid retained `CTFontRef`.
            let (ascent, descent) = unsafe { (CTFontGetAscent(ct_font), CTFontGetDescent(ct_font)) };
            let primary_line_h = ascent + descent;

            // If primary font + macOS default cascade produced `.notdef` (or `LastResort`)
            // for a PUA/Nerd Font code point, probe discovered installed Nerd Font / Powerline
            // families first; only fall back to a crisp geometric glyph mask when no installed
            // font covers the glyph.
            if info.all_notdef {
                if let Some(pua_ch) = text.chars().find(|&ch| is_pua_char(ch)) {
                    let mut resolved = false;
                    let family_count = assets.pua_families.len();
                    for idx in 0..family_count {
                        if let Some(pua_font) =
                            self.pua_ct_font(idx, style.phys_size_tenths, primary_line_h)?
                        {
                            if font_has_char_glyph(pua_font, pua_ch) {
                                line = build_ct_line(pua_font, cg_color.as_ptr(), text)?;
                                info = inspect_ct_line(line.as_ptr(), pua_font);
                                resolved = !info.all_notdef;
                                if resolved {
                                    break;
                                }
                            }
                        }
                    }
                    if !resolved {
                        return Ok(rasterize_pua_fallback_run(
                            pua_ch,
                            f64::from(style.phys_size_tenths) / 10.0,
                            ascent,
                            descent,
                        ));
                    }
                }
            }

            let mut line_asc = 0.0f64;
            let mut line_desc = 0.0f64;
            let mut line_lead = 0.0f64;
            // SAFETY: `line` is a valid `CTLineRef`.
            let line_width = unsafe {
                CTLineGetTypographicBounds(
                    line.as_ptr(),
                    &raw mut line_asc,
                    &raw mut line_desc,
                    &raw mut line_lead,
                )
            };

            let asc_px = ascent.max(line_asc).ceil().max(1.0) as i32;
            let desc_px = descent.max(line_desc).ceil().max(0.0) as i32;
            let extra_italic_pad = if style.italic {
                (f64::from(asc_px) * 0.25).ceil() as i32
            } else {
                0
            };
            let bmp_w = (line_width.ceil().max(1.0) as i32 + GLYPH_PAD_PX * 2 + extra_italic_pad)
                .clamp(1, MAX_TEXT_BITMAP_WIDTH) as usize;
            let bmp_h =
                (asc_px + desc_px + GLYPH_PAD_PX * 2).clamp(1, MAX_TEXT_BITMAP_HEIGHT) as usize;
            let baseline_from_top = GLYPH_PAD_PX + asc_px;

            let stride = bmp_w * 4;
            let mut rgba = vec![0u8; stride * bmp_h];
            // SAFETY: `rgba` is a valid mutable slice of `bmp_w * bmp_h * 4` bytes alive for `ctx`.
            let ctx_ptr = unsafe {
                CGBitmapContextCreate(
                    rgba.as_mut_ptr().cast::<c_void>(),
                    bmp_w,
                    bmp_h,
                    8,
                    stride,
                    assets.rgb_space.as_ptr(),
                    RGBA_PREMUL_BITMAP_INFO,
                )
            };
            let ctx = CfRef::from_raw(ctx_ptr.cast_const(), "CGBitmapContextCreate(text_run)")?;
            let cg_baseline_y = (bmp_h as f64) - f64::from(baseline_from_top);
            // SAFETY: `ctx` and `line` are valid CoreGraphics/CoreText references.
            unsafe {
                CGContextSetAlpha(ctx.as_mut_ptr(), 1.0);
                CGContextSetTextMatrix(ctx.as_mut_ptr(), CGAffineTransform::IDENTITY);
                CGContextSetTextPosition(ctx.as_mut_ptr(), f64::from(GLYPH_PAD_PX), cg_baseline_y);
                CTLineDraw(line.as_ptr(), ctx.as_mut_ptr());
            }

            Ok(crop_bitmap_to_cached_run(
                &rgba,
                bmp_w,
                bmp_h,
                GLYPH_PAD_PX,
                baseline_from_top,
                line_width,
                info.has_color_glyphs,
            ))
        }

        fn evict_lru_until(&mut self, incoming_bytes: usize) {
            while self.run_entries > 0
                && (self.run_entries >= MAX_TEXT_CACHE_ENTRIES
                    || self.run_bytes.saturating_add(incoming_bytes) > MAX_TEXT_CACHE_BYTES)
            {
                let mut oldest: Option<(TextStyleKey, String, u64)> = None;
                for (style_key, bucket) in &self.runs {
                    for (txt, run) in bucket {
                        if oldest.as_ref().is_none_or(|(_, _, ts)| run.last_used < *ts) {
                            oldest = Some((*style_key, txt.clone(), run.last_used));
                        }
                    }
                }
                let Some((evict_style, evict_text, _)) = oldest else {
                    break;
                };
                if let Some(bucket) = self.runs.get_mut(&evict_style) {
                    if let Some(removed) = bucket.remove(&evict_text) {
                        self.run_entries = self.run_entries.saturating_sub(1);
                        self.run_bytes = self.run_bytes.saturating_sub(removed.pixels.byte_len());
                    }
                    if bucket.is_empty() {
                        self.runs.remove(&evict_style);
                    }
                }
            }
        }

        fn ensure_cached_entry(
            &mut self,
            family: &str,
            style: TextStyleKey,
            key: &str,
            shaped_source: Option<&ShapedGlyphSource>,
        ) -> Result<(), RenderError> {
            self.tick = self.tick.wrapping_add(1);
            let tick = self.tick;
            if let Some(run) = self.runs.get_mut(&style).and_then(|b| b.get_mut(key)) {
                run.last_used = tick;
                return Ok(());
            }
            let mut run = match shaped_source {
                Some(source) => self.rasterize_shaped_source(family, style, source)?,
                None => self.rasterize_text_run(family, style, key)?,
            };
            run.last_used = tick;
            let bytes = run.pixels.byte_len();
            self.evict_lru_until(bytes);
            self.run_entries = self.run_entries.saturating_add(1);
            self.run_bytes = self.run_bytes.saturating_add(bytes);
            self.runs
                .entry(style)
                .or_default()
                .insert(key.to_owned(), run);
            Ok(())
        }

        pub(super) fn draw_texts_for_layer(
            &mut self,
            surface: &mut FrameSurface<'_>,
            scale: f64,
            terminal_font_family: Option<&str>,
            texts: &[SceneText],
            z_layer: u8,
        ) -> Result<(), RenderError> {
            let phys_w = surface.phys_w;
            let phys_h = surface.phys_h;
            let opaque_dst = surface.opaque_dst;
            let rgba = &mut *surface.buf;
            let pw_f = f64::from(phys_w);
            let ph_f = f64::from(phys_h);
            let dst_stride = (phys_w as usize) * 4;
            let term_family = normalize_terminal_font_family(
                terminal_font_family.unwrap_or(DEFAULT_TERMINAL_FONT_FAMILY),
            );
            let term_family_hash = font_family_style_hash(&term_family);

            for item in texts.iter().filter(|t| t.z_layer == z_layer) {
                if item.text.is_empty()
                    || !item.x.is_finite()
                    || !item.y.is_finite()
                    || !item.width.is_finite()
                    || !item.height.is_finite()
                    || !item.font_size.is_finite()
                    || item.width <= 0.0
                    || item.height <= 0.0
                    || item.font_size <= 0.0
                    || item.color.a == 0
                {
                    continue;
                }

                let rx = item.x * scale;
                let ry = item.y * scale;
                let rw = item.width * scale;
                let rh = item.height * scale;
                let phys_font_size = (item.font_size * scale).max(1.0);
                if !rx.is_finite()
                    || !ry.is_finite()
                    || !rw.is_finite()
                    || !rh.is_finite()
                    || !phys_font_size.is_finite()
                    || phys_font_size > MAX_PHYS_FONT_SIZE
                    || rx >= pw_f
                    || ry >= ph_f
                    || rx + rw <= 0.0
                    || ry + rh <= 0.0
                {
                    continue;
                }

                let phys_size_tenths = (phys_font_size * 10.0).round().max(10.0) as u32;
                let clip_x0 = (rx.floor() as i64).clamp(0, i64::from(phys_w));
                let clip_y0 = (ry.floor() as i64).clamp(0, i64::from(phys_h));
                let clip_x1 = ((rx + rw).ceil() as i64).clamp(0, i64::from(phys_w));
                let clip_y1 = ((ry + rh).ceil() as i64).clamp(0, i64::from(phys_h));
                if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
                    continue;
                }

                if let Some(grid_style) = item.cell_grid_style() {
                    let cell_advance_px = f64::from(grid_style.cell_advance()) * scale;
                    if !cell_advance_px.is_finite() || cell_advance_px <= 0.0 {
                        continue;
                    }
                    let fg = effective_cell_color(item.color, grid_style.dim);
                    if fg.a == 0 {
                        continue;
                    }
                    let (ascent, descent) = self.font_metrics_for_family(
                        &term_family,
                        item.bold,
                        grid_style.italic,
                        phys_size_tenths,
                    )?;
                    let line_h = ascent + descent;
                    let y_top_baseline = if rh > line_h {
                        ry + (rh - line_h) * 0.5 + ascent
                    } else {
                        ry + ascent
                    };
                    let style = TextStyleKey {
                        family_hash: term_family_hash,
                        phys_size_tenths,
                        bold: item.bold,
                        italic: grid_style.italic,
                    };
                    let gamma_lut = self.gamma_lut_for(fg);
                    let overhang = italic_overhang_px(grid_style.italic, phys_font_size);
                    let glyph_clip_x0 = (clip_x0 - 2).clamp(0, i64::from(phys_w));
                    let glyph_clip_x1 = (clip_x1 + overhang).clamp(0, i64::from(phys_w));
                    let glyph_clip = (glyph_clip_x0, clip_y0, glyph_clip_x1, clip_y1);
                    let clip_x0_f = glyph_clip_x0 as f64;
                    let clip_x1_f = glyph_clip_x1 as f64;

                    let (shaped, total_cols) = self.shape_cell_grid_item(
                        &term_family,
                        phys_size_tenths,
                        (rx, ry, rh, cell_advance_px),
                        item,
                    )?;
                    let sprite_clip = (clip_x0, clip_y0, clip_x1, clip_y1);

                    let mut scratch = std::mem::take(&mut self.row_scratch);
                    for g in &shaped {
                        let cell_x = rx + (g.col as f64) * cell_advance_px + g.x_offset_px;
                        let span_w = f64::from(g.span_width) * cell_advance_px;
                        if cell_x + span_w + phys_font_size * 2.0 < clip_x0_f
                            || cell_x - phys_font_size * 2.0 > clip_x1_f
                        {
                            continue;
                        }
                        self.ensure_cached_entry(
                            &term_family,
                            style,
                            g.cache_key.as_str(),
                            Some(&g.source),
                        )?;
                        if let Some(run) = self
                            .runs
                            .get(&style)
                            .and_then(|b| b.get(g.cache_key.as_str()))
                        {
                            let dst_origin_x = (cell_x.round() as i64) - i64::from(run.pad_x);
                            let y_anchor = if g.cell_anchored {
                                ry.round()
                            } else {
                                y_top_baseline - g.y_offset_px
                            };
                            let dst_origin_y =
                                (y_anchor.round() as i64) - i64::from(run.baseline_from_top);
                            blit_cached_run(
                                rgba,
                                dst_stride,
                                opaque_dst,
                                run,
                                BlitGlyphParams {
                                    dst_origin_x,
                                    dst_origin_y,
                                    clip: if g.cell_anchored {
                                        sprite_clip
                                    } else {
                                        glyph_clip
                                    },
                                    fg,
                                    gamma_lut: &gamma_lut,
                                },
                                &mut scratch,
                            );
                        }
                    }
                    self.row_scratch = scratch;

                    let deco = compute_cell_decorations(CellDecorationParams {
                        rx,
                        ry,
                        rw,
                        rh,
                        phys_w,
                        phys_h,
                        scale,
                        ascent,
                        descent,
                        total_cols,
                        cell_advance_px,
                        style: grid_style,
                    });
                    let ul_color = grid_style.effective_underline_color(fg);
                    if ul_color.a > 0 {
                        for stroke in deco.underline_rects {
                            fill_rect_solid(
                                rgba,
                                phys_w,
                                (
                                    stroke.x0 as i32,
                                    stroke.y0 as i32,
                                    stroke.x1 as i32,
                                    stroke.y1 as i32,
                                ),
                                ul_color,
                                opaque_dst,
                            );
                        }
                        if let Some(wave) = deco.undercurl {
                            draw_undercurl_cpu(rgba, dst_stride, wave, ul_color);
                        }
                    }
                    if let Some(strike) = deco.strikethrough {
                        fill_rect_solid(
                            rgba,
                            phys_w,
                            (
                                strike.x0 as i32,
                                strike.y0 as i32,
                                strike.x1 as i32,
                                strike.y1 as i32,
                            ),
                            fg,
                            opaque_dst,
                        );
                    }
                    continue;
                }

                // Non-CellGrid UI text (Left/Center/Right): locked to bundled `0xProto` and routed
                // per-grapheme identically to `MetalSceneRenderer` so Variant #16 chrome stays
                // pixel-locked between CPU and Metal.
                let style = TextStyleKey {
                    family_hash: 0,
                    phys_size_tenths,
                    bold: item.bold,
                    italic: false,
                };
                let (ascent, descent) = self.font_metrics(item.bold, false, phys_size_tenths)?;
                let line_h = ascent + descent;
                let y_top_baseline = if rh > line_h {
                    ry + (rh - line_h) * 0.5 + ascent
                } else {
                    ry + ascent
                };
                let clip_x0_f = clip_x0 as f64;
                let clip_x1_f = clip_x1 as f64;
                let gamma_lut = self.gamma_lut_for(item.color);
                let clip = (clip_x0, clip_y0, clip_x1, clip_y1);

                let mut ui_clusters: Vec<(&str, f64)> = Vec::new();
                let mut total_width = 0.0f64;
                for cluster in iter_cell_grid_clusters(&item.text) {
                    self.ensure_cached_entry(
                        DEFAULT_TERMINAL_FONT_FAMILY,
                        style,
                        cluster.grapheme,
                        None,
                    )?;
                    let line_w = self
                        .runs
                        .get(&style)
                        .and_then(|b| b.get(cluster.grapheme))
                        .map_or(0.0, |r| r.line_width);
                    total_width += line_w;
                    ui_clusters.push((cluster.grapheme, line_w));
                    if matches!(item.align, TextAlign::Left)
                        && rx + total_width - phys_font_size > clip_x1_f
                    {
                        break;
                    }
                }

                let mut pen_x = match item.align {
                    TextAlign::Left | TextAlign::CellGrid(_) => rx,
                    TextAlign::Center => rx + (rw - total_width) * 0.5,
                    TextAlign::Right => rx + rw - total_width,
                };
                let mut scratch = std::mem::take(&mut self.row_scratch);
                for (grapheme, line_w) in ui_clusters {
                    if pen_x + line_w + phys_font_size >= clip_x0_f
                        && pen_x - phys_font_size <= clip_x1_f
                    {
                        self.ensure_cached_entry(
                            DEFAULT_TERMINAL_FONT_FAMILY,
                            style,
                            grapheme,
                            None,
                        )?;
                        if let Some(run) = self.runs.get(&style).and_then(|b| b.get(grapheme)) {
                            let dst_origin_x = (pen_x.round() as i64) - i64::from(run.pad_x);
                            let dst_origin_y = (y_top_baseline.round() as i64)
                                - i64::from(run.baseline_from_top);
                            blit_cached_run(
                                rgba,
                                dst_stride,
                                opaque_dst,
                                run,
                                BlitGlyphParams {
                                    dst_origin_x,
                                    dst_origin_y,
                                    clip,
                                    fg: item.color,
                                    gamma_lut: &gamma_lut,
                                },
                                &mut scratch,
                            );
                        }
                    }
                    pen_x += line_w;
                }
                self.row_scratch = scratch;
            }

            Ok(())
        }
    }

    fn crop_bitmap_to_cached_run(
        rgba: &[u8],
        bmp_w: usize,
        bmp_h: usize,
        origin_x: i32,
        baseline_from_top: i32,
        line_width: f64,
        is_color: bool,
    ) -> CachedTextRun {
        let stride = bmp_w * 4;
        let mut min_x = bmp_w;
        let mut max_x = 0usize;
        let mut min_y = bmp_h;
        let mut max_y = 0usize;
        for y in 0..bmp_h {
            let row = &rgba[y * stride..(y + 1) * stride];
            let chunks = row.as_chunks::<4>().0;
            let mut row_has_px = false;
            for (x, px) in chunks.iter().enumerate() {
                if px[3] != 0 {
                    if x < min_x {
                        min_x = x;
                    }
                    if x + 1 > max_x {
                        max_x = x + 1;
                    }
                    row_has_px = true;
                }
            }
            if row_has_px {
                if y < min_y {
                    min_y = y;
                }
                max_y = y + 1;
            }
        }

        if max_x <= min_x || max_y <= min_y {
            return CachedTextRun {
                width: 0,
                height: 0,
                pad_x: origin_x,
                baseline_from_top,
                line_width,
                pixels: if is_color {
                    CachedGlyphPixels::ColorRgba8(Vec::new())
                } else {
                    CachedGlyphPixels::AlphaMask(Vec::new())
                },
                last_used: 0,
            };
        }

        let crop_w = max_x - min_x;
        let crop_h = max_y - min_y;
        let pixels = if is_color {
            let crop_stride = crop_w * 4;
            let mut cropped = vec![0u8; crop_stride * crop_h];
            for dy in 0..crop_h {
                let src_start = (min_y + dy) * stride + min_x * 4;
                let dst_start = dy * crop_stride;
                cropped[dst_start..dst_start + crop_stride]
                    .copy_from_slice(&rgba[src_start..src_start + crop_stride]);
            }
            CachedGlyphPixels::ColorRgba8(cropped)
        } else {
            let mut alpha = vec![0u8; crop_w * crop_h];
            for dy in 0..crop_h {
                let src_row = &rgba[(min_y + dy) * stride + min_x * 4..][..crop_w * 4];
                let dst_row = &mut alpha[dy * crop_w..][..crop_w];
                for (dst_a, px) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
                    *dst_a = px[3];
                }
            }
            CachedGlyphPixels::AlphaMask(alpha)
        };

        CachedTextRun {
            width: crop_w as u32,
            height: crop_h as u32,
            pad_x: origin_x - (min_x as i32),
            baseline_from_top: baseline_from_top - (min_y as i32),
            line_width,
            pixels,
            last_used: 0,
        }
    }

    fn cached_run_to_gpu_glyph(run: CachedTextRun) -> RasterizedGlyphRun {
        let bitmap = match run.pixels {
            CachedGlyphPixels::AlphaMask(alpha) => GlyphBitmap::AlphaMask(alpha),
            CachedGlyphPixels::ColorRgba8(mut rgba) => {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
                GlyphBitmap::ColorBgra8(rgba)
            }
        };
        RasterizedGlyphRun {
            width: run.width,
            height: run.height,
            pad_x: run.pad_x,
            baseline_from_top: run.baseline_from_top,
            line_width: run.line_width,
            bitmap,
        }
    }

    fn create_cf_string(text: &str) -> Result<CfRef, RenderError> {
        let bytes = text.as_bytes();
        let str_len = isize::try_from(bytes.len()).map_err(|_| {
            RenderError::CommandExecution("text byte length exceeds CFIndex".into())
        })?;
        // SAFETY: `bytes` is valid UTF-8 of length `str_len`.
        let cf_str_ptr = unsafe {
            CFStringCreateWithBytes(
                null(),
                bytes.as_ptr(),
                str_len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        CfRef::from_raw(cf_str_ptr, "CFStringCreateWithBytes")
    }

    fn build_ct_line(
        ct_font: *const c_void,
        cg_color: *const c_void,
        text: &str,
    ) -> Result<CfRef, RenderError> {
        let keys = unsafe { [kCTFontAttributeName, kCTForegroundColorAttributeName] };
        let values = [ct_font, cg_color];
        // SAFETY: `keys` and `values` hold 2 valid CF objects and standard CFType callbacks.
        let attrs_ptr = unsafe {
            CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                values.as_ptr(),
                2,
                (&raw const kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
            )
        };
        let attrs = CfRef::from_raw(attrs_ptr, "CFDictionaryCreate")?;
        let cf_str = create_cf_string(text)?;
        // SAFETY: `cf_str` and `attrs` are valid CF objects.
        let attr_str_ptr =
            unsafe { CFAttributedStringCreate(null(), cf_str.as_ptr(), attrs.as_ptr()) };
        let attr_str = CfRef::from_raw(attr_str_ptr, "CFAttributedStringCreate")?;
        // SAFETY: `attr_str` is a valid CFAttributedStringRef.
        let line_ptr = unsafe { CTLineCreateWithAttributedString(attr_str.as_ptr()) };
        CfRef::from_raw(line_ptr, "CTLineCreateWithAttributedString")
    }

    #[derive(Clone, Copy)]
    struct LineGlyphInfo {
        has_color_glyphs: bool,
        all_notdef: bool,
    }

    fn is_last_resort_font(ct_font: *const c_void) -> bool {
        // SAFETY: `ct_font` is a valid `CTFontRef`; returns +1 `CFStringRef`.
        let ps_ptr = unsafe { CTFontCopyPostScriptName(ct_font) };
        let Ok(ps_name) = CfRef::from_raw(ps_ptr, "CTFontCopyPostScriptName") else {
            return false;
        };
        let mut buf = [0 as c_char; 128];
        // SAFETY: `ps_name` is a valid `CFStringRef`, `buf` is 128 bytes.
        let ok = unsafe {
            CFStringGetCString(
                ps_name.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return false;
        }
        // SAFETY: `CFStringGetCString` NUL-terminates `buf` on success.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .is_ok_and(|name| name.contains("LastResort"))
    }

    fn inspect_ct_line(line: *const c_void, primary_font: *const c_void) -> LineGlyphInfo {
        // SAFETY: `line` is a valid `CTLineRef`; returned `CFArrayRef` is borrowed.
        let runs_arr = unsafe { CTLineGetGlyphRuns(line) };
        if runs_arr.is_null() {
            return LineGlyphInfo {
                has_color_glyphs: false,
                all_notdef: false,
            };
        }
        // SAFETY: `runs_arr` is a valid non-null `CFArrayRef`.
        let run_count = unsafe { CFArrayGetCount(runs_arr) }.max(0);
        let mut has_color_glyphs = false;
        let mut total_glyphs = 0usize;
        let mut has_non_zero_glyph = false;
        let mut glyph_stack = [0u16; 32];

        for idx in 0..run_count {
            // SAFETY: `idx` is strictly within `0..run_count`.
            let run = unsafe { CFArrayGetValueAtIndex(runs_arr, idx) };
            if run.is_null() {
                continue;
            }
            // SAFETY: `run` is a valid `CTRunRef`.
            let g_count = unsafe { CTRunGetGlyphCount(run) }.max(0) as usize;
            if g_count == 0 {
                continue;
            }
            total_glyphs += g_count;

            let mut run_is_last_resort = false;
            // SAFETY: `run` is a valid `CTRunRef`; attributes dictionary is borrowed.
            let attrs = unsafe { CTRunGetAttributes(run) };
            if !attrs.is_null() {
                // SAFETY: `kCTFontAttributeName` is a valid CFStringRef key.
                let run_font = unsafe { CFDictionaryGetValue(attrs, kCTFontAttributeName) };
                if !run_font.is_null() {
                    // SAFETY: `run_font` is a valid `CTFontRef`.
                    let traits = unsafe { CTFontGetSymbolicTraits(run_font) };
                    if (traits & K_CT_FONT_TRAIT_COLOR_GLYPHS) != 0 {
                        has_color_glyphs = true;
                    }
                    if run_font != primary_font && is_last_resort_font(run_font) {
                        run_is_last_resort = true;
                    }
                }
            }

            if !has_non_zero_glyph && !run_is_last_resort {
                let range = CFRange {
                    location: 0,
                    length: g_count as isize,
                };
                if g_count <= glyph_stack.len() {
                    // SAFETY: `glyph_stack` has capacity >= `g_count`.
                    unsafe { CTRunGetGlyphs(run, range, glyph_stack.as_mut_ptr()) };
                    if glyph_stack[..g_count].iter().any(|&g| g != 0) {
                        has_non_zero_glyph = true;
                    }
                } else {
                    let mut heap = vec![0u16; g_count];
                    // SAFETY: `heap` has exact length `g_count`.
                    unsafe { CTRunGetGlyphs(run, range, heap.as_mut_ptr()) };
                    if heap.iter().any(|&g| g != 0) {
                        has_non_zero_glyph = true;
                    }
                }
            }
        }

        LineGlyphInfo {
            has_color_glyphs,
            all_notdef: total_glyphs > 0 && !has_non_zero_glyph,
        }
    }

    fn font_has_char_glyph(ct_font: *const c_void, ch: char) -> bool {
        let mut utf16 = [0u16; 2];
        let units = ch.encode_utf16(&mut utf16);
        let mut glyphs = [0u16; 2];
        // SAFETY: `ct_font` is valid, `units` and `glyphs` have length `units.len()`.
        let ok = unsafe {
            CTFontGetGlyphsForCharacters(
                ct_font,
                units.as_ptr(),
                glyphs.as_mut_ptr(),
                units.len() as isize,
            )
        };
        ok && glyphs[0] != 0
    }

    /// Crisp geometric fallback bitmap used ONLY when no installed system or Nerd Font covers
    /// a PUA/Powerline character (never substitutes ASCII letters and never emits `.notdef` tofu).
    fn rasterize_pua_fallback_run(
        ch: char,
        phys_font_size: f64,
        ascent: f64,
        descent: f64,
    ) -> CachedTextRun {
        let cell_w = (phys_font_size * 0.62).round().max(6.0) as usize;
        let asc_px = ascent.ceil().max(4.0) as usize;
        let desc_px = descent.ceil().max(1.0) as usize;
        let cell_h = (asc_px + desc_px).max(8);
        let mut alpha = vec![0u8; cell_w * cell_h];

        let mut put_px = |x: usize, y: usize| {
            if x < cell_w && y < cell_h {
                alpha[y * cell_w + x] = 255;
            }
        };

        let cp = ch as u32;
        let thickness = (phys_font_size / 13.0).round().max(1.0) as usize;
        match cp {
            // Right solid Powerline arrow / rounded cap (``, ``).
            0xE0B0 | 0xE0B4 => {
                for y in 0..cell_h {
                    let dist = (((y as f64) + 0.5) / (cell_h as f64) - 0.5).abs() * 2.0;
                    let w = ((cell_w as f64) * (1.0 - dist)).round().max(1.0) as usize;
                    for x in 0..w.min(cell_w) {
                        put_px(x, y);
                    }
                }
            }
            // Left solid Powerline arrow / rounded cap (``, ``).
            0xE0B2 | 0xE0B6 => {
                for y in 0..cell_h {
                    let dist = (((y as f64) + 0.5) / (cell_h as f64) - 0.5).abs() * 2.0;
                    let w = ((cell_w as f64) * (1.0 - dist)).round().max(1.0) as usize;
                    for x in cell_w.saturating_sub(w)..cell_w {
                        put_px(x, y);
                    }
                }
            }
            // Right thin Powerline chevron (``, ``).
            0xE0B1 | 0xE0B5 => {
                for y in 0..cell_h {
                    let dist = (((y as f64) + 0.5) / (cell_h as f64) - 0.5).abs() * 2.0;
                    let x0 = (((cell_w.saturating_sub(thickness)) as f64) * (1.0 - dist)).round()
                        as usize;
                    for dx in 0..thickness {
                        put_px(x0 + dx, y);
                    }
                }
            }
            // Left thin Powerline chevron (``, ``).
            0xE0B3 | 0xE0B7 => {
                for y in 0..cell_h {
                    let dist = (((y as f64) + 0.5) / (cell_h as f64) - 0.5).abs() * 2.0;
                    let x0 =
                        (((cell_w.saturating_sub(thickness)) as f64) * dist).round() as usize;
                    for dx in 0..thickness {
                        put_px(x0 + dx, y);
                    }
                }
            }
            // Any uncovered PUA symbol: crisp hollow indicator frame (never `.notdef` tofu).
            _ => {
                let ix = (cell_w / 6).max(1);
                let iy = (cell_h / 5).max(1);
                let x_end = cell_w.saturating_sub(ix).max(ix + thickness);
                let y_end = cell_h.saturating_sub(iy).max(iy + thickness);
                for y in iy..y_end.min(cell_h) {
                    for x in ix..x_end.min(cell_w) {
                        let on_edge = x < ix + thickness
                            || x + thickness >= x_end
                            || y < iy + thickness
                            || y + thickness >= y_end;
                        if on_edge {
                            put_px(x, y);
                        }
                    }
                }
            }
        }

        CachedTextRun {
            width: cell_w as u32,
            height: cell_h as u32,
            pad_x: 0,
            baseline_from_top: asc_px as i32,
            line_width: cell_w as f64,
            pixels: CachedGlyphPixels::AlphaMask(alpha),
            last_used: 0,
        }
    }

    fn draw_undercurl_cpu(
        rgba: &mut [u8],
        dst_stride: usize,
        wave: UndercurlGeometry,
        color: ColorRgba,
    ) {
        if color.a == 0 || wave.x1 <= wave.x0 || wave.y1 <= wave.y0 {
            return;
        }
        let base_a = f32::from(color.a);
        for y in wave.y0..wave.y1 {
            let py = (y as f32) + 0.5;
            let row_off = (y as usize) * dst_stride;
            for x in wave.x0..wave.x1 {
                let cov = eval_undercurl_coverage((x as f32) + 0.5, py, wave);
                if cov <= 0.0001 {
                    continue;
                }
                let eff_a = (base_a * cov).round().clamp(0.0, 255.0) as u8;
                if eff_a == 0 {
                    continue;
                }
                let off = row_off + (x as usize) * 4;
                if let Some(dst) = rgba.get_mut(off..off + 4) {
                    let mut px = [dst[0], dst[1], dst[2], dst[3]];
                    blend_pixel(&mut px, [color.r, color.g, color.b, eff_a]);
                    dst.copy_from_slice(&px);
                }
            }
        }
    }
}
