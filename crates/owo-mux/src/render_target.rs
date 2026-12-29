//! Render scene primitives, offscreen activation-policy guard, and slot-bridge seams for
//! `owo-mux` (`CHARTER.md` §9).
//!
//! Provides:
//! - [`MuxRenderTarget`]: render target seam implemented by [`crate::metal_renderer::MetalSceneRenderer`]
//!   and [`crate::raster::SceneRasterTarget`].
//! - [`MuxSlotBridge`] & [`BoringSlotBridge`]: display-only bridge seam for `SlotCanvas`
//!   integration without embedding Fun domain logic in base `owo-mux`.
//! - [`ensure_prohibited_activation_policy`]: macOS `NSApplicationActivationPolicyProhibited`
//!   guard for headless capture runs.

use std::error::Error;
use std::fmt;
use std::io;
use std::sync::Arc;

use owo_ctl::{CtlError, LayoutRect};

use crate::ChromeStyle;

/// Canonical Variant `#16` logical viewport width in points.
pub const DEFAULT_CAPTURE_WIDTH: u32 = 1_440;

/// Canonical Variant `#16` logical viewport height in points.
pub const DEFAULT_CAPTURE_HEIGHT: u32 = 900;

/// Canonical Retina display scale (`2x`).
pub const DEFAULT_CAPTURE_SCALE: f64 = 2.0;

/// Hard upper bound on physical texture width/height (matches `owo_ctl::CaptureResult`).
pub const MAX_TEXTURE_DIM: u32 = 16_384;

/// Hard upper bound on a single readback framebuffer (`256 MiB`) to prevent OOM.
pub const MAX_FRAMEBUFFER_BYTES: usize = 256 * 1024 * 1024;

/// Layered compositor z-order constants (`prototype-16.html` stacking context).
pub const Z_BACKDROP: u8 = 0;
pub const Z_PANEL: u8 = 10;
pub const Z_CHROME_ORNAMENT: u8 = 20;
pub const Z_POPOVER: u8 = 30;
pub const Z_MODAL_SCRIM: u8 = 40;
pub const Z_MODAL: u8 = 50;
pub const Z_MODAL_ORNAMENT: u8 = 60;

/// Reserved quad kind tag emitted for decorative `z-index: 25` passthrough ornaments.
pub const ORNAMENT_PASSTHROUGH_KIND: &str = "ornament_z25_passthrough";

/// Canonical Variant `#16` square pixel scrollbar width in logical points (`6px`).
pub const PIXEL_SCROLLBAR_WIDTH: f64 = 6.0;

/// Per-biome `.v16-frame` chrome tokens matching `prototype-16.html:433-507`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BiomeFrameChrome {
    border_width: f64,
    outer_outline: ColorRgba,
    bevel_top_left: ColorRgba,
    bevel_bottom_right: ColorRgba,
    soft_shadow_blur: f64,
    soft_shadow_color: ColorRgba,
}

const fn biome_frame_chrome(biome_id: &str) -> BiomeFrameChrome {
    let b = biome_id.as_bytes();
    if matches!(b, b"cyber-arcade") {
        BiomeFrameChrome {
            border_width: 3.0,
            outer_outline: ColorRgba::rgb(0x0b, 0x06, 0x14),
            bevel_top_left: ColorRgba::rgba(34, 211, 238, 64),
            bevel_bottom_right: ColorRgba::rgba(232, 121, 249, 46),
            soft_shadow_blur: 14.0,
            soft_shadow_color: ColorRgba::rgba(232, 121, 249, 54),
        }
    } else if matches!(b, b"space") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x06, 0x0a, 0x12),
            bevel_top_left: ColorRgba::rgba(56, 189, 248, 71),
            bevel_bottom_right: ColorRgba::rgba(14, 165, 233, 41),
            soft_shadow_blur: 14.0,
            soft_shadow_color: ColorRgba::rgba(14, 165, 233, 46),
        }
    } else if matches!(b, b"christmas") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x12, 0x0e, 0x0c),
            bevel_top_left: ColorRgba::rgba(255, 255, 255, 18),
            bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 115),
            soft_shadow_blur: 16.0,
            soft_shadow_color: ColorRgba::rgba(248, 113, 113, 38),
        }
    } else if matches!(b, b"cozy-studio") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x14, 0x12, 0x10),
            bevel_top_left: ColorRgba::rgba(245, 158, 11, 28),
            bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 108),
            soft_shadow_blur: 16.0,
            soft_shadow_color: ColorRgba::rgba(245, 158, 11, 36),
        }
    } else if matches!(b, b"deep-ocean") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x04, 0x10, 0x16),
            bevel_top_left: ColorRgba::rgba(45, 212, 191, 41),
            bevel_bottom_right: ColorRgba::rgba(13, 148, 136, 36),
            soft_shadow_blur: 14.0,
            soft_shadow_color: ColorRgba::rgba(45, 212, 191, 42),
        }
    } else if matches!(b, b"sakura-shrine") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x1a, 0x0b, 0x11),
            bevel_top_left: ColorRgba::rgba(251, 113, 133, 56),
            bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 105),
            soft_shadow_blur: 16.0,
            soft_shadow_color: ColorRgba::rgba(244, 114, 182, 42),
        }
    } else if matches!(b, b"enchanted-forest") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x09, 0x10, 0x0b),
            bevel_top_left: ColorRgba::rgba(163, 230, 53, 31),
            bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 115),
            soft_shadow_blur: 16.0,
            soft_shadow_color: ColorRgba::rgba(163, 230, 53, 36),
        }
    } else if matches!(b, b"fourth-of-july") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x08, 0x0d, 0x1c),
            bevel_top_left: ColorRgba::rgba(251, 191, 36, 46),
            bevel_bottom_right: ColorRgba::rgba(244, 63, 94, 36),
            soft_shadow_blur: 12.0,
            soft_shadow_color: ColorRgba::rgba(96, 165, 250, 42),
        }
    } else if matches!(b, b"halloween") {
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x0d, 0x08, 0x14),
            bevel_top_left: ColorRgba::rgba(251, 146, 60, 51),
            bevel_bottom_right: ColorRgba::rgba(163, 230, 53, 31),
            soft_shadow_blur: 12.0,
            soft_shadow_color: ColorRgba::rgba(168, 85, 247, 48),
        }
    } else {
        // Canonical Ancient Temple stone frame (`prototype-16.html:433-440`).
        BiomeFrameChrome {
            border_width: 2.0,
            outer_outline: ColorRgba::rgb(0x12, 0x0d, 0x0a),
            bevel_top_left: ColorRgba::rgba(255, 224, 178, 26),
            bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 115),
            soft_shadow_blur: 16.0,
            soft_shadow_color: ColorRgba::rgba(0, 0, 0, 122),
        }
    }
}

/// Geometry and style parameters for [`push_pixel_scrollbar`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelScrollbarParams {
    pub track_rect: Rect,
    pub total: f64,
    pub visible: f64,
    pub offset: f64,
    pub border: ColorRgba,
    pub thumb: ColorRgba,
    pub is_pixel: bool,
    pub z_layer: u8,
}

/// Pushes a `6px`-wide pixel scrollbar track + proportional thumb (clamped min thumb height)
/// into `scene` when `total > visible`. Returns `true` when emitted, `false` when content fits.
pub fn push_pixel_scrollbar(
    scene: &mut RenderScene,
    id_prefix: &str,
    params: PixelScrollbarParams,
) -> bool {
    let PixelScrollbarParams {
        track_rect,
        total,
        visible,
        offset,
        border,
        thumb: thumb_color,
        is_pixel,
        z_layer,
    } = params;
    if !track_rect.x.is_finite()
        || !track_rect.y.is_finite()
        || !track_rect.width.is_finite()
        || !track_rect.height.is_finite()
        || !total.is_finite()
        || !visible.is_finite()
        || !offset.is_finite()
    {
        return false;
    }
    let max_scroll = total - visible;
    if max_scroll <= 0.0 || visible <= 0.0 || total <= 0.0 || track_rect.height <= 8.0 {
        return false;
    }
    let width = PIXEL_SCROLLBAR_WIDTH;
    let track_x = track_rect.right() - width;
    let radius = if is_pixel { 0.0 } else { 3.0 };
    let track_bg = ColorRgba::rgba(border.r, border.g, border.b, 56);
    scene.push_quad(
        SceneQuad::new(
            format!("{id_prefix}_track"),
            "scrollbar_track",
            track_x,
            track_rect.y,
            width,
            track_rect.height,
            track_bg,
        )
        .with_radius(radius)
        .with_z_layer(z_layer),
    );
    let min_thumb = 24.0_f64.min(track_rect.height);
    let thumb_h = ((visible / total) * track_rect.height).clamp(min_thumb, track_rect.height);
    let ratio = (offset / max_scroll).clamp(0.0, 1.0);
    let thumb_y = track_rect.y + ratio * (track_rect.height - thumb_h);
    let thumb_bg = ColorRgba::rgba(thumb_color.r, thumb_color.g, thumb_color.b, 200);
    let mut thumb = SceneQuad::new(
        format!("{id_prefix}_thumb"),
        "scrollbar_thumb",
        track_x,
        thumb_y,
        width,
        thumb_h,
        thumb_bg,
    )
    .with_radius(radius)
    .with_z_layer(z_layer);
    if is_pixel {
        thumb = thumb.with_bevel(Some(ColorRgba::rgba(255, 255, 255, 36)), None);
    }
    scene.push_quad(thumb);
    true
}

/// Lightweight logical-point rectangle used by chrome/biome scene builders.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub fn right(self) -> f64 {
        self.x + self.width
    }

    #[must_use]
    pub fn bottom(self) -> f64 {
        self.y + self.height
    }
}

impl From<&LayoutRect> for Rect {
    fn from(r: &LayoutRect) -> Self {
        Self::new(r.x, r.y, r.width, r.height)
    }
}

/// Soft radial glow halo (torchlight, lamp cone, neon glow) in logical points.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneGlow {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub radius: f64,
    pub inner_color: ColorRgba,
    pub mid_color: ColorRgba,
    pub outer_color: ColorRgba,
    pub z_layer: u8,
}

