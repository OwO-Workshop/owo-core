//! Offscreen Metal render target and slot-bridge seams for `owo-mux` (`CHARTER.md` §9).
//!
//! Provides:
//! - [`MuxRenderTarget`]: render target seam (Adapter B offscreen `MTLTexture` here;
//!   Adapter A live `NSWindow`/`CAMetalLayer` Metal surface via `MetalSceneRenderer`).
//! - [`MuxSlotBridge`] & [`BoringSlotBridge`]: display-only bridge seam for Wave 5/6
//!   `SlotCanvas` integration without embedding Fun domain logic in base `owo-mux`.
//! - [`MetalOffscreenTarget`]: Apple Silicon offscreen `MTLTexture` GPU renderer running
//!   under `NSApplicationActivationPolicyProhibited` with CPU pixel readback via `getBytes`.

use std::error::Error;
use std::fmt;
use std::io;
use std::sync::Arc;

use owo_ctl::{CtlError, LayoutRect};

use crate::DisplayMode;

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
    pub is_fun: bool,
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
        is_fun,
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
    let radius = if is_fun { 0.0 } else { 3.0 };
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
    if is_fun {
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
    /// bevels, and rim glow in Fun mode (`prototype-16.html:433-507`), or clean `1px` border
    /// + subtle shadow in Boring mode.
    #[must_use]
    pub fn v16_frame_for_biome(
        id: impl Into<String>,
        rect: Rect,
        fill: ColorRgba,
        border: ColorRgba,
        biome_id: &str,
        is_fun: bool,
    ) -> Self {
        let base = Self::new(id, "panel", rect.x, rect.y, rect.width, rect.height, fill);
        if is_fun {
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

    /// Builds a Variant `#16` `.v16-frame` panel quad using the default Ancient Temple Fun chrome.
    #[must_use]
    pub fn v16_frame(
        id: impl Into<String>,
        rect: Rect,
        fill: ColorRgba,
        border: ColorRgba,
        is_fun: bool,
    ) -> Self {
        Self::v16_frame_for_biome(id, rect, fill, border, "ancient-temple", is_fun)
    }

    /// Builds a centered Variant `#16` modal `.v16-frame` quad with `8px` hard pixel offset shadow
    /// (`8px 8px 0 rgba(0,0,0,0.78)`) + `3px` accent border + per-biome bevel/glow in Fun mode,
    /// or elevated `32px` soft drop shadow in Boring mode (`prototype-16.html:2008-2021,3506-3510`).
    #[must_use]
    pub fn v16_modal_frame(
        id: impl Into<String>,
        rect: Rect,
        fill: ColorRgba,
        border: ColorRgba,
        biome_id: &str,
        is_fun: bool,
    ) -> Self {
        let frame = Self::v16_frame_for_biome(id, rect, fill, border, biome_id, is_fun)
            .with_z_layer(Z_MODAL);
        if is_fun {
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

/// Monospace cell-grid styling options for [`TextAlign::CellGrid`].
///
/// When active on a [`SceneText`], both `MetalSceneRenderer` and `SceneRasterTarget` rasterize
/// and cache individual glyph clusters keyed by `(cluster, font_size, bold, italic)` and place
/// each cluster at exact cell-aligned X coordinates (`x + col * cell_advance`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellGridStyle {
    /// Canonicalized `f32::to_bits()` of logical points per terminal column (`> 0.0`).
    cell_advance_bits: u32,
    /// Render glyphs with italic styling (`0xProto-Italic` or oblique bold).
    pub italic: bool,
    /// SGR 2 faint/dim attribute (reduces foreground opacity cleanly).
    pub dim: bool,
    /// SGR 4 underline stroke beneath the baseline.
    pub underline: bool,
    /// SGR 9 strikethrough stroke across glyph mid-height.
    pub strikethrough: bool,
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
        self
    }

    #[must_use]
    pub const fn with_strikethrough(mut self, strikethrough: bool) -> Self {
        self.strikethrough = strikethrough;
        self
    }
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
/// aligned with Unicode East Asian Width / `alacritty_terminal` terminal cell placement.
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

/// Computes clipped physical-pixel rectangles for optional SGR 4 underline and SGR 9
/// strikethrough strokes so `MetalSceneRenderer` and `SceneRasterTarget` stay pixel-locked.
#[must_use]
pub fn compute_cell_decoration_rects(
    params: CellDecorationParams,
) -> (Option<CellStrokeRect>, Option<CellStrokeRect>) {
    if params.total_cols == 0
        || (!params.style.underline && !params.style.strikethrough)
        || !params.cell_advance_px.is_finite()
        || params.cell_advance_px <= 0.0
    {
        return (None, None);
    }

    let clip_x0 = (params.rx.floor() as i64).clamp(0, i64::from(params.phys_w));
    let clip_y0 = (params.ry.floor() as i64).clamp(0, i64::from(params.phys_h));
    let clip_x1 = ((params.rx + params.rw).ceil() as i64).clamp(0, i64::from(params.phys_w));
    let clip_y1 = ((params.ry + params.rh).ceil() as i64).clamp(0, i64::from(params.phys_h));
    if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
        return (None, None);
    }

    let span_x0 = (params.rx.round() as i64).max(clip_x0);
    let span_x1 = ((params.rx + (params.total_cols as f64) * params.cell_advance_px).round()
        as i64)
        .min(clip_x1);
    if span_x1 <= span_x0 {
        return (None, None);
    }

    let line_h = params.ascent + params.descent;
    let y_top_baseline = if params.rh > line_h {
        params.ry + (params.rh - line_h) * 0.5 + params.ascent
    } else {
        params.ry + params.ascent
    };
    let stroke_h = (params.scale.round() as i64).max(1);

    let make_stroke = |raw_y0: i64| -> Option<CellStrokeRect> {
        let max_y0 = (clip_y1 - stroke_h).max(clip_y0);
        let y0 = raw_y0.clamp(clip_y0, max_y0);
        let y1 = (y0 + stroke_h).min(clip_y1);
        (y1 > y0).then_some(CellStrokeRect {
            x0: span_x0,
            y0,
            x1: span_x1,
            y1,
        })
    };

    let underline = if params.style.underline {
        let u_y0 = (y_top_baseline + (params.descent * 0.45).max(params.scale)).round() as i64;
        make_stroke(u_y0)
    } else {
        None
    };

    let strikethrough = if params.style.strikethrough {
        let s_y0 = (y_top_baseline - params.ascent * 0.35).round() as i64;
        make_stroke(s_y0)
    } else {
        None
    };

    (underline, strikethrough)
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
            TextAlign::CellGrid(style),
        )
    }

    #[must_use]
    pub const fn with_z_layer(mut self, z_layer: u8) -> Self {
        self.z_layer = z_layer;
        self
    }

    /// Enables per-glyph cell-grid rendering with `cell_advance` logical points per column,
    /// preserving any existing [`CellGridStyle`] flags when already in `CellGrid` mode.
    #[must_use]
    pub fn with_cell_advance(mut self, cell_advance: f32) -> Self {
        let updated = match self.align {
            TextAlign::CellGrid(existing) => CellGridStyle::new(cell_advance)
                .with_italic(existing.italic)
                .with_dim(existing.dim)
                .with_underline(existing.underline)
                .with_strikethrough(existing.strikethrough),
            TextAlign::Left | TextAlign::Center | TextAlign::Right => {
                CellGridStyle::new(cell_advance)
            }
        };
        self.align = TextAlign::CellGrid(updated);
        self
    }

    /// Applies a full [`CellGridStyle`] to this text run.
    #[must_use]
    pub const fn with_cell_grid(mut self, style: CellGridStyle) -> Self {
        self.align = TextAlign::CellGrid(style);
        self
    }

    /// Returns the active [`CellGridStyle`] when `self.align` is [`TextAlign::CellGrid`].
    #[must_use]
    pub const fn cell_grid_style(&self) -> Option<CellGridStyle> {
        match self.align {
            TextAlign::CellGrid(style) => Some(style),
            TextAlign::Left | TextAlign::Center | TextAlign::Right => None,
        }
    }
}

/// Nearest-neighbor RGBA8 pixel-art sprite blit inside a [`RenderScene`].
#[derive(Debug, Clone, PartialEq)]
pub struct SceneSprite {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub tex_w: u32,
    pub tex_h: u32,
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
            flip_x: false,
            rgba_pixels,
            z_layer: Z_PANEL,
        }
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
    pub display_mode: DisplayMode,
    pub frame_time_ms: u64,
    pub anim_seed: u64,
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
        display_mode: DisplayMode,
    ) -> Self {
        Self {
            logical_width,
            logical_height,
            scale,
            clear_color,
            skin: skin.into(),
            display_mode,
            frame_time_ms: 0,
            anim_seed: 0,
            glows: Vec::new(),
            quads: Vec::new(),
            texts: Vec::new(),
            sprites: Vec::new(),
        }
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
    pub display_mode: DisplayMode,
    pub frame_seq: u64,
    pub quads: Vec<SceneQuad>,
    pub sprites: Vec<SceneSprite>,
}