impl SceneGlow {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        x: f64,
        y: f64,
        radius: f64,
        colors: [ColorRgba; 3],
        z_layer: u8,
    ) -> Self {
        Self {
            id: id.into(),
            x,
            y,
            radius,
            inner_color: colors[0],
            mid_color: colors[1],
            outer_color: colors[2],
            z_layer,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl ColorRgba {
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    #[must_use]
    pub fn to_f32_array(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }
}

/// Named colored rectangle rendered into a [`RenderScene`] and exported as a [`LayoutRect`].
#[derive(Debug, Clone, PartialEq)]
pub struct SceneQuad {
    pub id: String,
    pub kind: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub color: ColorRgba,
    pub border_color: Option<ColorRgba>,
    pub border_width: f64,
    pub shadow_dx: f64,
    pub shadow_dy: f64,
    pub shadow_alpha: u8,
    pub corner_radius: f64,
    pub z_layer: u8,
    pub outer_outline_color: Option<ColorRgba>,
    pub outer_outline_width: f64,
    pub bevel_top_left: Option<ColorRgba>,
    pub bevel_bottom_right: Option<ColorRgba>,
    pub soft_shadow_blur: f64,
    pub soft_shadow_color: Option<ColorRgba>,
}

impl SceneQuad {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        kind: impl Into<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        color: ColorRgba,
    ) -> Self {
        Self {
            id: id.into(),
            kind: kind.into(),
            x,
            y,
            width,
            height,
            color,
            border_color: None,
            border_width: 0.0,
            shadow_dx: 0.0,
            shadow_dy: 0.0,
            shadow_alpha: 0,
            corner_radius: 0.0,
            z_layer: Z_PANEL,
            outer_outline_color: None,
            outer_outline_width: 0.0,
            bevel_top_left: None,
            bevel_bottom_right: None,
            soft_shadow_blur: 0.0,
            soft_shadow_color: None,
        }
    }

    /// Builds a Variant `#16` `.v16-frame` panel quad with per-biome double-border chrome,
    /// bevels, and rim glow in pixel chrome (`prototype-16.html:433-507`), or clean `1px` border
    /// + subtle shadow in minimal chrome.
    #[must_use]
    pub fn v16_frame_for_biome(
        id: impl Into<String>,
        rect: Rect,
        fill: ColorRgba,
        border: ColorRgba,
        biome_id: &str,
        is_pixel: bool,
    ) -> Self {
        let base = Self::new(id, "panel", rect.x, rect.y, rect.width, rect.height, fill);
        if is_pixel {
            let chrome = biome_frame_chrome(biome_id);
            base.with_border(border, chrome.border_width)
                .with_outer_outline(chrome.outer_outline, 2.0)
                .with_bevel(Some(chrome.bevel_top_left), Some(chrome.bevel_bottom_right))
                .with_soft_shadow(chrome.soft_shadow_blur, chrome.soft_shadow_color)
                .with_shadow(3.0, 3.0, 140)
        } else {
            base.with_border(border, 1.0)
                .with_soft_shadow(4.0, ColorRgba::rgba(0, 0, 0, 48))
                .with_shadow(0.0, 2.0, 60)
        }
    }

    /// Builds a Variant `#16` `.v16-frame` panel quad using the default Ancient Temple pixel chrome.
    #[must_use]
    pub fn v16_frame(
        id: impl Into<String>,
        rect: Rect,
        fill: ColorRgba,
        border: ColorRgba,
        is_pixel: bool,
    ) -> Self {
        Self::v16_frame_for_biome(id, rect, fill, border, "ancient-temple", is_pixel)
    }

    /// Builds a centered Variant `#16` modal `.v16-frame` quad with `8px` hard pixel offset shadow
    /// (`8px 8px 0 rgba(0,0,0,0.78)`) + `3px` accent border + per-biome bevel/glow in pixel chrome,
    /// or elevated `32px` soft drop shadow in minimal chrome (`prototype-16.html:2008-2021,3506-3510`).
    #[must_use]
    pub fn v16_modal_frame(
        id: impl Into<String>,
        rect: Rect,
        fill: ColorRgba,
        border: ColorRgba,
        biome_id: &str,
        is_pixel: bool,
    ) -> Self {
        let frame = Self::v16_frame_for_biome(id, rect, fill, border, biome_id, is_pixel)
            .with_z_layer(Z_MODAL);
        if is_pixel {
            frame
                .with_border(border, 3.0)
                .with_outer_outline(ColorRgba::rgb(0x09, 0x0b, 0x10), 2.0)
                .with_shadow(8.0, 8.0, 199)
        } else {
            frame
                .with_border(border, 2.0)
                .with_soft_shadow(32.0, ColorRgba::rgba(0, 0, 0, 92))
                .with_shadow(0.0, 4.0, 72)
        }
    }

    #[must_use]
    pub fn with_border(mut self, color: ColorRgba, width: f64) -> Self {
        self.border_color = Some(color);
        self.border_width = width;
        self
    }

    #[must_use]
    pub fn with_shadow(mut self, dx: f64, dy: f64, alpha: u8) -> Self {
        self.shadow_dx = dx;
        self.shadow_dy = dy;
        self.shadow_alpha = alpha;
        self
    }

    #[must_use]
    pub fn with_radius(mut self, radius: f64) -> Self {
        self.corner_radius = radius;
        self
    }

    #[must_use]
    pub const fn with_z_layer(mut self, z_layer: u8) -> Self {
        self.z_layer = z_layer;
        self
    }

    #[must_use]
    pub const fn with_outer_outline(mut self, color: ColorRgba, width: f64) -> Self {
        self.outer_outline_color = Some(color);
        self.outer_outline_width = width;
        self
    }

    #[must_use]
    pub const fn with_bevel(
        mut self,
        top_left: Option<ColorRgba>,
        bottom_right: Option<ColorRgba>,
    ) -> Self {
        self.bevel_top_left = top_left;
        self.bevel_bottom_right = bottom_right;
        self
    }

    #[must_use]
    pub const fn with_soft_shadow(mut self, blur: f64, color: ColorRgba) -> Self {
        self.soft_shadow_blur = blur;
        self.soft_shadow_color = Some(color);
        self
    }

    #[must_use]
    pub fn to_layout_rect(&self) -> LayoutRect {
        LayoutRect {
            id: self.id.clone(),
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            kind: Some(self.kind.clone()),
            extra: serde_json::Map::new(),
        }
    }
}

/// Underline stroke style for terminal cell-grid runs (SGR `4:0`..`4:5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Monospace cell-grid styling options for [`TextAlign::CellGrid`].
///
/// When active on a [`SceneText`], both `MetalSceneRenderer` and `SceneRasterTarget` rasterize
/// and cache individual glyph clusters keyed by `(cluster, font_size, bold, italic)` and place
/// each cluster at exact cell-aligned X coordinates (`x + col * cell_advance`).
#[derive(Debug, Clone, Copy, Eq)]
pub struct CellGridStyle {
    /// Canonicalized `f32::to_bits()` of logical points per terminal column (`> 0.0`).
    cell_advance_bits: u32,
    /// Render glyphs with italic styling (`0xProto-Italic` or oblique bold).
    pub italic: bool,
    /// SGR 2 faint/dim attribute (reduces foreground opacity cleanly).
    pub dim: bool,
    /// SGR 4 underline active flag (kept in sync with `underline_style`).
    pub underline: bool,
    /// SGR 9 strikethrough stroke across glyph mid-height.
    pub strikethrough: bool,
    /// SGR `4:0`..`4:5` underline stroke style (`Single`, `Double`, `Curly`, `Dotted`, `Dashed`).
    pub underline_style: UnderlineStyle,
    /// Optional SGR 58 independent underline color (defaults to effective foreground when `None`).
    pub underline_color: Option<ColorRgba>,
    /// True when `SceneText::text` carries VT-authoritative `(col, width, byte_start, byte_end)`
    /// span metadata attached via [`SceneText::with_cell_spans`].
    authoritative_spans: bool,
    /// When `true`, disables OpenType run ligatures for this span (e.g. when the live cursor
    /// sits inside a ligature operator so individual characters stay unambiguous).
    pub disable_ligatures: bool,
}

impl PartialEq for CellGridStyle {
    fn eq(&self, other: &Self) -> bool {
        self.cell_advance_bits == other.cell_advance_bits
            && self.italic == other.italic
            && self.dim == other.dim
            && self.underline == other.underline
            && self.strikethrough == other.strikethrough
            && self.underline_style == other.underline_style
            && self.underline_color == other.underline_color
            && self.disable_ligatures == other.disable_ligatures
    }
}

impl CellGridStyle {
    /// Creates a cell-grid style with `cell_advance` logical points per column.
    /// Non-finite or non-positive advances canonicalize to `0.0` (renders nothing).
    #[must_use]
    pub fn new(cell_advance: f32) -> Self {
        let bits = if cell_advance.is_finite() && cell_advance > 0.0 {
            cell_advance.to_bits()
        } else {
            0.0_f32.to_bits()
        };
        Self {
            cell_advance_bits: bits,
            italic: false,
            dim: false,
            underline: false,
            strikethrough: false,
            underline_style: UnderlineStyle::None,
            underline_color: None,
            authoritative_spans: false,
            disable_ligatures: false,
        }
    }

    #[must_use]
    pub const fn cell_advance(self) -> f32 {
        f32::from_bits(self.cell_advance_bits)
    }

    #[must_use]
    pub const fn with_italic(mut self, italic: bool) -> Self {
        self.italic = italic;
        self
    }

    #[must_use]
    pub const fn with_dim(mut self, dim: bool) -> Self {
        self.dim = dim;
        self
    }

    #[must_use]
    pub const fn with_underline(mut self, underline: bool) -> Self {
        self.underline = underline;
        self.underline_style = if underline {
            UnderlineStyle::Single
        } else {
            UnderlineStyle::None
        };
        self
    }

    #[must_use]
    pub const fn with_underline_style(mut self, style: UnderlineStyle) -> Self {
        self.underline_style = style;
        self.underline = !matches!(style, UnderlineStyle::None);
        self
    }

    #[must_use]
    pub const fn with_underline_color(mut self, color: Option<ColorRgba>) -> Self {
        self.underline_color = color;
        self
    }

    #[must_use]
    pub const fn with_strikethrough(mut self, strikethrough: bool) -> Self {
        self.strikethrough = strikethrough;
        self
    }

    /// Resolves the active underline style, honoring direct mutation of `self.underline = true`.
    #[must_use]
    pub const fn effective_underline_style(self) -> UnderlineStyle {
        match self.underline_style {
            UnderlineStyle::None if self.underline => UnderlineStyle::Single,
            other => other,
        }
    }

    /// Resolves the underline stroke color (explicit SGR 58 `underline_color` or effective `fg`).
    #[must_use]
    pub const fn effective_underline_color(self, effective_fg: ColorRgba) -> ColorRgba {
        match self.underline_color {
            Some(c) => c,
            None => effective_fg,
        }
    }
    const fn with_authoritative_spans(mut self, enabled: bool) -> Self {
        self.authoritative_spans = enabled;
        self
    }

    /// Disables or enables OpenType run ligature shaping on this cell-grid span.
    #[must_use]
    pub const fn with_disable_ligatures(mut self, disable: bool) -> Self {
        self.disable_ligatures = disable;
        self
    }
}

/// VT-authoritative cell placement for a single grapheme slice inside [`SceneText::text`].
///
/// Allows terminal backends (e.g., Mode 2027 / `libghostty-vt`) to supply exact `(col, width)`
/// cell coordinates rather than re-running heuristic [`terminal_cell_width`] classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellGridSpan {
    /// Column offset relative to `SceneText::x` (in multiples of `cell_advance`).
    pub col: u16,
    /// Authoritative display width in terminal cells (`1` or `2`).
    pub width: u16,
    /// Inclusive UTF-8 byte start index inside `SceneText::display_text()`.
    pub byte_start: u32,
    /// Exclusive UTF-8 byte end index inside `SceneText::display_text()`.
    pub byte_end: u32,
}

impl CellGridSpan {
    #[must_use]
    pub const fn new(col: u16, width: u16, byte_start: u32, byte_end: u32) -> Self {
        Self {
            col,
            width,
            byte_start,
            byte_end,
        }
    }
}

/// Zero-allocation iterator yielding validated VT-authoritative `(CellGridSpan, grapheme)` entries.
#[derive(Debug, Clone)]
pub struct CellGridSpanIter<'a> {
    display: &'a str,
    trailer: &'a str,
}

impl<'a> Iterator for CellGridSpanIter<'a> {
    type Item = (CellGridSpan, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.trailer.is_empty() {
                return None;
            }
            let (entry, rest) = match self.trailer.split_once(';') {
                Some((head, tail)) => (head, tail),
                None => (self.trailer, ""),
            };
            self.trailer = rest;
            if entry.is_empty() {
                continue;
            }
            let mut parts = entry.split(',');
            let Some(col) = parts.next().and_then(|s| s.parse::<u16>().ok()) else {
                continue;
            };
            let Some(width) = parts.next().and_then(|s| s.parse::<u16>().ok()) else {
                continue;
            };
            let Some(byte_start) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Some(byte_end) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Some(grapheme) = self.display.get(byte_start as usize..byte_end as usize) else {
                continue;
            };
            return Some((
                CellGridSpan::new(col, width, byte_start, byte_end),
                grapheme,
            ));
        }
    }
}

fn encode_authoritative_spans(raw_text: &str, spans: &[CellGridSpan]) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(raw_text.len() + 1 + spans.len() * 14);
    encoded.push_str(raw_text);
    encoded.push('\0');
    for span in spans {
        let _ = write!(
            encoded,
            "{},{},{},{};",
            span.col, span.width, span.byte_start, span.byte_end
        );
    }
    encoded
}

/// Horizontal text alignment inside a [`SceneText`] bounding box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
    /// Fixed-width monospace cell-grid terminal run rendered per-glyph at exact cell columns.
    CellGrid(CellGridStyle),
}

/// A single cell-aligned grapheme cluster yielded by [`iter_cell_grid_clusters`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellGridCluster<'a> {
    pub col: usize,
    pub width: u16,
    pub grapheme: &'a str,
}

const fn is_control_char(ch: char) -> bool {
    let cp = ch as u32;
    cp < 0x20 || (cp >= 0x7F && cp <= 0x9F)
}

const fn is_combining_or_extend(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x0001_F3FB..=0x0001_F3FF
            | 0x000E_0100..=0x000E_01EF
    )
}

/// Returns the terminal grid column width (`0`, `1`, or `2`) for a Unicode scalar value
/// aligned with Unicode East Asian Width / `GhosttyVt` terminal cell placement.
#[must_use]
pub const fn terminal_cell_width(ch: char) -> u16 {
    if is_control_char(ch) || is_combining_or_extend(ch) {
        return 0;
    }
    let cp = ch as u32;
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x0001_F004
            | 0x0001_F0CF
            | 0x0001_F18E
            | 0x0001_F191..=0x0001_F19A
            | 0x0001_F200..=0x0001_F2FF
            | 0x0001_F300..=0x0001_F64F
            | 0x0001_F680..=0x0001_F6FF
            | 0x0001_F900..=0x0001_F9FF
            | 0x0001_FA70..=0x0001_FAFF
            | 0x0002_0000..=0x0002_FFFD
            | 0x0003_0000..=0x0003_FFFD
    ) {
        return 2;
    }
    1
}

/// Zero-allocation iterator splitting a terminal run string into cell-aligned grapheme clusters.
#[derive(Debug, Clone)]
pub struct CellGridClusterIter<'a> {
    text: &'a str,
    chars: std::iter::Peekable<std::str::CharIndices<'a>>,
    col: usize,
}

impl<'a> Iterator for CellGridClusterIter<'a> {
    type Item = CellGridCluster<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (base_start, base_ch) = loop {
            let (idx, ch) = self.chars.next()?;
            if terminal_cell_width(ch) > 0 {
                break (idx, ch);
            }
        };
        let width = terminal_cell_width(base_ch);
        let mut cluster_end = base_start + base_ch.len_utf8();

        while let Some(&(next_idx, next_ch)) = self.chars.peek() {
            if next_ch == '\u{200D}' {
                self.chars.next();
                cluster_end = next_idx + next_ch.len_utf8();
                if let Some(&(joined_idx, joined_ch)) = self.chars.peek() {
                    if !is_control_char(joined_ch) {
                        self.chars.next();
                        cluster_end = joined_idx + joined_ch.len_utf8();
                    }
                }
            } else if is_combining_or_extend(next_ch) {
                self.chars.next();
                cluster_end = next_idx + next_ch.len_utf8();
            } else {
                break;
            }
        }

        let col = self.col;
        self.col = self.col.saturating_add(usize::from(width));
        Some(CellGridCluster {
            col,
            width,
            grapheme: &self.text[base_start..cluster_end],
        })
    }
}

/// Iterates over cell-aligned grapheme clusters in `text`, grouping combining marks,
/// variation selectors, skin-tone modifiers, and ZWJ sequences onto their base cell.
#[must_use]
pub fn iter_cell_grid_clusters(text: &str) -> CellGridClusterIter<'_> {
    CellGridClusterIter {
        text,
        chars: text.char_indices().peekable(),
        col: 0,
    }
}