/// Display-only bridge seam connecting `owo-mux` slots to Wave 5/6 `SlotCanvas` / `AtlasCache`.
///
/// Base `OwO Mux` ships strictly Boring (`0` Fun assets on disk) using [`BoringSlotBridge`].
pub trait MuxSlotBridge: Send {
    fn slot_id(&self) -> &str;

    /// Returns `Ok(None)` when no extra slot layer is active (e.g. Boring mode).
    fn sync_frame(
        &mut self,
        now_ms: u64,
        display_mode: DisplayMode,
    ) -> Result<Option<SlotDescriptor>, RenderError>;

    fn on_pack_rev(&mut self, _pack_rev: u64) {}
}

/// Default 100% Boring no-op [`MuxSlotBridge`] shipping zero Fun assets.
#[derive(Debug, Default, Clone, Copy)]
pub struct BoringSlotBridge;

impl MuxSlotBridge for BoringSlotBridge {
    fn slot_id(&self) -> &str {
        "status_strip"
    }

    fn sync_frame(
        &mut self,
        _now_ms: u64,
        _display_mode: DisplayMode,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        Ok(None)
    }
}

/// Metal vertex layout matching `struct VertexIn` in the embedded MSL shader (`32` bytes,
/// `16`-byte aligned to match MSL `float4`).
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, PartialEq)]
struct MetalVertex {
    pos: [f32; 2],
    _pad: [f32; 2],
    color: [f32; 4],
}

fn build_ndc_vertices(scene: &RenderScene) -> Vec<MetalVertex> {
    let w = f64::from(scene.logical_width);
    let h = f64::from(scene.logical_height);
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }

    let mut order: Vec<usize> = (0..scene.quads.len()).collect();
    order.sort_by_key(|&idx| scene.quads[idx].z_layer);

    let mut verts = Vec::with_capacity(scene.quads.len().saturating_mul(6));
    for idx in order {
        let quad = &scene.quads[idx];
        if !quad.x.is_finite()
            || !quad.y.is_finite()
            || !quad.width.is_finite()
            || !quad.height.is_finite()
            || quad.width <= 0.0
            || quad.height <= 0.0
        {
            continue;
        }
        // Logical origin is top-left `(0, 0)`; Metal NDC is `[-1, 1]` X and `[1, -1]` Y.
        let x0 = ((quad.x / w) * 2.0 - 1.0) as f32;
        let x1 = (((quad.x + quad.width) / w) * 2.0 - 1.0) as f32;
        let y0 = (1.0 - (quad.y / h) * 2.0) as f32;
        let y1 = (1.0 - ((quad.y + quad.height) / h) * 2.0) as f32;
        let color = quad.color.to_f32_array();
        let v = |px: f32, py: f32| MetalVertex {
            pos: [px, py],
            _pad: [0.0, 0.0],
            color,
        };
        verts.push(v(x0, y0));
        verts.push(v(x1, y0));
        verts.push(v(x0, y1));
        verts.push(v(x1, y0));
        verts.push(v(x1, y1));
        verts.push(v(x0, y1));
    }
    verts
}

#[cfg(target_os = "macos")]
mod macos_metal {
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::ptr::NonNull;
    use std::sync::OnceLock;
    use std::time::Instant;

    use super::{
        build_ndc_vertices, ActivationPolicy, MetalVertex, MuxRenderTarget, RenderBackendInfo,
        RenderError, RenderScene, RenderedFrame,
    };

    const NS_APPLICATION_ACTIVATION_POLICY_PROHIBITED: isize = 2;
    const MTL_PIXEL_FORMAT_RGBA8_UNORM: usize = 70;
    const MTL_TEXTURE_USAGE_SHADER_READ: usize = 0x0001;
    const MTL_TEXTURE_USAGE_RENDER_TARGET: usize = 0x0004;
    const MTL_STORAGE_MODE_SHARED: usize = 0;
    const MTL_RESOURCE_STORAGE_MODE_SHARED: usize = 0;
    const MTL_LOAD_ACTION_CLEAR: usize = 2;
    const MTL_STORE_ACTION_STORE: usize = 1;
    const MTL_PRIMITIVE_TYPE_TRIANGLE: usize = 3;
    const MTL_COMMAND_BUFFER_STATUS_COMPLETED: usize = 4;
    const MTL_BLEND_OPERATION_ADD: usize = 0;
    const MTL_BLEND_FACTOR_ONE: usize = 1;
    const MTL_BLEND_FACTOR_SOURCE_ALPHA: usize = 4;
    const MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA: usize = 5;