/// Returns the effective foreground color for a cell-grid text run, applying SGR 2 `dim`
/// opacity scaling identically across GPU and CPU renderers.
#[must_use]
pub const fn effective_cell_color(color: ColorRgba, dim: bool) -> ColorRgba {
    if !dim {
        return color;
    }
    let scaled = ((color.a as u16) * 140 + 127) / 255;
    let a = if color.a > 0 && scaled == 0 {
        1
    } else {
        scaled as u8
    };
    ColorRgba::rgba(color.r, color.g, color.b, a)
}

/// Canonical macOS CoreText text blending gamma (`1.8`) matching Metal `text_frag` and CPU raster.
pub const TEXT_BLENDING_GAMMA: f32 = 1.8;

/// Luminance-aware gamma-corrected alpha mask (`γ = 1.8`) matching Metal `text_frag` bit-for-bit.
///
/// Reproduces linear-space text blending in a single sRGB premultiplied pass: light text on dark
/// backgrounds boosts mid-coverage stems (`mask^(1/γ)`), while dark text on light backgrounds
/// avoids over-thickening (`1 - (1 - mask)^(1/γ)`). Exact endpoints (`0.0` and `1.0`) stay exact.
#[must_use]
pub fn gamma_correct_text_mask(mask: f32, fg: ColorRgba) -> f32 {
    let m = mask.clamp(0.0, 1.0);
    if m <= 0.0 {
        return 0.0;
    }
    if m >= 1.0 {
        return 1.0;
    }
    let inv_gamma = 1.0 / TEXT_BLENDING_GAMMA;
    let a_light_fg = m.powf(inv_gamma);
    let a_dark_fg = 1.0 - (1.0 - m).powf(inv_gamma);
    let r = f32::from(fg.r) / 255.0;
    let g = f32::from(fg.g) / 255.0;
    let b = f32::from(fg.b) / 255.0;
    let lum = (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 1.0);
    a_dark_fg + (a_light_fg - a_dark_fg) * lum
}

/// Computes WCAG 2.1 relative luminance (`0.0..=1.0`) for an sRGB color.
fn srgb_channel_linear(c: u8) -> f64 {
    let v = f64::from(c) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Computes the WCAG 2.1 contrast ratio (`1.0..=21.0`) between foreground `fg` and opaque `bg`.
#[must_use]
pub fn wcag_contrast_ratio(fg: ColorRgba, bg: ColorRgba) -> f64 {
    let l_fg = 0.2126 * srgb_channel_linear(fg.r)
        + 0.7152 * srgb_channel_linear(fg.g)
        + 0.0722 * srgb_channel_linear(fg.b);
    let l_bg = 0.2126 * srgb_channel_linear(bg.r)
        + 0.7152 * srgb_channel_linear(bg.g)
        + 0.0722 * srgb_channel_linear(bg.b);
    let (hi, lo) = if l_fg >= l_bg {
        (l_fg, l_bg)
    } else {
        (l_bg, l_fg)
    };
    (hi + 0.05) / (lo + 0.05)
}

/// Physical-pixel rectangle `(x0, y0, x1, y1)` for a clipped underline or strikethrough stroke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellStrokeRect {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
}

/// Geometry and font metrics needed to compute cell-grid underline/strikethrough rects.
#[derive(Debug, Clone, Copy)]
pub struct CellDecorationParams {
    pub rx: f64,
    pub ry: f64,
    pub rw: f64,
    pub rh: f64,
    pub phys_w: u32,
    pub phys_h: u32,
    pub scale: f64,
    pub ascent: f64,
    pub descent: f64,
    pub total_cols: usize,
    pub cell_advance_px: f64,
    pub style: CellGridStyle,
}

/// Clipped physical-pixel parameters for an analytical anti-aliased sine-wave undercurl.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UndercurlGeometry {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
    pub origin_x: f32,
    pub center_y: f32,
    pub wavelength: f32,
    pub amplitude: f32,
    pub half_thickness: f32,
}

/// Full clipped cell-grid underline and strikethrough geometry shared by GPU and CPU renderers.
#[derive(Debug, Clone, PartialEq)]
pub struct CellDecorations {
    pub underline_rects: Vec<CellStrokeRect>,
    pub undercurl: Option<UndercurlGeometry>,
    pub strikethrough: Option<CellStrokeRect>,
}

/// Evaluates anti-aliased sine-wave coverage in `[0.0, 1.0]` at pixel center `(px, py)`
/// using the exact slope-normalized distance formula shared with the Metal fragment shader.
#[must_use]
pub fn eval_undercurl_coverage(px: f32, py: f32, wave: UndercurlGeometry) -> f32 {
    let k = std::f32::consts::TAU / wave.wavelength.max(1.0);
    let phase = (px - wave.origin_x) * k;
    let wave_y = wave.center_y + wave.amplitude * phase.sin();
    let slope = wave.amplitude * k * phase.cos();
    let dist = (py - wave_y).abs() / (1.0 + slope * slope).sqrt();
    (wave.half_thickness + 0.5 - dist).clamp(0.0, 1.0)
}

/// Computes clipped physical-pixel geometry for styled SGR 4 underlines (`Single`, `Double`,
/// `Curly`, `Dotted`, `Dashed`) and SGR 9 strikethrough strokes so `MetalSceneRenderer` and
/// `SceneRasterTarget` stay pixel-locked.
#[must_use]
pub fn compute_cell_decorations(params: CellDecorationParams) -> CellDecorations {
    let ul_style = params.style.effective_underline_style();
    let empty = CellDecorations {
        underline_rects: Vec::new(),
        undercurl: None,
        strikethrough: None,
    };
    if params.total_cols == 0
        || (ul_style == UnderlineStyle::None && !params.style.strikethrough)
        || !params.cell_advance_px.is_finite()
        || params.cell_advance_px <= 0.0
        || !params.scale.is_finite()
        || params.scale <= 0.0
        || !params.rx.is_finite()
        || !params.ry.is_finite()
        || !params.rw.is_finite()
        || !params.rh.is_finite()
        || !params.ascent.is_finite()
        || !params.descent.is_finite()
    {
        return empty;
    }

    let clip_x0 = (params.rx.floor() as i64).clamp(0, i64::from(params.phys_w));
    let clip_y0 = (params.ry.floor() as i64).clamp(0, i64::from(params.phys_h));
    let clip_x1 = ((params.rx + params.rw).ceil() as i64).clamp(0, i64::from(params.phys_w));
    let clip_y1 = ((params.ry + params.rh).ceil() as i64).clamp(0, i64::from(params.phys_h));
    if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
        return empty;
    }

    let span_x0 = (params.rx.round() as i64).max(clip_x0);
    let span_x1 = ((params.rx + (params.total_cols as f64) * params.cell_advance_px).round()
        as i64)
        .min(clip_x1);
    if span_x1 <= span_x0 {
        return empty;
    }

    let clip_h = (clip_y1 - clip_y0).max(1);
    let line_h = params.ascent + params.descent;
    let y_top_baseline = if params.rh > line_h {
        params.ry + (params.rh - line_h) * 0.5 + params.ascent
    } else {
        params.ry + params.ascent
    };
    let stroke_h = (params.scale.round() as i64).clamp(1, clip_h);

    let make_stroke = |raw_y0: i64, h: i64| -> Option<CellStrokeRect> {
        let h = h.clamp(1, clip_h);
        let max_y0 = clip_y1.saturating_sub(h).max(clip_y0);
        let y0 = raw_y0.clamp(clip_y0, max_y0);
        let y1 = y0.saturating_add(h).min(clip_y1);
        (y1 > y0).then_some(CellStrokeRect {
            x0: span_x0,
            y0,
            x1: span_x1,
            y1,
        })
    };

    let u_y0 = (y_top_baseline + (params.descent * 0.45).max(params.scale)).round() as i64;
    let mut underline_rects = Vec::new();
    let mut undercurl = None;

    match ul_style {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => {
            if let Some(r) = make_stroke(u_y0, stroke_h) {
                underline_rects.push(r);
            }
        }
        UnderlineStyle::Double => {
            let bar_h = (stroke_h / 2).max(1);
            let gap = stroke_h.max(1);
            let top_raw = u_y0.saturating_sub(bar_h.saturating_add(gap) / 2);
            if let Some(top) = make_stroke(top_raw, bar_h) {
                underline_rects.push(top);
                let bot_raw = top.y0.saturating_add(bar_h).saturating_add(gap);
                if let Some(bot) = make_stroke(bot_raw, bar_h) {
                    if bot.y0 >= top.y1 {
                        underline_rects.push(bot);
                    }
                }
            }
        }
        UnderlineStyle::Dotted | UnderlineStyle::Dashed => {
            if let Some(band) = make_stroke(u_y0, stroke_h) {
                let (seg_w, step) = if ul_style == UnderlineStyle::Dotted {
                    let dot_w = stroke_h.max(1);
                    (dot_w, dot_w.saturating_mul(2).max(2))
                } else {
                    let dash_w =
                        ((params.cell_advance_px * 0.5).round() as i64).max(stroke_h.saturating_mul(2));
                    let gap_w = ((params.cell_advance_px * 0.3).round() as i64).max(stroke_h);
                    (dash_w.max(1), dash_w.saturating_add(gap_w).max(2))
                };
                let mut x = span_x0;
                while x < span_x1 {
                    let x1 = x.saturating_add(seg_w).min(span_x1);
                    if x1 > x {
                        underline_rects.push(CellStrokeRect {
                            x0: x,
                            y0: band.y0,
                            x1,
                            y1: band.y1,
                        });
                    }
                    let next = x.saturating_add(step);
                    if next <= x {
                        break;
                    }
                    x = next;
                }
            }
        }
        UnderlineStyle::Curly => {
            let wavelength = (params.cell_advance_px as f32).max(4.0);
            let max_amp = (clip_h as f64) * 0.25;
            let amplitude = ((params.descent * 0.32).max(params.scale * 1.05).min(max_amp)) as f32;
            let half_thickness = (params.scale * 0.55).max(0.65).min((clip_h as f64) * 0.5) as f32;
            let pad = (amplitude + half_thickness + 1.0).ceil();
            let raw_cy = (u_y0 as f32) + (stroke_h as f32) * 0.5;
            let min_cy = (clip_y0 as f32) + amplitude + half_thickness;
            let max_cy = (clip_y1 as f32) - amplitude - half_thickness;
            let center_y = if max_cy >= min_cy {
                raw_cy.clamp(min_cy, max_cy)
            } else {
                ((clip_y0 + clip_y1) as f32) * 0.5
            };
            let y0 = ((center_y - pad).floor() as i64).max(clip_y0);
            let y1 = ((center_y + pad).ceil() as i64).min(clip_y1);
            if y1 > y0 {
                undercurl = Some(UndercurlGeometry {
                    x0: span_x0,
                    y0,
                    x1: span_x1,
                    y1,
                    origin_x: params.rx as f32,
                    center_y,
                    wavelength,
                    amplitude,
                    half_thickness,
                });
            }
        }
    }

    let strikethrough = if params.style.strikethrough {
        let s_y0 = (y_top_baseline - params.ascent * 0.35).round() as i64;
        make_stroke(s_y0, stroke_h)
    } else {
        None
    };

    CellDecorations {
        underline_rects,
        undercurl,
        strikethrough,
    }
}

/// Monospace `0xProto` text run rendered inside `(x, y, width, height)` in logical points.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneText {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub text: String,
    pub font_size: f64,
    pub bold: bool,
    pub color: ColorRgba,
    pub align: TextAlign,
    pub z_layer: u8,
}

impl Default for SceneText {
    fn default() -> Self {
        Self {
            id: String::new(),
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            text: String::new(),
            font_size: 12.0,
            bold: false,
            color: ColorRgba::rgb(255, 255, 255),
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        }
    }
}

impl SceneText {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        rect: Rect,
        text: impl Into<String>,
        font_size: f64,
        bold: bool,
        color: ColorRgba,
        align: TextAlign,
    ) -> Self {
        Self {
            id: id.into(),
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            text: text.into(),
            font_size,
            bold,
            color,
            align,
            z_layer: Z_PANEL,
        }
    }

    /// Constructs a cell-grid monospace terminal text run rendered per-glyph at exact cell columns.
    #[must_use]
    pub fn cell_grid(
        id: impl Into<String>,
        rect: Rect,
        text: impl Into<String>,
        font_size: f64,
        bold: bool,
        color: ColorRgba,
        style: CellGridStyle,
    ) -> Self {
        Self::new(
            id,
            rect,
            text,
            font_size,
            bold,
            color,
            TextAlign::CellGrid(style.with_authoritative_spans(false)),
        )
    }

    #[must_use]
    pub const fn with_z_layer(mut self, z_layer: u8) -> Self {
        self.z_layer = z_layer;
        self
    }

    /// Enables per-glyph cell-grid rendering with `cell_advance` logical points per column,
    /// preserving any existing [`CellGridStyle`] flags and spans when already in cell-grid mode.
    #[must_use]
    pub fn with_cell_advance(mut self, cell_advance: f32) -> Self {
        let updated = match self.align {
            TextAlign::CellGrid(existing) => CellGridStyle::new(cell_advance)
                .with_italic(existing.italic)
                .with_dim(existing.dim)
                .with_underline_style(existing.effective_underline_style())
                .with_underline_color(existing.underline_color)
                .with_strikethrough(existing.strikethrough)
                .with_disable_ligatures(existing.disable_ligatures)
                .with_authoritative_spans(existing.authoritative_spans),
            TextAlign::Left | TextAlign::Center | TextAlign::Right => {
                CellGridStyle::new(cell_advance)
            }
        };
        self.align = TextAlign::CellGrid(updated);
        self
    }

    /// Applies a full [`CellGridStyle`] to this text run (preserving any attached VT spans).
    #[must_use]
    pub const fn with_cell_grid(mut self, style: CellGridStyle) -> Self {
        let preserve_spans = matches!(self.align, TextAlign::CellGrid(s) if s.authoritative_spans);
        self.align = TextAlign::CellGrid(style.with_authoritative_spans(preserve_spans));
        self
    }

    /// Attaches VT-authoritative cell column/width spans to a cell-grid text run.
    #[must_use]
    pub fn with_cell_spans(mut self, spans: impl AsRef<[CellGridSpan]>) -> Self {
        self.text = encode_authoritative_spans(self.display_text(), spans.as_ref());
        let style = self
            .cell_grid_style()
            .unwrap_or_else(|| CellGridStyle::new(0.0));
        self.align = TextAlign::CellGrid(style.with_authoritative_spans(true));
        self
    }

    /// Returns the active [`CellGridStyle`] when `self.align` is in cell-grid mode.
    #[must_use]
    pub const fn cell_grid_style(&self) -> Option<CellGridStyle> {
        match self.align {
            TextAlign::CellGrid(style) => Some(style),
            TextAlign::Left | TextAlign::Center | TextAlign::Right => None,
        }
    }

    /// Returns the display text portion of `self.text` (stripping any encoded span metadata).
    #[must_use]
    pub fn display_text(&self) -> &str {
        if matches!(self.align, TextAlign::CellGrid(s) if s.authoritative_spans) {
            self.text
                .rsplit_once('\0')
                .map_or(self.text.as_str(), |(display, _)| display)
        } else {
            &self.text
        }
    }

    /// Returns a zero-allocation iterator over VT-authoritative `(CellGridSpan, grapheme)`
    /// entries when attached via [`Self::with_cell_spans`].
    #[must_use]
    pub fn iter_cell_grid_spans(&self) -> Option<CellGridSpanIter<'_>> {
        if !matches!(self.align, TextAlign::CellGrid(s) if s.authoritative_spans) {
            return None;
        }
        let (display, trailer) = self.text.rsplit_once('\0')?;
        Some(CellGridSpanIter { display, trailer })
    }
}