    const QUAD_MSL_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexIn {
    float2 position;
    float2 _pad;
    float4 color;
};

struct VertexOut {
    float4 position [[position]];
    float4 color;
};

vertex VertexOut vertex_main(const device VertexIn* vertices [[buffer(0)]],
                             uint vid [[vertex_id]]) {
    VertexOut out;
    out.position = float4(vertices[vid].position, 0.0, 1.0);
    out.color = vertices[vid].color;
    return out;
}

fragment float4 fragment_main(VertexOut in [[stage_in]]) {
    return in.color;
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlClearColor {
        red: f64,
        green: f64,
        blue: f64,
        alpha: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlViewport {
        origin_x: f64,
        origin_y: f64,
        width: f64,
        height: f64,
        znear: f64,
        zfar: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlOrigin {
        x: usize,
        y: usize,
        z: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlSize {
        width: usize,
        height: usize,
        depth: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlRegion {
        origin: MtlOrigin,
        size: MtlSize,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_autoreleasePoolPush() -> Option<NonNull<c_void>>;
        fn objc_autoreleasePoolPop(pool: NonNull<c_void>);
        fn objc_release(obj: NonNull<c_void>);
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_msgSend();
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCreateSystemDefaultDevice() -> Option<NonNull<c_void>>;
    }

    /// Invokes `objc_msgSend` cast to the exact non-variadic C ABI signature required on arm64.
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

    /// RAII guard for an Objective-C autorelease pool.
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

    /// RAII owner of a +1 retained Objective-C object (`NonNull`, never raw null).
    struct OwnedObjc {
        ptr: NonNull<c_void>,
    }

    impl OwnedObjc {
        const fn from_owned(ptr: NonNull<c_void>) -> Self {
            Self { ptr }
        }

        const fn as_non_null(&self) -> NonNull<c_void> {
            self.ptr
        }
    }

    impl Drop for OwnedObjc {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` holds an owned +1 retain count from an ObjC `new`/`MTLCreate*` call.
            unsafe { objc_release(self.ptr) };
        }
    }

    // SAFETY: Apple documents `MTLDevice`, `MTLCommandQueue`, and `MTLRenderPipelineState`
    // as thread-safe and safe to send across threads.
    unsafe impl Send for OwnedObjc {}

    /// RAII guard guaranteeing `-[MTLRenderCommandEncoder endEncoding]` runs even on early error,
    /// preventing Metal's fatal `NSInternalInconsistencyException` on un-ended encoder dealloc.
    struct RenderEncoderGuard {
        encoder: NonNull<c_void>,
        sel_end: NonNull<c_void>,
        ended: bool,
    }

    impl RenderEncoderGuard {
        const fn new(encoder: NonNull<c_void>, sel_end: NonNull<c_void>) -> Self {
            Self {
                encoder,
                sel_end,
                ended: false,
            }
        }

        const fn as_non_null(&self) -> NonNull<c_void> {
            self.encoder
        }

        fn finish(mut self) {
            // SAFETY: Ends encoding exactly once while the encoder is active.
            unsafe { msg_send!(self.encoder, self.sel_end => ()) };
            self.ended = true;
        }
    }

    impl Drop for RenderEncoderGuard {
        fn drop(&mut self) {
            if !self.ended {
                // SAFETY: Ensures Metal never deallocates an active un-ended command encoder.
                unsafe { msg_send!(self.encoder, self.sel_end => ()) };
                self.ended = true;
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

    fn nsstring_to_rust(ns_str: NonNull<c_void>) -> Result<String, RenderError> {
        let sel_utf8 = get_sel(c"UTF8String")?;
        // SAFETY: `ns_str` is a valid `NSString*`.
        let c_ptr = unsafe { msg_send!(ns_str, sel_utf8 => *const c_char) };
        if c_ptr.is_null() {
            return Ok(String::new());
        }
        // SAFETY: `UTF8String` returns a NUL-terminated UTF-8 string valid for the pool lifetime.
        Ok(unsafe { CStr::from_ptr(c_ptr) }
            .to_string_lossy()
            .into_owned())
    }

    fn rust_to_nsstring(text: &str) -> Result<NonNull<c_void>, RenderError> {
        let c_text = CString::new(text).map_err(|_| {
            RenderError::ShaderCompilation("string contains interior NUL byte".into())
        })?;
        let cls = get_class(c"NSString")?;
        let sel = get_sel(c"stringWithUTF8String:")?;
        // SAFETY: `cls` is `NSString`, `c_text` is valid NUL-terminated UTF-8.
        unsafe { msg_send!(cls, sel, (c_text.as_ptr(), *const c_char) => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
                RenderError::MetalUnavailable("NSString stringWithUTF8String: returned nil".into())
            })
    }

    fn describe_nserror(err: Option<NonNull<c_void>>) -> String {
        let Some(err_ptr) = err else {
            return "unknown Metal error".to_owned();
        };
        let Ok(sel_desc) = get_sel(c"localizedDescription") else {
            return "unknown Metal error".to_owned();
        };
        // SAFETY: `err_ptr` is an `NSError*` returned by Metal.
        let desc = unsafe { msg_send!(err_ptr, sel_desc => Option<NonNull<c_void>>) };
        desc.and_then(|ns| nsstring_to_rust(ns).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown Metal error".to_owned())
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

            // ObjC `BOOL` is `i8` on x86_64 and `_Bool` (1 byte) on arm64; read as `i8` for portability.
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

    /// Real Apple Silicon Metal offscreen `MTLTexture` renderer running under
    /// `NSApplicationActivationPolicyProhibited`.
    pub struct MetalOffscreenTarget {
        device: OwnedObjc,
        command_queue: OwnedObjc,
        pipeline_state: OwnedObjc,
        device_name: String,
        activation_policy: ActivationPolicy,
    }

    impl std::fmt::Debug for MetalOffscreenTarget {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MetalOffscreenTarget")
                .field("device_name", &self.device_name)
                .field("activation_policy", &self.activation_policy)
                .finish()
        }
    }

    impl MetalOffscreenTarget {
        pub fn new() -> Result<Self, RenderError> {
            let activation_policy = ensure_prohibited_activation_policy()?;
            let _pool = AutoreleasePool::push();

            // SAFETY: Returns an owned (+1) `id<MTLDevice>` or `None` if no Metal GPU exists.
            let device_ptr = unsafe { MTLCreateSystemDefaultDevice() }.ok_or_else(|| {
                RenderError::MetalUnavailable("MTLCreateSystemDefaultDevice returned nil".into())
            })?;
            let device = OwnedObjc::from_owned(device_ptr);

            let sel_name = get_sel(c"name")?;
            // SAFETY: `-[id<MTLDevice> name]` returns an autoreleased `NSString*`.
            let device_name =
                unsafe { msg_send!(device.as_non_null(), sel_name => Option<NonNull<c_void>>) }
                    .map(nsstring_to_rust)
                    .transpose()?
                    .unwrap_or_else(|| "Apple Metal Device".to_owned());

            let sel_queue = get_sel(c"newCommandQueue")?;
            // SAFETY: `newCommandQueue` returns an owned (+1) `id<MTLCommandQueue>`.
            let queue_ptr =
                unsafe { msg_send!(device.as_non_null(), sel_queue => Option<NonNull<c_void>>) }
                    .ok_or_else(|| {
                        RenderError::MetalUnavailable(
                            "MTLDevice newCommandQueue returned nil".into(),
                        )
                    })?;
            let command_queue = OwnedObjc::from_owned(queue_ptr);
            let pipeline_state = compile_quad_pipeline(device.as_non_null())?;

            Ok(Self {
                device,
                command_queue,
                pipeline_state,
                device_name,
                activation_policy,
            })
        }

        #[must_use]
        pub const fn activation_policy(&self) -> ActivationPolicy {
            self.activation_policy
        }

        fn create_offscreen_texture(
            &self,
            phys_w: u32,
            phys_h: u32,
        ) -> Result<OwnedObjc, RenderError> {
            let tex_desc_cls = get_class(c"MTLTextureDescriptor")?;
            let sel_tex_2d =
                get_sel(c"texture2DDescriptorWithPixelFormat:width:height:mipmapped:")?;
            let sel_set_usage = get_sel(c"setUsage:")?;
            let sel_set_storage = get_sel(c"setStorageMode:")?;
            let sel_new_tex = get_sel(c"newTextureWithDescriptor:")?;

            // SAFETY: Valid class and non-zero texture dimensions.
            let tex_desc = unsafe {
                msg_send!(
                    tex_desc_cls,
                    sel_tex_2d,
                    (MTL_PIXEL_FORMAT_RGBA8_UNORM, usize),
                    (phys_w as usize, usize),
                    (phys_h as usize, usize),
                    (0i8, i8)
                    => Option<NonNull<c_void>>
                )
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("MTLTextureDescriptor factory returned nil".into())
            })?;

            // SAFETY: Configures render-target + CPU-readable `MTLStorageModeShared` Unified Memory texture.
            unsafe {
                msg_send!(
                    tex_desc,
                    sel_set_usage,
                    (MTL_TEXTURE_USAGE_RENDER_TARGET | MTL_TEXTURE_USAGE_SHADER_READ, usize)
                    => ()
                );
                msg_send!(tex_desc, sel_set_storage, (MTL_STORAGE_MODE_SHARED, usize) => ());
            }

            // SAFETY: `newTextureWithDescriptor:` returns an owned (+1) `id<MTLTexture>`.
            let tex_ptr = unsafe {
                msg_send!(
                    self.device.as_non_null(),
                    sel_new_tex,
                    (tex_desc, NonNull<c_void>)
                    => Option<NonNull<c_void>>
                )
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("MTLDevice newTextureWithDescriptor failed".into())
            })?;
            Ok(OwnedObjc::from_owned(tex_ptr))
        }

        fn encode_and_submit_pass(
            &self,
            texture: &OwnedObjc,
            phys_w: u32,
            phys_h: u32,
            scene: &RenderScene,
        ) -> Result<(), RenderError> {
            // Allocate vertex buffer and resolve every selector BEFORE opening the encoder so
            // no fallible operation can short-circuit between encoder creation and `endEncoding`.
            let vertices = build_ndc_vertices(scene);
            let vertex_buffer = if !vertices.is_empty() {
                let byte_len = vertices
                    .len()
                    .checked_mul(std::mem::size_of::<MetalVertex>())
                    .ok_or_else(|| {
                        RenderError::CommandExecution("vertex buffer size overflow".into())
                    })?;
                let sel_new_buf = get_sel(c"newBufferWithBytes:length:options:")?;
                // SAFETY: `vertices` is valid for `byte_len` bytes; returns owned (+1) `id<MTLBuffer>`.
                let vbuf_ptr = unsafe {
                    msg_send!(
                        self.device.as_non_null(),
                        sel_new_buf,
                        (vertices.as_ptr().cast::<c_void>(), *const c_void),
                        (byte_len, usize),
                        (MTL_RESOURCE_STORAGE_MODE_SHARED, usize)
                        => Option<NonNull<c_void>>
                    )
                }
                .ok_or_else(|| {
                    RenderError::CommandExecution("MTLDevice newBufferWithBytes failed".into())
                })?;
                Some(OwnedObjc::from_owned(vbuf_ptr))
            } else {
                None
            };

            let pass_cls = get_class(c"MTLRenderPassDescriptor")?;
            let sel_pass_desc = get_sel(c"renderPassDescriptor")?;
            let sel_color_atts = get_sel(c"colorAttachments")?;
            let sel_subscript = get_sel(c"objectAtIndexedSubscript:")?;
            let sel_set_tex = get_sel(c"setTexture:")?;
            let sel_set_load = get_sel(c"setLoadAction:")?;
            let sel_set_store = get_sel(c"setStoreAction:")?;
            let sel_set_clear = get_sel(c"setClearColor:")?;
            let sel_cmd_buf = get_sel(c"commandBuffer")?;
            let sel_encoder = get_sel(c"renderCommandEncoderWithDescriptor:")?;
            let sel_set_viewport = get_sel(c"setViewport:")?;
            let sel_set_pso = get_sel(c"setRenderPipelineState:")?;
            let sel_set_vbuf = get_sel(c"setVertexBuffer:offset:atIndex:")?;
            let sel_draw = get_sel(c"drawPrimitives:vertexStart:vertexCount:")?;
            let sel_end = get_sel(c"endEncoding")?;
            let sel_commit = get_sel(c"commit")?;
            let sel_wait = get_sel(c"waitUntilCompleted")?;
            let sel_status = get_sel(c"status")?;
            let sel_error = get_sel(c"error")?;

            // SAFETY: Autoreleased render pass descriptor and color attachment 0.
            let pass_desc =
                unsafe { msg_send!(pass_cls, sel_pass_desc => Option<NonNull<c_void>>) }
                    .ok_or_else(|| {
                        RenderError::CommandExecution("MTLRenderPassDescriptor returned nil".into())
                    })?;
            let pass_atts =
                unsafe { msg_send!(pass_desc, sel_color_atts => Option<NonNull<c_void>>) }
                    .ok_or_else(|| {
                        RenderError::CommandExecution(
                            "render pass colorAttachments returned nil".into(),
                        )
                    })?;
            let pass_att0 = unsafe {
                msg_send!(pass_atts, sel_subscript, (0usize, usize) => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("render pass colorAttachments[0] returned nil".into())
            })?;

            let clear = MtlClearColor {
                red: f64::from(scene.clear_color.r) / 255.0,
                green: f64::from(scene.clear_color.g) / 255.0,
                blue: f64::from(scene.clear_color.b) / 255.0,
                alpha: f64::from(scene.clear_color.a) / 255.0,
            };
            // SAFETY: Valid color attachment descriptor and offscreen texture.
            unsafe {
                msg_send!(pass_att0, sel_set_tex, (texture.as_non_null(), NonNull<c_void>) => ());
                msg_send!(pass_att0, sel_set_load, (MTL_LOAD_ACTION_CLEAR, usize) => ());
                msg_send!(pass_att0, sel_set_store, (MTL_STORE_ACTION_STORE, usize) => ());
                msg_send!(pass_att0, sel_set_clear, (clear, MtlClearColor) => ());
            }

            // SAFETY: Creates autoreleased command buffer and render command encoder.
            let cmd_buf = unsafe {
                msg_send!(self.command_queue.as_non_null(), sel_cmd_buf => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("MTLCommandQueue commandBuffer returned nil".into())
            })?;
            let encoder_ptr = unsafe {
                msg_send!(cmd_buf, sel_encoder, (pass_desc, NonNull<c_void>) => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                RenderError::CommandExecution("renderCommandEncoderWithDescriptor returned nil".into())
            })?;

            // Guard guarantees `endEncoding` runs even if future changes add a `?` inside this block.
            let encoder = RenderEncoderGuard::new(encoder_ptr, sel_end);
            let viewport = MtlViewport {
                origin_x: 0.0,
                origin_y: 0.0,
                width: f64::from(phys_w),
                height: f64::from(phys_h),
                znear: 0.0,
                zfar: 1.0,
            };
            // SAFETY: Valid encoder, pipeline state, and vertex buffer (kept alive through waitUntilCompleted).
            unsafe {
                msg_send!(encoder.as_non_null(), sel_set_viewport, (viewport, MtlViewport) => ());
                msg_send!(
                    encoder.as_non_null(),
                    sel_set_pso,
                    (self.pipeline_state.as_non_null(), NonNull<c_void>)
                    => ()
                );
                if let Some(ref vbuf) = vertex_buffer {
                    msg_send!(
                        encoder.as_non_null(),
                        sel_set_vbuf,
                        (vbuf.as_non_null(), NonNull<c_void>),
                        (0usize, usize),
                        (0usize, usize)
                        => ()
                    );
                    msg_send!(
                        encoder.as_non_null(),
                        sel_draw,
                        (MTL_PRIMITIVE_TYPE_TRIANGLE, usize),
                        (0usize, usize),
                        (vertices.len(), usize)
                        => ()
                    );
                }
            }
            encoder.finish();

            // SAFETY: Commits command buffer and blocks until GPU execution finishes.
            unsafe {
                msg_send!(cmd_buf, sel_commit => ());
                msg_send!(cmd_buf, sel_wait => ());
            }
            // SAFETY: Reads terminal status of completed command buffer.
            let status = unsafe { msg_send!(cmd_buf, sel_status => usize) };
            if status != MTL_COMMAND_BUFFER_STATUS_COMPLETED {
                // SAFETY: Reads optional `NSError*` from failed command buffer.
                let err = unsafe { msg_send!(cmd_buf, sel_error => Option<NonNull<c_void>>) };
                return Err(RenderError::CommandExecution(format!(
                    "command buffer status {status}: {}",
                    describe_nserror(err)
                )));
            }
            Ok(())
        }

        fn readback_rgba(
            texture: &OwnedObjc,
            phys_w: u32,
            phys_h: u32,
        ) -> Result<Vec<u8>, RenderError> {
            // `scene.physical_dimensions()` already checked `phys_w * phys_h * 4 <= MAX_FRAMEBUFFER_BYTES`.
            let bytes_per_row = (phys_w as usize).saturating_mul(4);
            let total_bytes = bytes_per_row.saturating_mul(phys_h as usize);
            let mut rgba_pixels = vec![0u8; total_bytes];

            let sel_get_bytes = get_sel(c"getBytes:bytesPerRow:fromRegion:mipmapLevel:")?;
            let region = MtlRegion {
                origin: MtlOrigin { x: 0, y: 0, z: 0 },
                size: MtlSize {
                    width: phys_w as usize,
                    height: phys_h as usize,
                    depth: 1,
                },
            };
            // SAFETY: `rgba_pixels` has length `bytes_per_row * phys_h`, matching `region`.
            unsafe {
                msg_send!(
                    texture.as_non_null(),
                    sel_get_bytes,
                    (rgba_pixels.as_mut_ptr().cast::<c_void>(), *mut c_void),
                    (bytes_per_row, usize),
                    (region, MtlRegion),
                    (0usize, usize)
                    => ()
                );
            }
            Ok(rgba_pixels)
        }
    }

    fn compile_quad_pipeline(device: NonNull<c_void>) -> Result<OwnedObjc, RenderError> {
        let source_ns = rust_to_nsstring(QUAD_MSL_SOURCE)?;
        let sel_new_lib = get_sel(c"newLibraryWithSource:options:error:")?;
        let mut lib_err: Option<NonNull<c_void>> = None;
        // SAFETY: `device` is a valid `MTLDevice`, `source_ns` is an `NSString*`.
        let lib_ptr = unsafe {
            msg_send!(
                device,
                sel_new_lib,
                (source_ns, NonNull<c_void>),
                (None, Option<NonNull<c_void>>),
                (&raw mut lib_err, *mut Option<NonNull<c_void>>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::ShaderCompilation(describe_nserror(lib_err)))?;
        let library = OwnedObjc::from_owned(lib_ptr);

        let sel_new_fn = get_sel(c"newFunctionWithName:")?;
        let vert_name = rust_to_nsstring("vertex_main")?;
        let frag_name = rust_to_nsstring("fragment_main")?;

        // SAFETY: `newFunctionWithName:` returns owned (+1) `id<MTLFunction>`.
        let vert_ptr = unsafe {
            msg_send!(
                library.as_non_null(),
                sel_new_fn,
                (vert_name, NonNull<c_void>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::ShaderCompilation("missing vertex_main function".into()))?;
        let vert_fn = OwnedObjc::from_owned(vert_ptr);

        // SAFETY: `newFunctionWithName:` returns owned (+1) `id<MTLFunction>`.
        let frag_ptr = unsafe {
            msg_send!(
                library.as_non_null(),
                sel_new_fn,
                (frag_name, NonNull<c_void>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::ShaderCompilation("missing fragment_main function".into()))?;
        let frag_fn = OwnedObjc::from_owned(frag_ptr);

        let desc_cls = get_class(c"MTLRenderPipelineDescriptor")?;
        let sel_new = get_sel(c"new")?;
        // SAFETY: `+[MTLRenderPipelineDescriptor new]` returns an owned (+1) descriptor.
        let desc_ptr = unsafe { msg_send!(desc_cls, sel_new => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
                RenderError::ShaderCompilation(
                    "MTLRenderPipelineDescriptor new returned nil".into(),
                )
            })?;
        let desc = OwnedObjc::from_owned(desc_ptr);

        let sel_set_vert = get_sel(c"setVertexFunction:")?;
        let sel_set_frag = get_sel(c"setFragmentFunction:")?;
        let sel_color_atts = get_sel(c"colorAttachments")?;
        let sel_subscript = get_sel(c"objectAtIndexedSubscript:")?;
        let sel_set_pf = get_sel(c"setPixelFormat:")?;
        let sel_set_blend = get_sel(c"setBlendingEnabled:")?;
        let sel_rgb_op = get_sel(c"setRgbBlendOperation:")?;
        let sel_alpha_op = get_sel(c"setAlphaBlendOperation:")?;
        let sel_src_rgb = get_sel(c"setSourceRGBBlendFactor:")?;
        let sel_src_alpha = get_sel(c"setSourceAlphaBlendFactor:")?;
        let sel_dst_rgb = get_sel(c"setDestinationRGBBlendFactor:")?;
        let sel_dst_alpha = get_sel(c"setDestinationAlphaBlendFactor:")?;
        let sel_new_pso = get_sel(c"newRenderPipelineStateWithDescriptor:error:")?;

        // SAFETY: Configures vertex/fragment shaders and RGBA8Unorm alpha blending on attachment 0.
        let att0 = unsafe {
            msg_send!(desc.as_non_null(), sel_set_vert, (vert_fn.as_non_null(), NonNull<c_void>) => ());
            msg_send!(desc.as_non_null(), sel_set_frag, (frag_fn.as_non_null(), NonNull<c_void>) => ());
            let atts = msg_send!(desc.as_non_null(), sel_color_atts => Option<NonNull<c_void>>)
                .ok_or_else(|| {
                    RenderError::ShaderCompilation("pipeline colorAttachments returned nil".into())
                })?;
            msg_send!(atts, sel_subscript, (0usize, usize) => Option<NonNull<c_void>>).ok_or_else(
                || {
                    RenderError::ShaderCompilation(
                        "pipeline colorAttachments[0] returned nil".into(),
                    )
                },
            )?
        };

        // SAFETY: Valid `MTLRenderPipelineColorAttachmentDescriptor`.
        unsafe {
            msg_send!(att0, sel_set_pf, (MTL_PIXEL_FORMAT_RGBA8_UNORM, usize) => ());
            msg_send!(att0, sel_set_blend, (1i8, i8) => ());
            msg_send!(att0, sel_rgb_op, (MTL_BLEND_OPERATION_ADD, usize) => ());
            msg_send!(att0, sel_alpha_op, (MTL_BLEND_OPERATION_ADD, usize) => ());
            msg_send!(att0, sel_src_rgb, (MTL_BLEND_FACTOR_SOURCE_ALPHA, usize) => ());
            msg_send!(att0, sel_src_alpha, (MTL_BLEND_FACTOR_ONE, usize) => ());
            msg_send!(att0, sel_dst_rgb, (MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA, usize) => ());
            msg_send!(att0, sel_dst_alpha, (MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA, usize) => ());
        }

        let mut pso_err: Option<NonNull<c_void>> = None;
        // SAFETY: Valid device and descriptor; returns owned (+1) `id<MTLRenderPipelineState>`.
        let pso_ptr = unsafe {
            msg_send!(
                device,
                sel_new_pso,
                (desc.as_non_null(), NonNull<c_void>),
                (&raw mut pso_err, *mut Option<NonNull<c_void>>)
                => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::ShaderCompilation(describe_nserror(pso_err)))?;

        Ok(OwnedObjc::from_owned(pso_ptr))
    }

    impl MuxRenderTarget for MetalOffscreenTarget {
        fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
            let started = Instant::now();
            let (phys_w, phys_h) = scene.physical_dimensions()?;
            let _pool = AutoreleasePool::push();

            let texture = self.create_offscreen_texture(phys_w, phys_h)?;
            self.encode_and_submit_pass(&texture, phys_w, phys_h, scene)?;
            let rgba_pixels = Self::readback_rgba(&texture, phys_w, phys_h)?;
            let render_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

            Ok(RenderedFrame {
                width: phys_w,
                height: phys_h,
                logical_width: scene.logical_width,
                logical_height: scene.logical_height,
                scale: scene.scale,
                rgba_pixels,
                render_ms,
                backend: RenderBackendInfo {
                    device_name: self.device_name.clone(),
                    activation_policy: self.activation_policy,
                },
            })
        }

        fn backend_name(&self) -> &str {
            &self.device_name
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod macos_metal {
    use super::{ActivationPolicy, MuxRenderTarget, RenderError, RenderScene, RenderedFrame};

    pub fn ensure_prohibited_activation_policy() -> Result<ActivationPolicy, RenderError> {
        Err(RenderError::MetalUnavailable(
            "NSApplicationActivationPolicyProhibited requires macOS".into(),
        ))
    }

    #[derive(Debug)]
    pub struct MetalOffscreenTarget;

    impl MetalOffscreenTarget {
        pub fn new() -> Result<Self, RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal offscreen rendering requires macOS Apple Silicon".into(),
            ))
        }

        #[must_use]
        pub const fn activation_policy(&self) -> ActivationPolicy {
            ActivationPolicy::Prohibited
        }
    }

    impl MuxRenderTarget for MetalOffscreenTarget {
        fn render_frame(&mut self, _scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
            Err(RenderError::MetalUnavailable(
                "Metal offscreen rendering requires macOS Apple Silicon".into(),
            ))
        }

        fn backend_name(&self) -> &str {
            "unavailable"
        }
    }
}

pub use macos_metal::{ensure_prohibited_activation_policy, MetalOffscreenTarget};

/// Classification for characters needing geometric quad fallbacks or safe glyph substitution
/// when the embedded `0xProto` font lacks native coverage (box-drawing, block elements,
/// Powerline separators, and Private Use Area icons).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphFallback {
    /// Character should be rendered directly by the font rasterizer.
    Native,
    /// Character is rendered as pixel-aligned geometric quads (emit space in text run).
    RenderedQuads,
    /// Character is outside font coverage; substitute this safe readable glyph.
    Substitute(char),
}

/// Classifies whether `ch` requires a geometric quad fallback or safe glyph substitution.
#[must_use]
pub const fn classify_glyph_fallback(ch: char) -> GlyphFallback {
    let cp = ch as u32;
    match cp {
        // Box Drawing (`U+2500..=U+257F`) and Block Elements (`U+2580..=U+259F`):
        // rendered as gapless cell-aligned quads so TUI frames never break across line height.
        0x2500..=0x259F => GlyphFallback::RenderedQuads,
        // Powerline iconic symbols lacking coverage in `0xProto` -> clean readable fallbacks.
        0xE0A0 => GlyphFallback::Substitute('Y'), // Git branch
        0xE0A1 => GlyphFallback::Substitute('L'), // Line number
        0xE0A2 => GlyphFallback::Substitute('#'), // Padlock
        0xE0A3 => GlyphFallback::Substitute('C'), // Column number
        // Powerline separators (`U+E0B0..=U+E0BF`) and unsupported Private Use Area symbols:
        // rendered as geometric wedges/chevrons or crisp hollow box quads (zero tofu `.notdef`).
        0xE000..=0xF8FF | 0x000F_0000..=0x0010_FFFD => GlyphFallback::RenderedQuads,
        _ => GlyphFallback::Native,
    }
}

/// Stroke style for each cardinal arm of a box-drawing glyph (`0=none, 1=light, 2=heavy, 3=double`).
const fn box_drawing_arms(ch: char) -> Option<(u8, u8, u8, u8)> {
    // `(left, right, up, down)`
    Some(match ch {
        '─' | '┄' | '┈' | '╌' => (1, 1, 0, 0),
        '━' | '┅' | '┉' | '╍' => (2, 2, 0, 0),
        '│' | '┆' | '┊' | '╎' => (0, 0, 1, 1),
        '┃' | '┇' | '┋' | '╏' => (0, 0, 2, 2),
        '┌' | '╭' => (0, 1, 0, 1),
        '┍' => (0, 2, 0, 1),
        '┎' => (0, 1, 0, 2),
        '┏' => (0, 2, 0, 2),
        '┐' | '╮' => (1, 0, 0, 1),
        '┑' => (2, 0, 0, 1),
        '┒' => (1, 0, 0, 2),
        '┓' => (2, 0, 0, 2),
        '└' | '╰' => (0, 1, 1, 0),
        '┕' => (0, 2, 1, 0),
        '┖' => (0, 1, 2, 0),
        '┗' => (0, 2, 2, 0),
        '┘' | '╯' => (1, 0, 1, 0),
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

fn push_glyph_quad(scene: &mut RenderScene, id: String, rect: Rect, color: ColorRgba, z_layer: u8) {
    if rect.width > 0.0 && rect.height > 0.0 {
        scene.push_quad(
            SceneQuad::new(
                id,
                "decoration",
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                color,
            )
            .with_z_layer(z_layer),
        );
    }
}

fn render_box_drawing_quads(
    ch: char,
    cell: Rect,
    color: ColorRgba,
    id_prefix: &str,
    z_layer: u8,
    scene: &mut RenderScene,
) {
    let mut seq = 0usize;
    let mut emit = |r: Rect| {
        push_glyph_quad(scene, format!("{id_prefix}_{seq}"), r, color, z_layer);
        seq += 1;
    };

    if matches!(ch, '╱' | '╲' | '╳') {
        let steps = 4usize;
        let sw = (cell.width / steps as f64).max(1.0);
        let sh = (cell.height / steps as f64).max(1.0);
        for i in 0..steps {
            let y = cell.y + (i as f64) * sh;
            if matches!(ch, '╲' | '╳') {
                emit(Rect::new(cell.x + (i as f64) * sw, y, sw, sh));
            }
            if matches!(ch, '╱' | '╳') {
                let x = cell.x + ((steps - 1 - i) as f64) * sw;
                emit(Rect::new(x, y, sw, sh));
            }
        }
        return;
    }

    let Some((left, right, up, down)) = box_drawing_arms(ch) else {
        // Fallback thin centered line for any rare box-drawing glyph.
        emit(Rect::new(
            cell.x,
            cell.y + cell.height * 0.5 - 0.75,
            cell.width,
            1.5,
        ));
        return;
    };

    let cx = cell.x + cell.width * 0.5;
    let cy = cell.y + cell.height * 0.5;
    let stroke_t = |style: u8| match style {
        2 => 2.5,
        _ => 1.5,
    };

    if left == 3 {
        emit(Rect::new(cell.x, cy - 2.0, cell.width * 0.5 + 1.0, 1.0));
        emit(Rect::new(cell.x, cy + 1.0, cell.width * 0.5 + 1.0, 1.0));
    } else if left > 0 {
        let t = stroke_t(left);
        emit(Rect::new(
            cell.x,
            cy - t * 0.5,
            cell.width * 0.5 + t * 0.5,
            t,
        ));
    }

    if right == 3 {
        emit(Rect::new(cx - 1.0, cy - 2.0, cell.width * 0.5 + 1.0, 1.0));
        emit(Rect::new(cx - 1.0, cy + 1.0, cell.width * 0.5 + 1.0, 1.0));
    } else if right > 0 {
        let t = stroke_t(right);
        emit(Rect::new(
            cx - t * 0.5,
            cy - t * 0.5,
            cell.width * 0.5 + t * 0.5,
            t,
        ));
    }

    if up == 3 {
        emit(Rect::new(cx - 2.0, cell.y, 1.0, cell.height * 0.5 + 1.0));
        emit(Rect::new(cx + 1.0, cell.y, 1.0, cell.height * 0.5 + 1.0));
    } else if up > 0 {
        let t = stroke_t(up);
        emit(Rect::new(
            cx - t * 0.5,
            cell.y,
            t,
            cell.height * 0.5 + t * 0.5,
        ));
    }

    if down == 3 {
        emit(Rect::new(cx - 2.0, cy - 1.0, 1.0, cell.height * 0.5 + 1.0));
        emit(Rect::new(cx + 1.0, cy - 1.0, 1.0, cell.height * 0.5 + 1.0));
    } else if down > 0 {
        let t = stroke_t(down);
        emit(Rect::new(
            cx - t * 0.5,
            cy - t * 0.5,
            t,
            cell.height * 0.5 + t * 0.5,
        ));
    }
}

fn render_block_element_quads(
    ch: char,
    cell: Rect,
    color: ColorRgba,
    id_prefix: &str,
    z_layer: u8,
    scene: &mut RenderScene,
) {
    let cp = ch as u32;
    let hw = cell.width * 0.5;
    let hh = cell.height * 0.5;
    match cp {
        0x2580 => push_glyph_quad(
            scene,
            format!("{id_prefix}_0"),
            Rect::new(cell.x, cell.y, cell.width, hh),
            color,
            z_layer,
        ),
        0x2581..=0x2588 => {
            let frac = f64::from(cp - 0x2580) / 8.0;
            let h = cell.height * frac;
            push_glyph_quad(
                scene,
                format!("{id_prefix}_0"),
                Rect::new(cell.x, cell.y + cell.height - h, cell.width, h),
                color,
                z_layer,
            );
        }
        0x2589..=0x258F => {
            let frac = f64::from(0x2590 - cp) / 8.0;
            push_glyph_quad(
                scene,
                format!("{id_prefix}_0"),
                Rect::new(cell.x, cell.y, cell.width * frac, cell.height),
                color,
                z_layer,
            );
        }
        0x2590 => push_glyph_quad(
            scene,
            format!("{id_prefix}_0"),
            Rect::new(cell.x + hw, cell.y, hw, cell.height),
            color,
            z_layer,
        ),
        0x2591..=0x2593 => {
            let alpha_scale = match cp {
                0x2591 => 64u16,
                0x2592 => 128u16,
                _ => 192u16,
            };
            let a = ((u16::from(color.a) * alpha_scale) / 255) as u8;
            push_glyph_quad(
                scene,
                format!("{id_prefix}_0"),
                cell,
                ColorRgba::rgba(color.r, color.g, color.b, a),
                z_layer,
            );
        }
        0x2594 => push_glyph_quad(
            scene,
            format!("{id_prefix}_0"),
            Rect::new(cell.x, cell.y, cell.width, cell.height / 8.0),
            color,
            z_layer,
        ),
        0x2595 => {
            let w = cell.width / 8.0;
            push_glyph_quad(
                scene,
                format!("{id_prefix}_0"),
                Rect::new(cell.x + cell.width - w, cell.y, w, cell.height),
                color,
                z_layer,
            );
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
            let quads = [
                (0b0001, Rect::new(cell.x, cell.y, hw, hh)),
                (0b0010, Rect::new(cell.x + hw, cell.y, hw, hh)),
                (0b0100, Rect::new(cell.x, cell.y + hh, hw, hh)),
                (0b1000, Rect::new(cell.x + hw, cell.y + hh, hw, hh)),
            ];
            for (i, (bit, rect)) in quads.into_iter().enumerate() {
                if (mask & bit) != 0 {
                    push_glyph_quad(scene, format!("{id_prefix}_{i}"), rect, color, z_layer);
                }
            }
        }
        _ => {}
    }
}

fn render_powerline_or_pua_quads(
    ch: char,
    cell: Rect,
    color: ColorRgba,
    id_prefix: &str,
    z_layer: u8,
    scene: &mut RenderScene,
) {
    let cp = ch as u32;
    let slices = 6usize;
    let slice_h = cell.height / (slices as f64);
    match cp {
        // Right-pointing solid arrow (``) or rounded cap (``).
        0xE0B0 | 0xE0B4 => {
            for i in 0..slices {
                let dist = ((i as f64 + 0.5) / (slices as f64) - 0.5).abs() * 2.0;
                let w = (cell.width * (1.0 - dist)).max(1.5);
                push_glyph_quad(
                    scene,
                    format!("{id_prefix}_{i}"),
                    Rect::new(cell.x, cell.y + (i as f64) * slice_h, w, slice_h + 0.5),
                    color,
                    z_layer,
                );
            }
        }
        // Left-pointing solid arrow (``) or rounded cap (``).
        0xE0B2 | 0xE0B6 => {
            for i in 0..slices {
                let dist = ((i as f64 + 0.5) / (slices as f64) - 0.5).abs() * 2.0;
                let w = (cell.width * (1.0 - dist)).max(1.5);
                push_glyph_quad(
                    scene,
                    format!("{id_prefix}_{i}"),
                    Rect::new(
                        cell.x + cell.width - w,
                        cell.y + (i as f64) * slice_h,
                        w,
                        slice_h + 0.5,
                    ),
                    color,
                    z_layer,
                );
            }
        }
        // Thin right chevron (``, ``).
        0xE0B1 | 0xE0B5 => {
            for i in 0..slices {
                let dist = ((i as f64 + 0.5) / (slices as f64) - 0.5).abs() * 2.0;
                let x = cell.x + (cell.width - 1.5).max(0.0) * (1.0 - dist);
                push_glyph_quad(
                    scene,
                    format!("{id_prefix}_{i}"),
                    Rect::new(x, cell.y + (i as f64) * slice_h, 1.5, slice_h + 0.5),
                    color,
                    z_layer,
                );
            }
        }
        // Thin left chevron (``, ``).
        0xE0B3 | 0xE0B7 => {
            for i in 0..slices {
                let dist = ((i as f64 + 0.5) / (slices as f64) - 0.5).abs() * 2.0;
                let x = cell.x + (cell.width - 1.5).max(0.0) * dist;
                push_glyph_quad(
                    scene,
                    format!("{id_prefix}_{i}"),
                    Rect::new(x, cell.y + (i as f64) * slice_h, 1.5, slice_h + 0.5),
                    color,
                    z_layer,
                );
            }
        }
        // Unsupported Private Use Area glyph: crisp hollow indicator box (never `.notdef` tofu).
        _ => {
            let inset_x = (cell.width * 0.2).clamp(1.0, 2.0);
            let inset_y = (cell.height * 0.22).clamp(2.0, 5.0);
            let box_w = (cell.width - inset_x * 2.0).max(2.0);
            let box_h = (cell.height - inset_y * 2.0).max(4.0);
            scene.push_quad(
                SceneQuad::new(
                    format!("{id_prefix}_pua"),
                    "decoration",
                    cell.x + inset_x,
                    cell.y + inset_y,
                    box_w,
                    box_h,
                    ColorRgba::rgba(0, 0, 0, 0),
                )
                .with_border(color, 1.0)
                .with_z_layer(z_layer),
            );
        }
    }
}

/// Renders geometric fallback quads for box-drawing, block-element, Powerline, or PUA symbols
/// missing from `0xProto`, returning how the caller should handle the character in `SceneText`.
pub fn render_glyph_fallback(
    ch: char,
    cell: Rect,
    color: ColorRgba,
    id_prefix: &str,
    z_layer: u8,
    scene: &mut RenderScene,
) -> GlyphFallback {
    let kind = classify_glyph_fallback(ch);
    if kind != GlyphFallback::RenderedQuads {
        return kind;
    }
    let cp = ch as u32;
    match cp {
        0x2500..=0x257F => render_box_drawing_quads(ch, cell, color, id_prefix, z_layer, scene),
        0x2580..=0x259F => render_block_element_quads(ch, cell, color, id_prefix, z_layer, scene),
        _ => render_powerline_or_pua_quads(ch, cell, color, id_prefix, z_layer, scene),
    }
    GlyphFallback::RenderedQuads
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metal_vertex_matches_msl_32_byte_16_aligned_layout() {
        assert_eq!(std::mem::size_of::<MetalVertex>(), 32);
        assert_eq!(std::mem::align_of::<MetalVertex>(), 16);
    }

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
    fn build_ndc_vertices_maps_top_left_quad_to_metal_ndc() {
        let scene = RenderScene {
            logical_width: 100,
            logical_height: 100,
            scale: 1.0,
            clear_color: ColorRgba::rgb(0, 0, 0),
            skin: "clean-studio".into(),
            display_mode: DisplayMode::Boring,
            frame_time_ms: 0,
            anim_seed: 0,
            glows: Vec::new(),
            quads: vec![SceneQuad::new(
                "top_left",
                "chrome",
                0.0,
                0.0,
                50.0,
                50.0,
                ColorRgba::rgb(255, 0, 0),
            )],
            texts: Vec::new(),
            sprites: Vec::new(),
        };
        let verts = build_ndc_vertices(&scene);
        assert_eq!(verts.len(), 6);
        assert_eq!(verts[0].pos, [-1.0, 1.0]);
        assert_eq!(verts[1].pos, [0.0, 1.0]);
        assert_eq!(verts[2].pos, [-1.0, 0.0]);
    }

    #[test]
    fn boring_slot_bridge_returns_none_in_all_modes() -> Result<(), RenderError> {
        let mut bridge = BoringSlotBridge;
        assert_eq!(bridge.slot_id(), "status_strip");
        assert!(bridge.sync_frame(0, DisplayMode::Boring)?.is_none());
        assert!(bridge.sync_frame(1_000, DisplayMode::Fun)?.is_none());
        Ok(())
    }

    #[test]
    fn glyph_fallback_renders_box_drawing_blocks_powerline_and_pua_without_tofu() {
        assert_eq!(classify_glyph_fallback('A'), GlyphFallback::Native);
        assert_eq!(classify_glyph_fallback('你'), GlyphFallback::Native);
        assert_eq!(classify_glyph_fallback('─'), GlyphFallback::RenderedQuads);
        assert_eq!(classify_glyph_fallback('█'), GlyphFallback::RenderedQuads);
        assert_eq!(
            classify_glyph_fallback('\u{E0B0}'),
            GlyphFallback::RenderedQuads
        );
        assert_eq!(
            classify_glyph_fallback('\u{E0A0}'),
            GlyphFallback::Substitute('Y')
        );
        assert_eq!(
            classify_glyph_fallback('\u{F123}'),
            GlyphFallback::RenderedQuads
        );

        let mut scene = RenderScene::new(
            400,
            200,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "clean-studio",
            DisplayMode::Boring,
        );
        let cell = Rect::new(10.0, 10.0, 8.06, 21.0);
        let fg = ColorRgba::rgb(220, 230, 240);
        for (i, ch) in [
            '┌', '─', '┼', '═', '█', '▓', '\u{E0B0}', '\u{E0B2}', '\u{F001}',
        ]
        .into_iter()
        .enumerate()
        {
            let before = scene.quads.len();
            let res = render_glyph_fallback(ch, cell, fg, &format!("g_{i}"), Z_PANEL, &mut scene);
            assert_eq!(res, GlyphFallback::RenderedQuads);
            assert!(
                scene.quads.len() > before,
                "expected geometric fallback quads for U+{:04X}",
                ch as u32
            );
        }
    }
}