/// Nearest-neighbor RGBA8 pixel-art / Kitty graphics sprite blit inside a [`RenderScene`].
#[derive(Debug, Clone, PartialEq)]
pub struct SceneSprite {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub tex_w: u32,
    pub tex_h: u32,
    /// Optional source sub-rectangle `[sx, sy, sw, sh]` in texels (`None` samples full texture).
    pub src_rect: Option<[f32; 4]>,
    pub flip_x: bool,
    pub rgba_pixels: Arc<Vec<u8>>,
    pub z_layer: u8,
}

impl SceneSprite {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        rect: Rect,
        tex_w: u32,
        tex_h: u32,
        rgba_pixels: Arc<Vec<u8>>,
    ) -> Self {
        Self {
            id: id.into(),
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            tex_w,
            tex_h,
            src_rect: None,
            flip_x: false,
            rgba_pixels,
            z_layer: Z_PANEL,
        }
    }

    #[must_use]
    pub const fn with_src_rect(mut self, src_rect: [f32; 4]) -> Self {
        self.src_rect = Some(src_rect);
        self
    }

    #[must_use]
    pub const fn with_flip_x(mut self, flip_x: bool) -> Self {
        self.flip_x = flip_x;
        self
    }

    #[must_use]
    pub const fn with_z_layer(mut self, z_layer: u8) -> Self {
        self.z_layer = z_layer;
        self
    }
}

/// Pure, device-independent scene description fed to any [`MuxRenderTarget`].
#[derive(Debug, Clone, PartialEq)]
pub struct RenderScene {
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale: f64,
    pub clear_color: ColorRgba,
    pub skin: String,
    pub chrome_style: ChromeStyle,
    pub slot_mode: owo_packs::SlotMode,
    pub color_scheme: Option<String>,
    pub frame_time_ms: u64,
    pub anim_seed: u64,
    /// Optional configured monospace font family for terminal `CellGrid` runs (`None` => `"0xProto"`).
    /// UI chrome stays strictly on bundled `0xProto` to preserve Variant `#16` layout invariants.
    pub terminal_font_family: Option<String>,
    pub glows: Vec<SceneGlow>,
    pub quads: Vec<SceneQuad>,
    pub texts: Vec<SceneText>,
    pub sprites: Vec<SceneSprite>,
}

impl RenderScene {
    /// Constructs an empty scene with default `frame_time_ms = 0` and empty draw lists.
    #[must_use]
    pub fn new(
        logical_width: u32,
        logical_height: u32,
        scale: f64,
        clear_color: ColorRgba,
        skin: impl Into<String>,
        chrome_style: ChromeStyle,
    ) -> Self {
        let slot_mode = match chrome_style {
            ChromeStyle::Minimal => owo_packs::SlotMode::Metrics,
            ChromeStyle::Pixel => owo_packs::SlotMode::Habitat,
        };
        Self {
            logical_width,
            logical_height,
            scale,
            clear_color,
            skin: skin.into(),
            chrome_style,
            slot_mode,
            color_scheme: None,
            frame_time_ms: 0,
            anim_seed: 0,
            terminal_font_family: None,
            glows: Vec::new(),
            quads: Vec::new(),
            texts: Vec::new(),
            sprites: Vec::new(),
        }
    }

    /// Sets the active `268×92` left-rail slot mode (`metrics` or `habitat`).
    #[must_use]
    pub const fn with_slot_mode(mut self, slot_mode: owo_packs::SlotMode) -> Self {
        self.slot_mode = slot_mode;
        self
    }

    /// Sets the active Biome #1 color scheme slug (`slate-dark`, `custom`, etc.).
    #[must_use]
    pub fn with_color_scheme(mut self, color_scheme: Option<String>) -> Self {
        self.color_scheme = color_scheme;
        self
    }

    /// Sets the configured terminal monospace font family for `CellGrid` text runs.
    #[must_use]
    pub fn with_terminal_font_family(mut self, family: impl Into<String>) -> Self {
        let fam = family.into();
        self.terminal_font_family = if fam.trim().is_empty() {
            None
        } else {
            Some(fam)
        };
        self
    }

    pub fn push_glow(&mut self, glow: SceneGlow) {
        self.glows.push(glow);
    }

    pub fn push_quad(&mut self, quad: SceneQuad) {
        self.quads.push(quad);
    }

    pub fn push_text(&mut self, text: SceneText) {
        self.texts.push(text);
    }

    pub fn push_sprite(&mut self, sprite: SceneSprite) {
        self.sprites.push(sprite);
    }

    /// Computes validated physical pixel dimensions `(phys_width, phys_height)`.
    pub fn physical_dimensions(&self) -> Result<(u32, u32), RenderError> {
        validate_dimensions(self.logical_width, self.logical_height, self.scale)
    }
}

/// Verified macOS AppKit activation policy active during offscreen rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationPolicy {
    /// `NSApplicationActivationPolicyProhibited` (zero dock icon, zero window, zero focus steal).
    Prohibited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderBackendInfo {
    pub device_name: String,
    pub activation_policy: ActivationPolicy,
}

/// CPU-readable RGBA8 framebuffer read back from a [`MuxRenderTarget`].
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale: f64,
    pub rgba_pixels: Vec<u8>,
    pub render_ms: u64,
    pub backend: RenderBackendInfo,
}

impl RenderedFrame {
    /// Returns `true` when the buffer matches `width * height * 4` and has non-zero RGB + alpha.
    #[must_use]
    pub fn has_non_empty_pixels(&self) -> bool {
        let Some(expected) = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return false;
        };
        if expected == 0 || self.rgba_pixels.len() != expected {
            return false;
        }
        self.rgba_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] > 0 && (px[0] > 0 || px[1] > 0 || px[2] > 0))
    }

    #[must_use]
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<ColorRgba> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?
            .checked_mul(4)?;
        let end = idx.checked_add(4)?;
        let slice = self.rgba_pixels.get(idx..end)?;
        Some(ColorRgba::rgba(slice[0], slice[1], slice[2], slice[3]))
    }
}

#[derive(Debug)]
pub enum RenderError {
    MetalUnavailable(String),
    ActivationPolicyFailed(String),
    InvalidDimensions { width: u32, height: u32, scale: f64 },
    ShaderCompilation(String),
    CommandExecution(String),
    PngEncoding(String),
    PathRejected(String),
    Io(io::Error),
    Ctl(CtlError),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MetalUnavailable(msg) => write!(f, "metal unavailable: {msg}"),
            Self::ActivationPolicyFailed(msg) => {
                write!(f, "prohibited activation policy failed: {msg}")
            }
            Self::InvalidDimensions {
                width,
                height,
                scale,
            } => write!(f, "invalid render dimensions: {width}x{height} @ {scale}x"),
            Self::ShaderCompilation(msg) => write!(f, "metal shader compilation failed: {msg}"),
            Self::CommandExecution(msg) => write!(f, "metal command buffer failed: {msg}"),
            Self::PngEncoding(msg) => write!(f, "png encoding failed: {msg}"),
            Self::PathRejected(msg) => write!(f, "capture path rejected: {msg}"),
            Self::Io(err) => write!(f, "i/o error: {err}"),
            Self::Ctl(err) => write!(f, "protocol validation error: {err}"),
        }
    }
}

impl Error for RenderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Ctl(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for RenderError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<CtlError> for RenderError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

/// Validates logical dimensions and scale, returning checked physical `(width, height)`.
pub fn validate_dimensions(
    logical_width: u32,
    logical_height: u32,
    scale: f64,
) -> Result<(u32, u32), RenderError> {
    if !(1..=MAX_TEXTURE_DIM).contains(&logical_width)
        || !(1..=MAX_TEXTURE_DIM).contains(&logical_height)
        || !scale.is_finite()
        || scale <= 0.0
        || scale > 8.0
    {
        return Err(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        });
    }
    let phys_w_f = (f64::from(logical_width) * scale).round();
    let phys_h_f = (f64::from(logical_height) * scale).round();
    if !phys_w_f.is_finite()
        || !phys_h_f.is_finite()
        || phys_w_f < 1.0
        || phys_h_f < 1.0
        || phys_w_f > f64::from(MAX_TEXTURE_DIM)
        || phys_h_f > f64::from(MAX_TEXTURE_DIM)
    {
        return Err(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        });
    }
    let phys_w = phys_w_f as u32;
    let phys_h = phys_h_f as u32;
    let bytes = (phys_w as usize)
        .checked_mul(phys_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        })?;
    if bytes > MAX_FRAMEBUFFER_BYTES {
        return Err(RenderError::InvalidDimensions {
            width: logical_width,
            height: logical_height,
            scale,
        });
    }
    Ok((phys_w, phys_h))
}

/// Core render-target seam between pure `owo-mux` scene state and output devices.
pub trait MuxRenderTarget {
    fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError>;
    fn backend_name(&self) -> &str;
}

/// Data-only render output produced by a [`MuxSlotBridge`] for one UI slot.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotDescriptor {
    pub slot_id: String,
    pub bounds: LayoutRect,
    pub pack_rev: u64,
    pub chrome_style: ChromeStyle,
    pub frame_seq: u64,
    pub quads: Vec<SceneQuad>,
    pub sprites: Vec<SceneSprite>,
}

/// Display-only bridge seam connecting `owo-mux` slots to Wave 5/6 `SlotCanvas` / `AtlasCache`.
///
/// Base `OwO Mux` ships strictly minimal (`0` embedded pixel assets) using [`BoringSlotBridge`].
pub trait MuxSlotBridge: Send {
    fn slot_id(&self) -> &str;

    /// Returns `Ok(None)` when no habitat slot layer is active (`!habitat_active`).
    fn sync_frame(
        &mut self,
        now_ms: u64,
        habitat_active: bool,
    ) -> Result<Option<SlotDescriptor>, RenderError>;

    fn on_pack_rev(&mut self, _pack_rev: u64) {}
}

/// Default 100% minimal no-op [`MuxSlotBridge`] shipping zero pixel assets.
#[derive(Debug, Default, Clone, Copy)]
pub struct BoringSlotBridge;

impl MuxSlotBridge for BoringSlotBridge {
    fn slot_id(&self) -> &str {
        "status_strip"
    }

    fn sync_frame(
        &mut self,
        _now_ms: u64,
        _habitat_active: bool,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
mod macos_activation {
    use std::ffi::{c_char, c_void, CStr};
    use std::ptr::NonNull;
    use std::sync::OnceLock;

    use super::{ActivationPolicy, RenderError};

    const NS_APPLICATION_ACTIVATION_POLICY_PROHIBITED: isize = 2;

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_autoreleasePoolPush() -> Option<NonNull<c_void>>;
        fn objc_autoreleasePoolPop(pool: NonNull<c_void>);
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_msgSend();
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    macro_rules! msg_send {
        ($target:expr, $sel:expr $(, ($arg:expr, $arg_ty:ty))* => $ret:ty) => {{
            let f: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>
                $(, $arg_ty)*
            ) -> $ret = std::mem::transmute(objc_msgSend as *const c_void);
            f($target, $sel $(, $arg)*)
        }};
    }

    struct AutoreleasePool {
        token: Option<NonNull<c_void>>,
    }

    impl AutoreleasePool {
        fn push() -> Self {
            // SAFETY: Paired with `objc_autoreleasePoolPop` on drop in LIFO stack order.
            Self {
                token: unsafe { objc_autoreleasePoolPush() },
            }
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            if let Some(token) = self.token.take() {
                // SAFETY: `token` came from `objc_autoreleasePoolPush` on this thread.
                unsafe { objc_autoreleasePoolPop(token) };
            }
        }
    }

    fn get_class(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: `name` is a valid NUL-terminated C string.
        unsafe { objc_getClass(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C class '{}' not found",
                name.to_string_lossy()
            ))
        })
    }

    fn get_sel(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: `name` is a valid NUL-terminated C string.
        unsafe { sel_registerName(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C selector '{}' registration failed",
                name.to_string_lossy()
            ))
        })
    }

    /// Enforces `NSApplicationActivationPolicyProhibited` once per process (zero dock icon,
    /// zero window, zero focus steal) and verifies the active policy equals `Prohibited`.
    ///
    /// Note: Production binaries should call this on the main thread before spawning workers.
    pub fn ensure_prohibited_activation_policy() -> Result<ActivationPolicy, RenderError> {
        static POLICY: OnceLock<Result<ActivationPolicy, String>> = OnceLock::new();
        let cached = POLICY.get_or_init(|| {
            let _pool = AutoreleasePool::push();
            let cls = get_class(c"NSApplication").map_err(|e| e.to_string())?;
            let sel_shared = get_sel(c"sharedApplication").map_err(|e| e.to_string())?;
            let sel_set = get_sel(c"setActivationPolicy:").map_err(|e| e.to_string())?;
            let sel_get = get_sel(c"activationPolicy").map_err(|e| e.to_string())?;

            // SAFETY: `+[NSApplication sharedApplication]` returns the singleton `NSApplication*`.
            let app = unsafe { msg_send!(cls, sel_shared => Option<NonNull<c_void>>) }
                .ok_or_else(|| "NSApplication.sharedApplication returned nil".to_owned())?;

            // SAFETY: `app` is the valid `NSApplication` singleton.
            let _ok: i8 = unsafe {
                msg_send!(app, sel_set, (NS_APPLICATION_ACTIVATION_POLICY_PROHIBITED, isize) => i8)
            };
            // SAFETY: `app` is the valid `NSApplication` singleton.
            let active = unsafe { msg_send!(app, sel_get => isize) };
            if active != NS_APPLICATION_ACTIVATION_POLICY_PROHIBITED {
                return Err(format!(
                    "expected NSApplicationActivationPolicyProhibited (2), observed {active}"
                ));
            }
            Ok(ActivationPolicy::Prohibited)
        });

        match cached {
            Ok(policy) => Ok(*policy),
            Err(msg) => Err(RenderError::ActivationPolicyFailed(msg.clone())),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod macos_activation {
    use super::{ActivationPolicy, RenderError};

    pub fn ensure_prohibited_activation_policy() -> Result<ActivationPolicy, RenderError> {
        Err(RenderError::MetalUnavailable(
            "NSApplicationActivationPolicyProhibited requires macOS".into(),
        ))
    }
}

pub use macos_activation::ensure_prohibited_activation_policy;

/// Compatibility alias routing legacy `MetalOffscreenTarget` callers to the unified
/// [`crate::metal_renderer::MetalSceneRenderer`] GPU pipeline (`A4.4`).
pub type MetalOffscreenTarget = crate::metal_renderer::MetalSceneRenderer;

/// Classification for terminal characters routed to pixel-snapped procedural 2D sprites
/// cached in the shared `R8Unorm` glyph atlas versus flowing natively to CoreText.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphFallback {
    /// Character should be rendered directly by the font rasterizer.
    Native,
    /// Character is rasterized as a pixel-snapped 2D procedural sprite cached in the `R8Unorm`
    /// glyph atlas (zero `SceneQuad` emission).
    ProceduralSprite,
    /// Legacy variant retained for source compatibility; `classify_glyph_fallback` never emits it.
    RenderedQuads,
    /// Legacy variant retained for source compatibility; `classify_glyph_fallback` never emits it.
    Substitute(char),
}

/// Returns `true` when `ch` is rasterized by the pixel-snapped procedural 2D sprite engine
/// (`Box Drawing`, `Block Elements`, `Braille`, `Powerline` separators/caps, and
/// `Legacy Computing` sextants/mosaics).
#[must_use]
pub const fn is_procedural_sprite_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x2500..=0x259F
            | 0x2800..=0x28FF
            | 0xE0B0..=0xE0BF
            | 0x1FB00..=0x1FB92
            | 0x1FB94..=0x1FBAF
            | 0x1FBF0..=0x1FBF9
    )
}

/// Classifies whether `ch` is rendered as a pixel-snapped procedural sprite in the glyph atlas
/// or flows natively to CoreText font shaping/fallback.
///
/// Box Drawing (`U+2500..=U+257F`), Block Elements (`U+2580..=U+259F`), Braille
/// (`U+2800..=U+28FF`), Powerline separators/caps (`U+E0B0..=U+E0BF`), and Legacy Computing
/// sextants/mosaics (`U+1FB00..=U+1FBAF`, `U+1FBF0..=U+1FBF9`) render gap-free directly in the
/// `R8Unorm` glyph atlas with zero `SceneQuad` instances. Nerd Font / non-separator PUA icons
/// (`U+E0A0..=U+E0A3`, `U+F000..=U+F8FF`, `U+F0000..=U+10FFFD`) continue to flow natively to
/// CoreText font fallback.
#[must_use]
pub const fn classify_glyph_fallback(ch: char) -> GlyphFallback {
    if is_procedural_sprite_char(ch) {
        GlyphFallback::ProceduralSprite
    } else {
        GlyphFallback::Native
    }
}

/// Tight-cropped `R8Unorm` alpha mask emitted by [`rasterize_procedural_sprite`], anchored to
/// the exact physical-pixel cell rectangle `(cell_x0, cell_y0)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProceduralSpriteMask {
    pub width: u32,
    pub height: u32,
    /// Horizontal offset from `cell_x0` in physical pixels (`>= 0`).
    pub crop_x: i32,
    /// Vertical offset from `cell_y0` in physical pixels (`>= 0`).
    pub crop_y: i32,
    /// Tightly packed `width * height` `R8Unorm` alpha coverage bytes (`0..=255`).
    pub alpha: Vec<u8>,
}

/// Maximum single-axis dimension for a procedural sprite bitmap (fits well inside `2048x2048` atlas).
const MAX_PROCEDURAL_SPRITE_DIM: u32 = 512;

/// Stroke style for each cardinal arm of a box-drawing glyph (`0=none, 1=light, 2=heavy, 3=double`).
const fn box_drawing_arms(ch: char) -> Option<(u8, u8, u8, u8)> {
    // `(left, right, up, down)`
    Some(match ch {
        '─' => (1, 1, 0, 0),
        '━' => (2, 2, 0, 0),
        '│' => (0, 0, 1, 1),
        '┃' => (0, 0, 2, 2),
        '┌' => (0, 1, 0, 1),
        '┍' => (0, 2, 0, 1),
        '┎' => (0, 1, 0, 2),
        '┏' => (0, 2, 0, 2),
        '┐' => (1, 0, 0, 1),
        '┑' => (2, 0, 0, 1),
        '┒' => (1, 0, 0, 2),
        '┓' => (2, 0, 0, 2),
        '└' => (0, 1, 1, 0),
        '┕' => (0, 2, 1, 0),
        '┖' => (0, 1, 2, 0),
        '┗' => (0, 2, 2, 0),
        '┘' => (1, 0, 1, 0),
        '┙' => (2, 0, 1, 0),
        '┚' => (1, 0, 2, 0),
        '┛' => (2, 0, 2, 0),
        '├' => (0, 1, 1, 1),
        '┝' => (0, 2, 1, 1),
        '┞' => (0, 1, 2, 1),
        '┟' => (0, 1, 1, 2),
        '┠' => (0, 1, 2, 2),
        '┡' => (0, 2, 2, 1),
        '┢' => (0, 2, 1, 2),
        '┣' => (0, 2, 2, 2),
        '┤' => (1, 0, 1, 1),
        '┥' => (2, 0, 1, 1),
        '┦' => (1, 0, 2, 1),
        '┧' => (1, 0, 1, 2),
        '┨' => (1, 0, 2, 2),
        '┩' => (2, 0, 2, 1),
        '┪' => (2, 0, 1, 2),
        '┫' => (2, 0, 2, 2),
        '┬' => (1, 1, 0, 1),
        '┭' => (2, 1, 0, 1),
        '┮' => (1, 2, 0, 1),
        '┯' => (2, 2, 0, 1),
        '┰' => (1, 1, 0, 2),
        '┱' => (2, 1, 0, 2),
        '┲' => (1, 2, 0, 2),
        '┳' => (2, 2, 0, 2),
        '┴' => (1, 1, 1, 0),
        '┵' => (2, 1, 1, 0),
        '┶' => (1, 2, 1, 0),
        '┷' => (2, 2, 1, 0),
        '┸' => (1, 1, 2, 0),
        '┹' => (2, 1, 2, 0),
        '┺' => (1, 2, 2, 0),
        '┻' => (2, 2, 2, 0),
        '┼' => (1, 1, 1, 1),
        '┽' => (2, 1, 1, 1),
        '┾' => (1, 2, 1, 1),
        '┿' => (2, 2, 1, 1),
        '╀' => (1, 1, 2, 1),
        '╁' => (1, 1, 1, 2),
        '╂' => (1, 1, 2, 2),
        '╃' => (2, 1, 2, 1),
        '╄' => (1, 2, 2, 1),
        '╅' => (2, 1, 1, 2),
        '╆' => (1, 2, 1, 2),
        '╇' => (2, 2, 2, 1),
        '╈' => (2, 2, 1, 2),
        '╉' => (2, 1, 2, 2),
        '╊' => (1, 2, 2, 2),
        '╋' => (2, 2, 2, 2),
        '═' => (3, 3, 0, 0),
        '║' => (0, 0, 3, 3),
        '╒' => (0, 3, 0, 1),
        '╓' => (0, 1, 0, 3),
        '╔' => (0, 3, 0, 3),
        '╕' => (3, 0, 0, 1),
        '╖' => (1, 0, 0, 3),
        '╗' => (3, 0, 0, 3),
        '╘' => (0, 3, 1, 0),
        '╙' => (0, 1, 3, 0),
        '╚' => (0, 3, 3, 0),
        '╛' => (3, 0, 1, 0),
        '╜' => (1, 0, 3, 0),
        '╝' => (3, 0, 3, 0),
        '╞' => (0, 3, 1, 1),
        '╟' => (0, 1, 3, 3),
        '╠' => (0, 3, 3, 3),
        '╡' => (3, 0, 1, 1),
        '╢' => (1, 0, 3, 3),
        '╣' => (3, 0, 3, 3),
        '╤' => (3, 3, 0, 1),
        '╥' => (1, 1, 0, 3),
        '╦' => (3, 3, 0, 3),
        '╧' => (3, 3, 1, 0),
        '╨' => (1, 1, 3, 0),
        '╩' => (3, 3, 3, 0),
        '╪' => (3, 3, 1, 1),
        '╫' => (1, 1, 3, 3),
        '╬' => (3, 3, 3, 3),
        '╴' => (1, 0, 0, 0),
        '╵' => (0, 0, 1, 0),
        '╶' => (0, 1, 0, 0),
        '╷' => (0, 0, 0, 1),
        '╸' => (2, 0, 0, 0),
        '╹' => (0, 0, 2, 0),
        '╺' => (0, 2, 0, 0),
        '╻' => (0, 0, 0, 2),
        '╼' => (1, 2, 0, 0),
        '╽' => (0, 0, 1, 2),
        '╾' => (2, 1, 0, 0),
        '╿' => (0, 0, 2, 1),
        _ => return None,
    })
}

struct SpriteCanvas {
    w: usize,
    h: usize,
    buf: Vec<u8>,
}

impl SpriteCanvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            buf: vec![0u8; w.saturating_mul(h)],
        }
    }

    #[inline]
    fn set_max(&mut self, x: i32, y: i32, alpha: u8) {
        if alpha == 0 || x < 0 || y < 0 {
            return;
        }
        let (xu, yu) = (x as usize, y as usize);
        if xu < self.w && yu < self.h {
            let idx = yu * self.w + xu;
            if alpha > self.buf[idx] {
                self.buf[idx] = alpha;
            }
        }
    }

    fn fill_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let rx0 = x0.clamp(0, self.w as i32) as usize;
        let ry0 = y0.clamp(0, self.h as i32) as usize;
        let rx1 = x1.clamp(0, self.w as i32) as usize;
        let ry1 = y1.clamp(0, self.h as i32) as usize;
        if rx1 <= rx0 || ry1 <= ry0 {
            return;
        }
        for y in ry0..ry1 {
            self.buf[y * self.w + rx0..y * self.w + rx1].fill(255);
        }
    }

    fn draw_aa_segment(&mut self, x0: f64, y0: f64, x1: f64, y1: f64, thickness: f64) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;
        let half_t = (thickness * 0.5).max(0.5);
        for py in 0..self.h {
            let cy = (py as f64) + 0.5;
            for px in 0..self.w {
                let cx = (px as f64) + 0.5;
                let dist = if len_sq <= 1e-9 {
                    (cx - x0).hypot(cy - y0)
                } else {
                    let t = (((cx - x0) * dx + (cy - y0) * dy) / len_sq).clamp(0.0, 1.0);
                    (cx - (x0 + t * dx)).hypot(cy - (y0 + t * dy))
                };
                let cov = (half_t + 0.5 - dist).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u8;
                self.set_max(px as i32, py as i32, a);
            }
        }
    }

    /// Renders a filled polygon using 4x4 supersampling so diagonal/curved Powerline and
    /// Legacy Computing mosaic edges are crisp and free of seam gaps.
    fn fill_half_space(&mut self, inside: impl Fn(f64, f64) -> bool) {
        const OFFSETS: [f64; 4] = [0.125, 0.375, 0.625, 0.875];
        for py in 0..self.h {
            for px in 0..self.w {
                let mut hits = 0u32;
                for &oy in &OFFSETS {
                    let sy = (py as f64) + oy;
                    for &ox in &OFFSETS {
                        if inside((px as f64) + ox, sy) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let a = ((hits * 255 + 8) / 16).min(255) as u8;
                    self.set_max(px as i32, py as i32, a);
                }
            }
        }
    }

    fn finish_cropped(self) -> ProceduralSpriteMask {
        let mut min_x = self.w;
        let mut min_y = self.h;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        for y in 0..self.h {
            let row = &self.buf[y * self.w..(y + 1) * self.w];
            for (x, &a) in row.iter().enumerate() {
                if a > 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x + 1);
                    max_y = max_y.max(y + 1);
                }
            }
        }
        if max_x <= min_x || max_y <= min_y {
            return ProceduralSpriteMask {
                width: 0,
                height: 0,
                crop_x: 0,
                crop_y: 0,
                alpha: Vec::new(),
            };
        }
        let cw = max_x - min_x;
        let ch = max_y - min_y;
        let mut alpha = Vec::with_capacity(cw * ch);
        for y in min_y..max_y {
            alpha.extend_from_slice(&self.buf[y * self.w + min_x..y * self.w + max_x]);
        }
        ProceduralSpriteMask {
            width: cw as u32,
            height: ch as u32,
            crop_x: min_x as i32,
            crop_y: min_y as i32,
            alpha,
        }
    }
}

fn draw_box_drawing_sprite(canvas: &mut SpriteCanvas, ch: char) {
    let w = canvas.w as i32;
    let h = canvas.h as i32;
    let wf = canvas.w as f64;
    let hf = canvas.h as f64;
    let t_l = (wf / 8.0).round().max(1.0) as i32;
    let t_h = (t_l * 2).min((w / 2).max(1)).max(t_l + 1);
    let cx0 = (w - t_l) / 2;
    let cx1 = cx0 + t_l;
    let cy0 = (h - t_l) / 2;
    let cy1 = cy0 + t_l;
    let hcx0 = (w - t_h) / 2;
    let hcx1 = hcx0 + t_h;
    let hcy0 = (h - t_h) / 2;
    let hcy1 = hcy0 + t_h;

    // 1. Anti-aliased diagonals (`╱`, `╲`, `╳`).
    if matches!(ch, '╱' | '╲' | '╳') {
        let thickness = f64::from(t_l);
        if matches!(ch, '╱' | '╳') {
            canvas.draw_aa_segment(0.0, hf, wf, 0.0, thickness);
        }
        if matches!(ch, '╲' | '╳') {
            canvas.draw_aa_segment(0.0, 0.0, wf, hf, thickness);
        }
        return;
    }

    // 2. Smooth anti-aliased rounded corners (`╭`, `╮`, `╰`, `╯`).
    if matches!(ch, '╭' | '╮' | '╰' | '╯') {
        let cx_mid = f64::from(cx0 + cx1) * 0.5;
        let cy_mid = f64::from(cy0 + cy1) * 0.5;
        let half_t = f64::from(t_l) * 0.5;
        let r = (wf - cx_mid)
            .min(hf - cy_mid)
            .min(cx_mid)
            .min(cy_mid)
            .max(1.0);
        let (right_arm, down_arm) = match ch {
            '╭' => (true, true),
            '╮' => (false, true),
            '╰' => (true, false),
            _ => (false, false),
        };
        let ox = if right_arm { cx_mid + r } else { cx_mid - r };
        let oy = if down_arm { cy_mid + r } else { cy_mid - r };
        for py in 0..canvas.h {
            let y = (py as f64) + 0.5;
            for px in 0..canvas.w {
                let x = (px as f64) + 0.5;
                let in_x_quad = if right_arm { x <= ox } else { x >= ox };
                let in_y_quad = if down_arm { y <= oy } else { y >= oy };
                let dist = if in_x_quad && in_y_quad {
                    ((x - ox).hypot(y - oy) - r).abs()
                } else if !in_x_quad && in_y_quad {
                    (y - cy_mid).abs()
                } else if in_x_quad && !in_y_quad {
                    (x - cx_mid).abs()
                } else {
                    f64::INFINITY
                };
                if dist.is_finite() {
                    let cov = (half_t + 0.5 - dist).clamp(0.0, 1.0);
                    let a = (cov * 255.0).round() as u8;
                    canvas.set_max(px as i32, py as i32, a);
                }
            }
        }
        return;
    }

    // 3. Real dashed/dotted lines (`╌╍┄┅┈┉╎╏┆┇┊┋`).
    let dash_spec: Option<(bool, usize, bool)> = match ch {
        '╌' => Some((true, 2, false)),
        '╍' => Some((true, 2, true)),
        '┄' => Some((true, 3, false)),
        '┅' => Some((true, 3, true)),
        '┈' => Some((true, 4, false)),
        '┉' => Some((true, 4, true)),
        '╎' => Some((false, 2, false)),
        '╏' => Some((false, 2, true)),
        '┆' => Some((false, 3, false)),
        '┇' => Some((false, 3, true)),
        '┊' => Some((false, 4, false)),
        '┋' => Some((false, 4, true)),
        _ => None,
    };
    if let Some((horiz, count, heavy)) = dash_spec {
        if horiz {
            let (y0, y1) = if heavy { (hcy0, hcy1) } else { (cy0, cy1) };
            let n = count as i32;
            let gap = ((w / (n * 2)).max(1)).min((w - n).max(1) / n.max(1)).max(1);
            let dash_w = ((w - gap * n) / n).max(1);
            let step = (dash_w + gap).max(2);
            let start_off = ((w - (n * step - gap)) / 2).max(0);
            for i in 0..n {
                let x0 = start_off + i * step;
                if x0 < w {
                    canvas.fill_rect(x0, y0, (x0 + dash_w).min(w), y1);
                }
            }
        } else {
            let (x0, x1) = if heavy { (hcx0, hcx1) } else { (cx0, cx1) };
            let n = count as i32;
            let gap = ((h / (n * 3)).max(1)).min((h - n).max(1) / n.max(1)).max(1);
            let dash_h = ((h - gap * n) / n).max(1);
            let step = (dash_h + gap).max(2);
            let start_off = ((h - (n * step - gap)) / 2).max(0);
            for i in 0..n {
                let y0 = start_off + i * step;
                if y0 < h {
                    canvas.fill_rect(x0, y0, x1, (y0 + dash_h).min(h));
                }
            }
        }
        return;
    }

    // 4. Standard light/heavy/double straight arms and junctions.
    let Some((left, right, up, down)) = box_drawing_arms(ch) else {
        canvas.fill_rect(0, cy0, w, cy1);
        return;
    };

    let d_gap = t_l.max(1);
    let dy_top = ((h - (t_l * 2 + d_gap)) / 2).max(0);
    let dy_bot = (dy_top + t_l + d_gap).min(h - t_l).max(0);
    let dx_left = ((w - (t_l * 2 + d_gap)) / 2).max(0);
    let dx_right = (dx_left + t_l + d_gap).min(w - t_l).max(0);

    // Center extent used by single/heavy arms to join cleanly with perpendicular arms.
    let v_span_l = if up == 3 || down == 3 {
        dx_left
    } else if up == 2 || down == 2 {
        hcx0
    } else {
        cx0
    };
    let v_span_r = if up == 3 || down == 3 {
        dx_right + t_l
    } else if up == 2 || down == 2 {
        hcx1
    } else {
        cx1
    };
    let h_span_t = if left == 3 || right == 3 {
        dy_top
    } else if left == 2 || right == 2 {
        hcy0
    } else {
        cy0
    };
    let h_span_b = if left == 3 || right == 3 {
        dy_bot + t_l
    } else if left == 2 || right == 2 {
        hcy1
    } else {
        cy1
    };

    if left == 3 {
        let end_top = if up == 3 {
            dx_left + t_l
        } else if right == 3 {
            cx1
        } else if down == 3 {
            dx_right + t_l
        } else {
            v_span_r
        };
        let end_bot = if down == 3 {
            dx_left + t_l
        } else if right == 3 {
            cx1
        } else if up == 3 {
            dx_right + t_l
        } else {
            v_span_r
        };
        canvas.fill_rect(0, dy_top, end_top, dy_top + t_l);
        canvas.fill_rect(0, dy_bot, end_bot, dy_bot + t_l);
    } else if left > 0 {
        let (y0, y1) = if left == 2 { (hcy0, hcy1) } else { (cy0, cy1) };
        let x1 = if right == 0 { v_span_r } else { cx1 };
        canvas.fill_rect(0, y0, x1, y1);
    }

    if right == 3 {
        let start_top = if up == 3 {
            dx_right
        } else if left == 3 {
            cx0
        } else if down == 3 {
            dx_left
        } else {
            v_span_l
        };
        let start_bot = if down == 3 {
            dx_right
        } else if left == 3 {
            cx0
        } else if up == 3 {
            dx_left
        } else {
            v_span_l
        };
        canvas.fill_rect(start_top, dy_top, w, dy_top + t_l);
        canvas.fill_rect(start_bot, dy_bot, w, dy_bot + t_l);
    } else if right > 0 {
        let (y0, y1) = if right == 2 { (hcy0, hcy1) } else { (cy0, cy1) };
        let x0 = if left == 0 { v_span_l } else { cx0 };
        canvas.fill_rect(x0, y0, w, y1);
    }

    if up == 3 {
        let end_l = if left == 3 {
            dy_top + t_l
        } else if down == 3 {
            cy1
        } else if right == 3 {
            dy_bot + t_l
        } else {
            h_span_b
        };
        let end_r = if right == 3 {
            dy_top + t_l
        } else if down == 3 {
            cy1
        } else if left == 3 {
            dy_bot + t_l
        } else {
            h_span_b
        };
        canvas.fill_rect(dx_left, 0, dx_left + t_l, end_l);
        canvas.fill_rect(dx_right, 0, dx_right + t_l, end_r);
    } else if up > 0 {
        let (x0, x1) = if up == 2 { (hcx0, hcx1) } else { (cx0, cx1) };
        let y1 = if down == 0 { h_span_b } else { cy1 };
        canvas.fill_rect(x0, 0, x1, y1);
    }

    if down == 3 {
        let start_l = if left == 3 {
            dy_bot
        } else if up == 3 {
            cy0
        } else if right == 3 {
            dy_top
        } else {
            h_span_t
        };
        let start_r = if right == 3 {
            dy_bot
        } else if up == 3 {
            cy0
        } else if left == 3 {
            dy_top
        } else {
            h_span_t
        };
        canvas.fill_rect(dx_left, start_l, dx_left + t_l, h);
        canvas.fill_rect(dx_right, start_r, dx_right + t_l, h);
    } else if down > 0 {
        let (x0, x1) = if down == 2 { (hcx0, hcx1) } else { (cx0, cx1) };
        let y0 = if up == 0 { h_span_t } else { cy0 };
        canvas.fill_rect(x0, y0, x1, h);
    }
}

fn draw_block_element_sprite(canvas: &mut SpriteCanvas, ch: char) {
    let cp = ch as u32;
    let w = canvas.w as i32;
    let h = canvas.h as i32;
    let hw = w / 2;
    let hh = h / 2;
    match cp {
        0x2580 => canvas.fill_rect(0, 0, w, hh),
        0x2581..=0x2588 => {
            let k = (cp - 0x2580) as i32;
            let bar_h = ((k * h + 4) / 8).clamp(1, h);
            canvas.fill_rect(0, h - bar_h, w, h);
        }
        0x2589..=0x258F => {
            let k = (0x2590 - cp) as i32;
            let bar_w = ((k * w + 4) / 8).clamp(1, w);
            canvas.fill_rect(0, 0, bar_w, h);
        }
        0x2590 => canvas.fill_rect(hw, 0, w, h),
        // Crisp pixel-snapped stippled shades (`░` 25%, `▒` 50%, `▓` 75%).
        0x2591..=0x2593 => {
            let d = ((canvas.w as f64) / 8.0).round().max(1.0) as usize;
            for py in 0..canvas.h {
                let gy = py / d;
                for px in 0..canvas.w {
                    let gx = px / d;
                    let on = match cp {
                        0x2591 => gx.is_multiple_of(2) && gy.is_multiple_of(2),
                        0x2592 => (gx + gy).is_multiple_of(2),
                        _ => !((gx % 2 == 1) && (gy % 2 == 1)),
                    };
                    if on {
                        canvas.set_max(px as i32, py as i32, 255);
                    }
                }
            }
        }
        0x2594 => {
            let bar_h = ((h + 4) / 8).clamp(1, h);
            canvas.fill_rect(0, 0, w, bar_h);
        }
        0x2595 => {
            let bar_w = ((w + 4) / 8).clamp(1, w);
            canvas.fill_rect(w - bar_w, 0, w, h);
        }
        0x2596..=0x259F => {
            // Bitmask: bit0=UL, bit1=UR, bit2=LL, bit3=LR
            let mask: u8 = match cp {
                0x2596 => 0b0100,
                0x2597 => 0b1000,
                0x2598 => 0b0001,
                0x2599 => 0b1101,
                0x259A => 0b1001,
                0x259B => 0b0111,
                0x259C => 0b1011,
                0x259D => 0b0010,
                0x259E => 0b0110,
                _ => 0b1110,
            };
            if (mask & 0b0001) != 0 {
                canvas.fill_rect(0, 0, hw, hh);
            }
            if (mask & 0b0010) != 0 {
                canvas.fill_rect(hw, 0, w, hh);
            }
            if (mask & 0b0100) != 0 {
                canvas.fill_rect(0, hh, hw, h);
            }
            if (mask & 0b1000) != 0 {
                canvas.fill_rect(hw, hh, w, h);
            }
        }
        _ => {}
    }
}

fn draw_braille_sprite(canvas: &mut SpriteCanvas, ch: char) {
    let bits = (ch as u32).saturating_sub(0x2800);
    if bits == 0 {
        return;
    }
    let w = canvas.w as i32;
    let h = canvas.h as i32;
    // Keep crisp horizontal breathing room both between the two columns and across adjacent cells.
    let dw = (w / 4).max(1);
    let inner_gap = (w / 4).max(1);
    let x0 = ((w - dw * 2 - inner_gap) / 2).max(0);
    let x1 = (x0 + dw + inner_gap).min((w - dw).max(0));
    let max_dh = ((h - 4) / 4).clamp(1, (h / 4).max(1));
    let dh = dw.min(max_dh).max(1);

    let dot_map: [(u32, usize, usize); 8] = [
        (0, 0, 0),
        (1, 0, 1),
        (2, 0, 2),
        (6, 0, 3),
        (3, 1, 0),
        (4, 1, 1),
        (5, 1, 2),
        (7, 1, 3),
    ];
    for (bit, col, row) in dot_map {
        if (bits & (1 << bit)) != 0 {
            let bx = if col == 0 { x0 } else { x1 };
            let cy = (((2 * row as i32 + 1) * h) / 8).clamp(0, h - 1);
            let by = (cy - dh / 2).clamp(0, (h - dh).max(0));
            canvas.fill_rect(bx, by, (bx + dw).min(w), (by + dh).min(h));
        }
    }
}

fn draw_powerline_sprite(canvas: &mut SpriteCanvas, ch: char) {
    let wf = canvas.w as f64;
    let hf = canvas.h as f64;
    let half_h = hf * 0.5;
    let t = (wf / 8.0).round().max(1.0);
    match ch as u32 {
        // `` solid right triangle
        0xE0B0 => canvas.fill_half_space(|x, y| {
            let norm_y = ((y - half_h).abs() / half_h.max(1e-6)).clamp(0.0, 1.0);
            x <= wf * (1.0 - norm_y)
        }),
        // `` thin right chevron
        0xE0B1 => {
            canvas.draw_aa_segment(0.0, 0.0, wf, half_h, t);
            canvas.draw_aa_segment(wf, half_h, 0.0, hf, t);
        }
        // `` solid left triangle
        0xE0B2 => canvas.fill_half_space(|x, y| {
            let norm_y = ((y - half_h).abs() / half_h.max(1e-6)).clamp(0.0, 1.0);
            x >= wf * norm_y
        }),
        // `` thin left chevron
        0xE0B3 => {
            canvas.draw_aa_segment(wf, 0.0, 0.0, half_h, t);
            canvas.draw_aa_segment(0.0, half_h, wf, hf, t);
        }
        // `` solid right rounded cap
        0xE0B4 => canvas.fill_half_space(|x, y| {
            let nx = x / wf.max(1e-6);
            let ny = (y - half_h) / half_h.max(1e-6);
            nx * nx + ny * ny <= 1.0
        }),
        // `` solid left rounded cap
        0xE0B6 => canvas.fill_half_space(|x, y| {
            let nx = (wf - x) / wf.max(1e-6);
            let ny = (y - half_h) / half_h.max(1e-6);
            nx * nx + ny * ny <= 1.0
        }),
        // `` thin right / `` thin left rounded arc
        0xE0B5 | 0xE0B7 => {
            let from_right = (ch as u32) == 0xE0B7;
            let half_t = t * 0.5;
            let inv_rx = 1.0 / (wf - half_t).max(1.0);
            let inv_ry = 1.0 / (half_h - half_t).max(1.0);
            for py in 0..canvas.h {
                let y = (py as f64) + 0.5;
                let ny = (y - half_h) * inv_ry;
                for px in 0..canvas.w {
                    let x = (px as f64) + 0.5;
                    let nx = (if from_right { wf - x } else { x }) * inv_rx;
                    let radial = (nx * nx + ny * ny).sqrt();
                    let grad = (nx * inv_rx).hypot(ny * inv_ry).max(1e-6);
                    let dist = (radial - 1.0).abs() * radial / grad;
                    let cov = (half_t + 0.5 - dist).clamp(0.0, 1.0);
                    canvas.set_max(px as i32, py as i32, (cov * 255.0).round() as u8);
                }
            }
        }
        // Extra Powerline diagonal triangles & separators (`..`).
        0xE0B8 => canvas.fill_half_space(|x, y| x / wf <= y / hf),
        0xE0B9 => canvas.draw_aa_segment(0.0, 0.0, wf, hf, t),
        0xE0BA => canvas.fill_half_space(|x, y| x / wf + y / hf >= 1.0),
        0xE0BB => canvas.draw_aa_segment(0.0, hf, wf, 0.0, t),
        0xE0BC => canvas.fill_half_space(|x, y| x / wf + y / hf <= 1.0),
        0xE0BD => canvas.draw_aa_segment(0.0, hf, wf, 0.0, t),
        0xE0BE => canvas.fill_half_space(|x, y| x / wf >= y / hf),
        0xE0BF => canvas.draw_aa_segment(0.0, 0.0, wf, hf, t),
        _ => {}
    }
}

fn draw_legacy_computing_sprite(canvas: &mut SpriteCanvas, ch: char) {
    let cp = ch as u32;
    let w = canvas.w as i32;
    let h = canvas.h as i32;
    let wf = canvas.w as f64;
    let hf = canvas.h as f64;
    let t = (wf / 8.0).round().max(1.0);

    // 1. All 60 Unicode 13.0 Block Sextants (`U+1FB00..=U+1FB3B`).
    if (0x1FB00..=0x1FB3B).contains(&cp) {
        let mut mask = (cp - 0x1FB00) + 1;
        if mask >= 21 {
            mask += 1;
        }
        if mask >= 42 {
            mask += 1;
        }
        let xs = [0, w / 2, w];
        let ys = [0, h / 3, (2 * h) / 3, h];
        for row in 0..3usize {
            for col in 0..2usize {
                let bit = row * 2 + col;
                if (mask & (1 << bit)) != 0 {
                    canvas.fill_rect(xs[col], ys[row], xs[col + 1], ys[row + 1]);
                }
            }
        }
        return;
    }

    // 2. Smooth mosaic diagonal wedges/triangles (`U+1FB3C..=U+1FB6F`).
    if (0x1FB3C..=0x1FB6F).contains(&cp) {
        let fill_line = |c: &mut SpriteCanvas, x0: f64, y0: f64, x1: f64, y1: f64, flip: bool| {
            let dx = x1 - x0;
            let dy = y1 - y0;
            c.fill_half_space(|x, y| {
                let cross = dx * (y - y0) - dy * (x - x0);
                if flip { cross <= 0.0 } else { cross >= 0.0 }
            });
        };
        let third = hf / 3.0;
        let two_third = (2.0 * hf) / 3.0;
        let half_w = wf * 0.5;
        let half_h = hf * 0.5;
        match cp {
            0x1FB3C => fill_line(canvas, 0.0, two_third, half_w, hf, false),
            0x1FB3D => fill_line(canvas, 0.0, two_third, wf, hf, false),
            0x1FB3E => fill_line(canvas, 0.0, third, half_w, hf, false),
            0x1FB3F => fill_line(canvas, 0.0, third, wf, hf, false),
            0x1FB40 => fill_line(canvas, 0.0, 0.0, half_w, hf, false),
            0x1FB41 => fill_line(canvas, 0.0, two_third, half_w, 0.0, false),
            0x1FB42 => fill_line(canvas, 0.0, two_third, wf, 0.0, false),
            0x1FB43 => fill_line(canvas, 0.0, third, half_w, 0.0, false),
            0x1FB44 => fill_line(canvas, 0.0, third, wf, 0.0, false),
            0x1FB45 => fill_line(canvas, 0.0, hf, half_w, 0.0, false),
            0x1FB46 => fill_line(canvas, 0.0, two_third, wf, third, false),
            0x1FB47 => fill_line(canvas, half_w, hf, wf, two_third, false),
            0x1FB48 => fill_line(canvas, 0.0, hf, wf, two_third, false),
            0x1FB49 => fill_line(canvas, half_w, hf, wf, third, false),
            0x1FB4A => fill_line(canvas, 0.0, hf, wf, third, false),
            0x1FB4B => fill_line(canvas, half_w, hf, wf, 0.0, false),
            0x1FB4C => fill_line(canvas, half_w, 0.0, wf, two_third, false),
            0x1FB4D => fill_line(canvas, 0.0, 0.0, wf, two_third, false),
            0x1FB4E => fill_line(canvas, half_w, 0.0, wf, third, false),
            0x1FB4F => fill_line(canvas, 0.0, 0.0, wf, third, false),
            0x1FB50 => fill_line(canvas, half_w, 0.0, wf, hf, false),
            0x1FB51 => fill_line(canvas, 0.0, third, wf, two_third, false),
            0x1FB52..=0x1FB67 => {
                // Upper/inverted counterparts of `1FB3C..=1FB51`.
                let base = cp - 0x1FB52 + 0x1FB3C;
                let mut tmp = SpriteCanvas::new(canvas.w, canvas.h);
                if let Some(base_ch) = char::from_u32(base) {
                    draw_legacy_computing_sprite(&mut tmp, base_ch);
                }
                for (dst, &src) in canvas.buf.iter_mut().zip(tmp.buf.iter()) {
                    *dst = 255 - src;
                }
            }
            // Three-quarters triangular blocks (`U+1FB68..=U+1FB6B`: complements of 1/4 triangles).
            0x1FB68 => canvas.fill_half_space(|x, y| !(x / wf <= y / hf && x / wf + y / hf <= 1.0)),
            0x1FB69 => canvas.fill_half_space(|x, y| !(x / wf >= y / hf && x / wf + y / hf <= 1.0)),
            0x1FB6A => canvas.fill_half_space(|x, y| !(x / wf >= y / hf && x / wf + y / hf >= 1.0)),
            0x1FB6B => canvas.fill_half_space(|x, y| !(x / wf <= y / hf && x / wf + y / hf >= 1.0)),
            0x1FB6C => canvas.fill_half_space(|x, y| {
                let d = ((y - half_h).abs() / half_h.max(1e-6)).clamp(0.0, 1.0);
                x <= half_w * (1.0 - d)
            }),
            0x1FB6D => canvas.fill_half_space(|x, y| {
                let d = ((x - half_w).abs() / half_w.max(1e-6)).clamp(0.0, 1.0);
                y <= half_h * (1.0 - d)
            }),
            0x1FB6E => canvas.fill_half_space(|x, y| {
                let d = ((y - half_h).abs() / half_h.max(1e-6)).clamp(0.0, 1.0);
                x >= wf - half_w * (1.0 - d)
            }),
            0x1FB6F => canvas.fill_half_space(|x, y| {
                let d = ((x - half_w).abs() / half_w.max(1e-6)).clamp(0.0, 1.0);
                y >= hf - half_h * (1.0 - d)
            }),
            _ => {}
        }
        return;
    }

    // 3. Eighth-block lines, L-corners, partial fills, shades, checkerboards (`U+1FB70..=U+1FBAF`).
    let eighth_x = |k: i32| ((k * w + 4) / 8).clamp(0, w);
    let eighth_y = |k: i32| ((k * h + 4) / 8).clamp(0, h);
    match cp {
        0x1FB70..=0x1FB75 => {
            let k = (cp - 0x1FB70) as i32 + 1;
            canvas.fill_rect(eighth_x(k), 0, eighth_x(k + 1).max(eighth_x(k) + 1), h);
        }
        0x1FB76..=0x1FB7B => {
            let k = (cp - 0x1FB76) as i32 + 1;
            canvas.fill_rect(0, eighth_y(k), w, eighth_y(k + 1).max(eighth_y(k) + 1));
        }
        0x1FB7C => {
            canvas.fill_rect(0, 0, eighth_x(1).max(1), h);
            canvas.fill_rect(0, h - eighth_y(1).max(1), w, h);
        }
        0x1FB7D => {
            canvas.fill_rect(0, 0, eighth_x(1).max(1), h);
            canvas.fill_rect(0, 0, w, eighth_y(1).max(1));
        }
        0x1FB7E => {
            canvas.fill_rect(w - eighth_x(1).max(1), 0, w, h);
            canvas.fill_rect(0, 0, w, eighth_y(1).max(1));
        }
        0x1FB7F => {
            canvas.fill_rect(w - eighth_x(1).max(1), 0, w, h);
            canvas.fill_rect(0, h - eighth_y(1).max(1), w, h);
        }
        0x1FB80 => {
            canvas.fill_rect(0, 0, w, eighth_y(1).max(1));
            canvas.fill_rect(0, h - eighth_y(1).max(1), w, h);
        }
        0x1FB81 => {
            for k in [0, 2, 4, 7] {
                canvas.fill_rect(0, eighth_y(k), w, eighth_y(k + 1).max(eighth_y(k) + 1));
            }
        }
        0x1FB82..=0x1FB86 => {
            let k = (cp - 0x1FB82) as i32 + 2;
            canvas.fill_rect(0, 0, w, eighth_y(k).max(1));
        }
        0x1FB87..=0x1FB8B => {
            let k = (cp - 0x1FB87) as i32 + 2;
            canvas.fill_rect(w - eighth_x(k).max(1), 0, w, h);
        }
        0x1FB8C..=0x1FB92 | 0x1FB94..=0x1FB99 => {
            let d = (wf / 8.0).round().max(1.0) as usize;
            let hw = canvas.w / 2;
            let hh = canvas.h / 2;
            for py in 0..canvas.h {
                for px in 0..canvas.w {
                    let check = ((px / d) + (py / d)).is_multiple_of(2);
                    let on = match cp {
                        0x1FB8C => px < hw && check,
                        0x1FB8D => px >= hw && check,
                        0x1FB8E => py < hh && check,
                        0x1FB8F => py >= hh && check,
                        0x1FB90 => !check,
                        0x1FB91 => py < hh || check,
                        0x1FB92 => py >= hh || check,
                        0x1FB94 => px >= hw || check,
                        0x1FB95 => check,
                        0x1FB96 => !check,
                        0x1FB97 => (py / d).is_multiple_of(2),
                        0x1FB98 => ((px + py) / d).is_multiple_of(4),
                        0x1FB99 => ((px + canvas.h - py) / d).is_multiple_of(4),
                        _ => false,
                    };
                    if on {
                        canvas.set_max(px as i32, py as i32, 255);
                    }
                }
            }
        }
        0x1FB9A => canvas.fill_half_space(|x, y| (x / wf >= y / hf) == (x / wf + y / hf <= 1.0)),
        0x1FB9B => canvas.fill_half_space(|x, y| (x / wf >= y / hf) != (x / wf + y / hf <= 1.0)),
        0x1FB9C..=0x1FB9F => {
            canvas.fill_half_space(|x, y| match cp {
                0x1FB9C => x / wf + y / hf <= 1.0,
                0x1FB9D => x / wf >= y / hf,
                0x1FB9E => x / wf + y / hf >= 1.0,
                _ => x / wf <= y / hf,
            });
        }
        0x1FBA0..=0x1FBAE => {
            let mx = wf * 0.5;
            let my = hf * 0.5;
            let segs: &[(f64, f64, f64, f64)] = match cp {
                0x1FBA0 => &[(0.0, my, mx, 0.0)],
                0x1FBA1 => &[(mx, 0.0, wf, my)],
                0x1FBA2 => &[(0.0, my, mx, hf)],
                0x1FBA3 => &[(mx, hf, wf, my)],
                0x1FBA4 => &[(0.0, my, mx, 0.0), (0.0, my, mx, hf)],
                0x1FBA5 => &[(mx, 0.0, wf, my), (mx, hf, wf, my)],
                0x1FBA6 => &[(0.0, my, mx, hf), (mx, hf, wf, my)],
                0x1FBA7 => &[(0.0, my, mx, 0.0), (mx, 0.0, wf, my)],
                0x1FBA8 => &[(0.0, my, mx, 0.0), (mx, hf, wf, my)],
                0x1FBA9 => &[(mx, 0.0, wf, my), (0.0, my, mx, hf)],
                0x1FBAA => &[(mx, 0.0, wf, my), (0.0, my, mx, hf), (mx, hf, wf, my)],
                0x1FBAB => &[(0.0, my, mx, 0.0), (0.0, my, mx, hf), (mx, hf, wf, my)],
                0x1FBAC => &[(0.0, my, mx, 0.0), (mx, 0.0, wf, my), (mx, hf, wf, my)],
                0x1FBAD => &[(0.0, my, mx, 0.0), (mx, 0.0, wf, my), (0.0, my, mx, hf)],
                _ => &[
                    (0.0, my, mx, 0.0),
                    (mx, 0.0, wf, my),
                    (0.0, my, mx, hf),
                    (mx, hf, wf, my),
                ],
            };
            for &(x0, y0, x1, y1) in segs {
                canvas.draw_aa_segment(x0, y0, x1, y1, t);
            }
        }
        // `U+1FBAF`: BOX DRAWINGS LIGHT HORIZONTAL WITH VERTICAL STROKE.
        0x1FBAF => {
            let s = (t as i32).max(1);
            let cy0 = (h - s) / 2;
            let cx0 = (w - s) / 2;
            let v_pad = (h / 4).max(1);
            canvas.fill_rect(0, cy0, w, cy0 + s);
            canvas.fill_rect(cx0, v_pad, cx0 + s, (h - v_pad).max(v_pad + s));
        }
        // 7-segment digits (`U+1FBF0..=U+1FBF9`).
        0x1FBF0..=0x1FBF9 => {
            // bits: 0=top, 1=top-right, 2=bot-right, 3=bot, 4=bot-left, 5=top-left, 6=mid
            const SEG_MASKS: [u8; 10] = [
                0b011_1111, 0b000_0110, 0b101_1011, 0b100_1111, 0b110_0110, 0b110_1101, 0b111_1101,
                0b000_0111, 0b111_1111, 0b110_1111,
            ];
            let mask = SEG_MASKS[(cp - 0x1FBF0) as usize];
            let s = (t as i32).max(1);
            let pad = (w / 8).max(1);
            let x0 = pad;
            let x1 = (w - pad).max(x0 + s * 2);
            let y0 = (h / 8).max(1);
            let y1 = (h - y0).max(y0 + s * 3);
            let ym = (y0 + y1 - s) / 2;
            if (mask & 0b000_0001) != 0 {
                canvas.fill_rect(x0, y0, x1, y0 + s);
            }
            if (mask & 0b000_0010) != 0 {
                canvas.fill_rect(x1 - s, y0, x1, ym + s);
            }
            if (mask & 0b000_0100) != 0 {
                canvas.fill_rect(x1 - s, ym, x1, y1);
            }
            if (mask & 0b000_1000) != 0 {
                canvas.fill_rect(x0, y1 - s, x1, y1);
            }
            if (mask & 0b001_0000) != 0 {
                canvas.fill_rect(x0, ym, x0 + s, y1);
            }
            if (mask & 0b010_0000) != 0 {
                canvas.fill_rect(x0, y0, x0 + s, ym + s);
            }
            if (mask & 0b100_0000) != 0 {
                canvas.fill_rect(x0, ym, x1, ym + s);
            }
        }
        _ => {}
    }
}

/// Rasterizes a pixel-snapped 2D procedural sprite for `ch` filling an exact physical-pixel cell
/// of size `cell_w x cell_h`, returning a tightly cropped `R8Unorm` alpha mask for the glyph atlas.
///
/// Returns `None` if `ch` is not a procedural sprite character or `cell_w`/`cell_h` is zero.
#[must_use]
pub fn rasterize_procedural_sprite(
    ch: char,
    cell_w: u32,
    cell_h: u32,
) -> Option<ProceduralSpriteMask> {
    if !is_procedural_sprite_char(ch) || cell_w == 0 || cell_h == 0 {
        return None;
    }
    let w = cell_w.min(MAX_PROCEDURAL_SPRITE_DIM) as usize;
    let h = cell_h.min(MAX_PROCEDURAL_SPRITE_DIM) as usize;
    let mut canvas = SpriteCanvas::new(w, h);
    match ch as u32 {
        0x2500..=0x257F => draw_box_drawing_sprite(&mut canvas, ch),
        0x2580..=0x259F => draw_block_element_sprite(&mut canvas, ch),
        0x2800..=0x28FF => draw_braille_sprite(&mut canvas, ch),
        0xE0B0..=0xE0BF => draw_powerline_sprite(&mut canvas, ch),
        0x1FB00..=0x1FB92 | 0x1FB94..=0x1FBAF | 0x1FBF0..=0x1FBF9 => {
            draw_legacy_computing_sprite(&mut canvas, ch);
        }
        _ => return None,
    }
    Some(canvas.finish_cropped())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_dimensions_enforces_bounds_and_oom_cap() {
        assert_eq!(validate_dimensions(1440, 900, 2.0).ok(), Some((2880, 1800)));
        assert!(validate_dimensions(0, 900, 1.0).is_err());
        assert!(validate_dimensions(1440, 0, 1.0).is_err());
        assert!(validate_dimensions(1440, 900, 0.0).is_err());
        assert!(validate_dimensions(1440, 900, f64::NAN).is_err());
        assert!(validate_dimensions(1440, 900, 9.0).is_err());
        // 16384 * 16384 * 4 = 1 GiB > 256 MiB framebuffer cap.
        assert!(validate_dimensions(16_384, 16_384, 1.0).is_err());
    }

    #[test]
    fn boring_slot_bridge_returns_none_in_all_modes() -> Result<(), RenderError> {
        let mut bridge = BoringSlotBridge;
        assert_eq!(bridge.slot_id(), "status_strip");
        assert!(bridge.sync_frame(0, false)?.is_none());
        assert!(bridge.sync_frame(1_000, true)?.is_none());
        Ok(())
    }

    #[test]
    fn glyph_fallback_routes_procedural_sprites_and_unblocks_nerdfont_pua() {
        assert_eq!(classify_glyph_fallback('A'), GlyphFallback::Native);
        assert_eq!(classify_glyph_fallback('你'), GlyphFallback::Native);
        for ch in [
            '─', '╭', '┄', '╱', '█', '▓', '░', '\u{E0B0}', '\u{E0B2}', '\u{E0B4}', '\u{E0B6}', '⠋',
            '⣿', '\u{1FB00}', '\u{1FB3B}',
        ] {
            assert_eq!(
                classify_glyph_fallback(ch),
                GlyphFallback::ProceduralSprite,
                "expected ProceduralSprite for U+{:04X}",
                ch as u32
            );
            let mask_1x = rasterize_procedural_sprite(ch, 8, 21);
            let mask_2x = rasterize_procedural_sprite(ch, 16, 42);
            assert!(
                mask_1x.is_some_and(|m| m.width > 0 && m.height > 0),
                "expected non-empty 1x sprite for U+{:04X}",
                ch as u32
            );
            assert!(
                mask_2x.is_some_and(|m| m.width > 0 && m.height > 0),
                "expected non-empty 2x sprite for U+{:04X}",
                ch as u32
            );
        }
        assert_eq!(classify_glyph_fallback('\u{E0A0}'), GlyphFallback::Native);
        assert_eq!(classify_glyph_fallback('\u{F123}'), GlyphFallback::Native);
        assert_eq!(classify_glyph_fallback('\u{F024B}'), GlyphFallback::Native);
        assert!(rasterize_procedural_sprite('A', 16, 42).is_none());
        // Blank Braille U+2800 produces a valid empty mask; every other claimed procedural codepoint
        // must produce a non-empty bounded mask (prevents silent invisible glyphs like U+1FBAF).
        let blank_braille = rasterize_procedural_sprite('\u{2800}', 16, 42);
        assert!(blank_braille.is_some_and(|m| m.width == 0 && m.height == 0));
        for range in [
            0x2500u32..=0x259F,
            0x2801..=0x28FF,
            0xE0B0..=0xE0BF,
            0x1FB00..=0x1FB92,
            0x1FB94..=0x1FBAF,
            0x1FBF0..=0x1FBF9,
        ] {
            for cp in range {
                if let Some(ch) = char::from_u32(cp) {
                    let mask = rasterize_procedural_sprite(ch, 16, 42);
                    assert!(
                        mask.is_some_and(|m| m.width > 0 && m.height > 0),
                        "claimed procedural codepoint U+{cp:04X} must emit a non-empty mask"
                    );
                }
            }
        }
    }

    #[test]
    fn cell_decorations_guard_extreme_scale_nan_and_non_overlapping_double() {
        let base_style = CellGridStyle::new(8.06)
            .with_underline_style(UnderlineStyle::Double)
            .with_strikethrough(true);
        // Non-finite and non-positive scales must return empty without overflow/panic.
        for bad_scale in [0.0, -2.0, f64::NAN, f64::INFINITY] {
            let deco = compute_cell_decorations(CellDecorationParams {
                rx: 0.0,
                ry: 0.0,
                rw: 100.0,
                rh: 20.0,
                phys_w: 200,
                phys_h: 40,
                scale: bad_scale,
                ascent: 14.0,
                descent: 4.0,
                total_cols: 5,
                cell_advance_px: 16.0,
                style: base_style,
            });
            assert!(deco.underline_rects.is_empty());
            assert!(deco.undercurl.is_none());
            assert!(deco.strikethrough.is_none());
        }
        // Extreme finite scale must saturate cleanly without integer overflow.
        let extreme = compute_cell_decorations(CellDecorationParams {
            rx: 0.0,
            ry: 0.0,
            rw: 100.0,
            rh: 20.0,
            phys_w: 200,
            phys_h: 40,
            scale: 1.0e18,
            ascent: 14.0,
            descent: 4.0,
            total_cols: 5,
            cell_advance_px: 16.0,
            style: base_style,
        });
        assert!(!extreme.underline_rects.is_empty());

        // Tight 3px clip box at 4x scale (bar_h = 2) must not emit overlapping double bars.
        let tight = compute_cell_decorations(CellDecorationParams {
            rx: 0.0,
            ry: 0.0,
            rw: 80.0,
            rh: 3.0,
            phys_w: 100,
            phys_h: 10,
            scale: 4.0,
            ascent: 2.0,
            descent: 1.0,
            total_cols: 4,
            cell_advance_px: 16.0,
            style: base_style,
        });
        if tight.underline_rects.len() == 2 {
            assert!(tight.underline_rects[1].y0 >= tight.underline_rects[0].y1);
        }
    }

    #[test]
    fn copied_span_style_never_leaks_authoritative_flag_or_breaks_equality() {
        let base = CellGridStyle::new(8.06).with_underline(true);
        let span_run = SceneText::cell_grid(
            "spanned",
            Rect::new(0.0, 0.0, 80.0, 20.0),
            "AB",
            13.0,
            false,
            ColorRgba::rgb(255, 255, 255),
            base,
        )
        .with_cell_spans([CellGridSpan::new(0, 1, 0, 1), CellGridSpan::new(2, 1, 1, 2)]);

        // PartialEq excludes internal authoritative_spans metadata flag.
        assert_eq!(span_run.cell_grid_style(), Some(base));
        assert_eq!(span_run.display_text(), "AB");

        // Reusing the copied style on a plain run containing '\0' must NOT enable span parsing.
        let Some(copied_style) = span_run.cell_grid_style() else {
            return;
        };
        let plain_with_nul = SceneText::cell_grid(
            "plain",
            Rect::new(0.0, 0.0, 80.0, 20.0),
            "a\0b",
            13.0,
            false,
            ColorRgba::rgb(255, 255, 255),
            copied_style,
        );
        assert!(plain_with_nul.iter_cell_grid_spans().is_none());
        assert_eq!(plain_with_nul.display_text(), "a\0b");
    }
}
